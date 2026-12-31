//! 多格式解码与 Ghostscript 矢量渲染管线（老版 .ai / EPS，CorelDRAW 兼容）。
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use image::{GenericImageView, ImageDecoder, RgbaImage};
use pdfium_render::prelude::*;
use resvg::usvg;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileKind {
    Raster,
    Gif,
    Psd,
    Pdf,
    Tiff, // 多页 TIFF（含第 0 页）
    AiPdf, // 新版 .ai（PDF 内核）
    AiEps, // 老版 .ai / CorelDRAW 导出的 PostScript .ai
    Eps,
    Svg,
}
impl FileKind {
    pub fn badge(self) -> &'static str {
        match self {
            FileKind::Raster => "IMG",
            FileKind::Gif => "GIF",
            FileKind::Psd => "PSD",
            FileKind::Pdf => "PDF",
            FileKind::Tiff => "TIF",
            FileKind::AiPdf | FileKind::AiEps => "AI",
            FileKind::Eps => "EPS",
            FileKind::Svg => "SVG",
        }
    }
    pub fn supports_pages(self) -> bool {
        matches!(self, FileKind::Pdf | FileKind::AiPdf | FileKind::Tiff)
    }
}

pub const ALL_SUPPORTED_EXTS: &[&str] = &[
    "png", "jpg", "jpeg", "bmp", "gif", "webp", "tif", "tiff", "ico", "tga", "dds", "qoi", "hdr",
    "exr", "pbm", "pgm", "ppm", "psd", "psb", "pdf", "ai", "eps", "svg",
    "cr2", "cr3", "nef", "nrw", "arw", "dng", "orf", "rw2", "raf", "pef", "srw",
    "heic", "heif", "avif",
];

const WIC_EXTENDED_EXTS: &[&str] = &[
    "cr2", "cr3", "nef", "nrw", "arw", "dng", "orf", "rw2", "raf", "pef", "srw",
    "heic", "heif", "avif",
];

pub fn is_wic_extended_ext(ext: &str) -> bool {
    let lower = ext.trim_start_matches('.').to_ascii_lowercase();
    WIC_EXTENDED_EXTS.contains(&lower.as_str())
}

// 94 pt 缩略图卡片可在 300% UI 缩放下保持清晰。
pub(crate) const THUMB_EDGE: u32 = 288;

// 主画布默认只需要屏幕级别的纹理。把超大栅格限制在这个边长，避免
// 直接上传数百 MB 的 RGBA 纹理阻塞 UI 线程。文件原始尺寸仍保留在元数据中。
const DISPLAY_EDGE: u32 = 3200;

fn thumbnail_rgba(
    img: &impl GenericImageView<Pixel = image::Rgba<u8>>,
    max_edge: u32,
) -> RgbaImage {
    let (w, h) = img.dimensions();
    let longest = u64::from(w.max(h));
    let fit = |dim| ((u64::from(dim) * u64::from(max_edge) + longest / 2) / longest).max(1) as u32;
    image::imageops::thumbnail(img, fit(w), fit(h))
}

pub fn apply_exif_orientation(
    img: image::DynamicImage,
    orientation: u16,
) -> image::DynamicImage {
    use image::imageops::{flip_horizontal, flip_vertical, rotate90, rotate180, rotate270};

    if !(2..=8).contains(&orientation) {
        return img;
    }
    let buf = img.into_rgba8();
    image::DynamicImage::ImageRgba8(match orientation {
        2 => flip_horizontal(&buf),
        3 => rotate180(&buf),
        4 => flip_vertical(&buf),
        5 => flip_horizontal(&rotate90(&buf)),
        6 => rotate90(&buf),
        7 => flip_horizontal(&rotate270(&buf)),
        8 => rotate270(&buf),
        _ => unreachable!(),
    })
}

pub fn is_supported_ext(ext: &str) -> bool {
    ALL_SUPPORTED_EXTS.contains(&ext.to_ascii_lowercase().as_str())
}

pub fn is_archive_or_folder_candidate(p: &Path) -> bool {
    p.is_file()
        && p.extension()
            .and_then(|e| e.to_str())
            .map(is_supported_ext)
            .unwrap_or(false)
}

pub fn detect_kind(path: &Path) -> FileKind {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    match ext.as_str() {
        "psd" | "psb" => FileKind::Psd,
        "pdf" => FileKind::Pdf,
        "eps" => FileKind::Eps,
        "svg" => FileKind::Svg,
        "gif" => FileKind::Gif,
        "tif" | "tiff" => FileKind::Tiff,
        "ai" => {
            if file_starts_with_pdf(path) {
                FileKind::AiPdf
            } else {
                FileKind::AiEps
            }
        }
        _ => FileKind::Raster,
    }
}

pub fn file_starts_with_pdf(path: &Path) -> bool {
    if let Ok(bytes) = read_head(path, 2048) {
        bytes.windows(4).any(|w| w == b"%PDF")
    } else {
        false
    }
}

fn read_head(path: &Path, n: usize) -> std::io::Result<Vec<u8>> {
    use std::io::Read;
    let mut f = fs::File::open(path)?;
    let mut buf = vec![0u8; n];
    let read = f.read(&mut buf)?;
    buf.truncate(read);
    Ok(buf)
}

/// PSD 图层目录条目（顶层在前，与 Photoshop 面板顺序一致；包含图层组节点）。
/// `visible` 为叠加父组可见性后的有效可见性；`depth` 从 0 开始表示树层级。
#[derive(Clone, Debug)]
pub struct PsdLayerInfo {
    pub index: usize,
    pub name: String,
    pub depth: usize,
    pub visible: bool,
    pub opacity: u8,
    pub is_group: bool,
    /// 文件里组面板是否处于收起状态（仅用于初始化界面折叠，不代表图层隐藏）。
    pub collapsed_by_default: bool,
}

/// 返回某个图层组节点（`group_index` 为 PSD 图层记录索引）下所有像素图层的记录索引（不含子组本身）。
pub fn psd_group_pixel_descendants(layers: &[PsdLayerInfo], group_index: usize) -> Vec<usize> {
    let Some(gpos) = layers.iter().position(|l| l.is_group && l.index == group_index) else {
        return Vec::new();
    };
    let gd = layers[gpos].depth;
    let mut out = Vec::new();
    for l in &layers[gpos + 1..] {
        if l.depth <= gd {
            break;
        }
        if !l.is_group {
            out.push(l.index);
        }
    }
    out
}

/// 计算每个像素图层祖先组的不透明度乘积（键为像素图层记录索引）。
fn group_opacity_factors(layers: &[PsdLayerInfo]) -> std::collections::HashMap<usize, f32> {
    let mut stack: Vec<(usize, f32)> = Vec::new();
    let mut out = std::collections::HashMap::new();
    for l in layers {
        while stack.last().is_some_and(|&(d, _)| l.depth <= d) {
            stack.pop();
        }
        let parent_opa = stack.last().map(|&(_, o)| o).unwrap_or(1.0);
        if l.is_group {
            stack.push((l.depth, parent_opa * f32::from(l.opacity) / 255.0));
        } else {
            out.insert(l.index, parent_opa);
        }
    }
    out
}

#[derive(Clone, Debug, Default)]
pub struct FileMeta {
    pub width: u32,
    pub height: u32,
    pub page_count: usize,
    pub color_mode: String,
    pub bit_depth: String,
    pub dpi: String,
    pub layer_count: usize,
    pub channels: u16,
    pub icc_present: bool,
    pub extra: String,
}

#[derive(Clone)]
pub struct GifFrame {
    pub image: Arc<RgbaImage>,
    pub delay_ms: u32,
}

pub struct DecodedImage {
    pub rgba: Arc<RgbaImage>,
    pub meta: FileMeta,
    pub kind: FileKind,
    pub layers: Vec<PsdLayerInfo>,
    pub gif_frames: Vec<GifFrame>,
}

pub(crate) fn color_mode_name(cm: rust_motion_psd::ColorMode) -> &'static str {
    use rust_motion_psd::ColorMode::*;
    match cm {
        Bitmap => "位图 (Bitmap)",
        Grayscale => "灰度 (Grayscale)",
        Indexed => "索引颜色 (Indexed)",
        Rgb => "RGB 颜色",
        Cmyk => "CMYK 颜色",
        Multichannel => "多通道 (Multichannel)",
        Duotone => "双色调 (Duotone)",
        Lab => "Lab 颜色",
        _ => "未知色彩模式",
    }
}

pub fn decode_psd(path: &Path, want_layers: bool) -> Result<DecodedImage, String> {
    decode_psd_cancellable(path, want_layers, || true)
}



fn psd_layer_decode_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}
fn decode_psd_layers_fallback(
    file: &rust_motion_psd::PsdFile,
    max_edge: Option<u32>,
    is_wanted: &impl Fn() -> bool,
) -> Result<RgbaImage, String> {
    let doc_w = u32::from(file.header.width);
    let doc_h = u32::from(file.header.height);
    if max_edge.is_none() && u64::from(doc_w) * u64::from(doc_h) * 4 > 512 * 1024 * 1024 {
        return Err("PSD 尺寸过大，无法图层合成预览".into());
    }
    crate::psd_compose::compose_layers_bounded(file, max_edge, &|| is_wanted())
}

pub fn decode_psd_cancellable(
    path: &Path,
    want_layers: bool,
    is_wanted: impl Fn() -> bool,
) -> Result<DecodedImage, String> {
    decode_psd_cancellable_with_limit(path, want_layers, None, is_wanted)
}

pub fn decode_psd_cancellable_with_limit<F: Fn() -> bool>(
    path: &Path,
    want_layers: bool,
    max_edge: Option<u32>,
    is_wanted: F,
) -> Result<DecodedImage, String> {
    if !is_wanted() {
        return Err("已取消当前图片的解码".into());
    }
    let default_edge = max_edge.or(if want_layers { None } else { Some(THUMB_EDGE) });
    if let Some(edge) = default_edge.filter(|edge| *edge > 0) {
        if let Ok(mut reader) = crate::psd_rows::PsdRowReader::open(path)
            && reader.has_real_merged_data()
        {
            let (w, h) = (reader.width, reader.height);
            let mut rgba = reader.decode_fit_rgba(edge, || is_wanted())?;
            if (reader.color_mode == 3 || reader.color_mode == 9)
                && let Some(icc) = &reader.icc_profile
            {
                crate::color_mgmt::rgb_profile_to_srgba(rgba.as_mut(), icc);
            }
            if !is_wanted() {
                return Err("已取消当前图片的解码".into());
            }
            let (mut meta, layers) = crate::psd_rows::read_psd_meta_and_layers(path)
                .unwrap_or_else(|_| {
                    (
                        FileMeta {
                            color_mode: color_mode_name(rust_motion_psd::ColorMode::from_u16(
                                reader.color_mode,
                            ))
                            .into(),
                            bit_depth: format!("{} 位/通道", reader.depth),
                            ..FileMeta::default()
                        },
                        Vec::new(),
                    )
                });
            meta.width = w;
            meta.height = h;
            meta.channels = reader.channels;
            meta.icc_present = reader.icc_profile.is_some();
            if let Some((hdpi, _)) = reader.dpi {
                meta.dpi = format!("{hdpi} DPI");
            }
            if reader.has_merged_alpha() {
                meta.extra = "含透明通道".into();
            }
            return Ok(DecodedImage {
                rgba: Arc::new(rgba),
                meta,
                kind: FileKind::Psd,
                layers: if want_layers { layers } else { Vec::new() },
                gif_frames: Vec::new(),
            });
        }
        if let Ok(mut image) = crate::psd_preview::decode_composite(path, Some(edge)) {
            if want_layers {
                if let Ok((meta, layers)) = crate::psd_rows::read_psd_meta_and_layers(path) {
                    image.meta = meta;
                    image.layers = layers;
                }
            }
            image.meta.extra = "合并图分块解码".into();
            return Ok(image);
        }
        if let Ok(file) = read_psd(path) {
            let bounded = if file.has_real_merged_data().unwrap_or(true) {
                file.composite_rgba8()
                    .ok()
                    .and_then(|comp| RgbaImage::from_raw(comp.width, comp.height, comp.data))
            } else {
                decode_psd_layers_fallback(&file, Some(edge), &is_wanted).ok()
            };
            if let Some(rgba) = bounded {
                if !is_wanted() {
                    return Err("已取消当前图片的解码".into());
                }
                let out = if rgba.width().max(rgba.height()) > edge {
                    resize_rgba_longest_exact(rgba, edge)
                } else {
                    rgba
                };
                let (mut meta, layers) = crate::psd_rows::read_psd_meta_and_layers(path)
                    .unwrap_or_else(|_| {
                        let dw = u32::from(file.header.width);
                        let dh = u32::from(file.header.height);
                        (
                            FileMeta {
                                width: dw,
                                height: dh,
                                page_count: 1,
                                color_mode: color_mode_name(file.header.color_mode).into(),
                                bit_depth: format!("{} 位/通道", file.header.depth),
                                channels: file.header.channels,
                                ..FileMeta::default()
                            },
                            Vec::new(),
                        )
                    });
                meta.extra = "图层合成预览".into();
                return Ok(DecodedImage {
                    rgba: Arc::new(out),
                    meta,
                    kind: FileKind::Psd,
                    layers: if want_layers { layers } else { Vec::new() },
                    gif_frames: Vec::new(),
                });
            }
        }
    }
    let file = read_psd(path)?;
    let doc_w = u32::from(file.header.width);
    let doc_h = u32::from(file.header.height);
    let limit = default_edge.filter(|edge| *edge > 0);
    let has_real_merged = file.has_real_merged_data().unwrap_or(true);
    let rgba = if has_real_merged {
        match file.composite_rgba8() {
            Ok(comp) => RgbaImage::from_raw(comp.width, comp.height, comp.data)
                .ok_or_else(|| "PSD 像素缓冲长度不匹配".to_string())?,
            Err(e) => decode_psd_layers_fallback(&file, limit, &is_wanted)
                .map_err(|fe| format!("合成图解码失败：{e}；图层合成也失败：{fe}"))?,
        }
    } else {
        decode_psd_layers_fallback(&file, limit, &is_wanted)?
    };
    if !is_wanted() {
        return Err("已取消当前图片的解码".into());
    }
    let header = &file.header;
    let mut dpi_str = String::new();
    if let Some(res) = file.resolution() {
        dpi_str = format!("{:.0} DPI", res.h_res_fixed as f32 / 65536.0);
    }

    let layer_records = file.layers();
    let real_layers = layer_records
        .iter()
        .filter(|record| {
            record.section_type() == rust_motion_psd::tagged::SectionType::Other
                && record.rect.size().is_ok_and(|(w, h)| w > 0 && h > 0)
                && record.channels.iter().any(|channel| {
                    channel.id >= 0 && channel.compression.is_some() && !channel.data.is_empty()
                })
        })
        .count();

    let mut meta = FileMeta {
        width: doc_w,
        height: doc_h,
        page_count: 1,
        color_mode: color_mode_name(header.color_mode).to_string(),
        bit_depth: format!("{} 位/通道", header.depth),
        dpi: dpi_str,
        layer_count: real_layers,
        channels: header.channels,
        icc_present: file.icc_profile().is_some(),
        extra: String::new(),
    };
    if let Some(has_alpha) = file.merged_has_alpha().into() {
        meta.extra = if has_alpha {
            "含透明通道".into()
        } else {
            String::new()
        };
    }

    let mut layers = Vec::new();
    if want_layers && !layer_records.is_empty() {
        use rust_motion_psd::tagged::SectionType;
        let tree = file.layer_tree_max_depth(64);
        fn walk(
            nodes: &[rust_motion_psd::LayerNode],
            file: &rust_motion_psd::PsdFile,
            depth: usize,
            parent_visible: bool,
            out: &mut Vec<PsdLayerInfo>,
        ) {
            if depth >= 64 {
                return;
            }
            for node in nodes.iter().rev() {
                let idx = node.index();
                let rec = &file.layers()[idx];
                if node.is_group() {
                    let eff_vis = parent_visible && rec.is_visible();
                    let start = out.len();
                    walk(node.children(), file, depth + 1, eff_vis, out);
                    if out.len() > start {
                        out.insert(
                            start,
                            PsdLayerInfo {
                                index: idx,
                                name: rec.name(),
                                depth,
                                visible: eff_vis,
                                opacity: rec.opacity,
                                is_group: true,
                                collapsed_by_default: rec.section_type()
                                    == SectionType::ClosedFolder,
                            },
                        );
                    }
                } else if rec.section_type() == SectionType::Other
                    && rec.rect.size().is_ok_and(|(w, h)| w > 0 && h > 0)
                    && rec.channels.iter().any(|channel| {
                        channel.id >= 0 && channel.compression.is_some() && !channel.data.is_empty()
                    })
                {
                    out.push(PsdLayerInfo {
                        index: idx,
                        name: rec.name(),
                        depth,
                        visible: parent_visible && rec.is_visible(),
                        opacity: rec.opacity,
                        is_group: false,
                        collapsed_by_default: false,
                    });
                }
            }
        }
        walk(&tree, &file, 0, true, &mut layers);
    }

    drop(file);
    if !is_wanted() {
        return Err("已取消当前图片的解码".into());
    }
    let out_rgba = match limit.filter(|edge| *edge > 0 && rgba.width().max(rgba.height()) > *edge) {
        Some(edge) => resize_rgba_longest_exact(rgba, edge),
        None => rgba,
    };
    Ok(DecodedImage {
        rgba: Arc::new(out_rgba),
        meta,
        kind: FileKind::Psd,
        layers,
        gif_frames: Vec::new(),
    })
}

fn read_psd(path: &Path) -> Result<std::sync::Arc<rust_motion_psd::PsdFile>, String> {
    crate::psd_layer_cache::cached_psd(path)
}

/// 把单个 PSD 图层解成带透明通道的图像（已应用用户蒙版、图层不透明度与隐藏标记）。
/// `full_doc = true` 时放回完整文档坐标画布；`full_doc = false` 时裁剪到非空像素包围盒并缩到 `thumb_max` 以内（供缩略图栏省内存使用）。
fn decode_psd_layer_core(
    file: &rust_motion_psd::PsdFile,
    layer_index: usize,
    full_doc: bool,
    thumb_max: u32,
    show_hidden_layer: bool,
    is_wanted: &impl Fn() -> bool,
) -> Result<(RgbaImage, u32, u32, String), String> {
    if !is_wanted() {
        return Err("已取消当前图片的解码".into());
    }
    let doc_w = file.header.width as u32;
    let doc_h = file.header.height as u32;
    let layer = file
        .layer(layer_index)
        .ok_or_else(|| "图层索引越界".to_string())?;
    if layer.record.section_type() != rust_motion_psd::tagged::SectionType::Other {
        return Err("这是图层组或分隔标记，请选择组内的具体图层查看".to_string());
    }
    let name = layer.name();
    let lr = {
        let _guard = psd_layer_decode_lock().lock().unwrap_or_else(|e| e.into_inner());
        layer
            .rgba8()
            .map_err(|e| format!("图层像素解码失败：{e}"))?
    };
    let (lw, lh) = (lr.width, lr.height);
    if lw == 0 || lh == 0 {
        return Err("该图层没有可显示的像素内容".to_string());
    }

    // 用户蒙版（user_mask 的 left/top 为文档坐标；FLAG_RELATIVE 时需换算成相对图层左上角的偏移）
    let (mask_enabled, mask_inv) = match layer.record.layer_mask() {
        Some(m) if !m.disabled() => (true, m.flags & 4 != 0),
        _ => (false, false),
    };
    let user_mask = if mask_enabled {
        layer.user_mask().and_then(|r| r.ok())
    } else {
        None
    };

    let (lr_left, lr_top) = (lr.left, lr.top);
    let mut local = RgbaImage::from_raw(lw, lh, lr.data)
        .ok_or_else(|| "PSD 图层像素缓冲长度不匹配".to_string())?;
    let opa = layer.record.opacity as u32;
    let vis = layer.record.is_visible() || show_hidden_layer;
    let mut min_x = lw as i32;
    let mut min_y = lh as i32;
    let mut max_x = -1i32;
    let mut max_y = -1i32;
    if !full_doc || !vis || opa != 255 || user_mask.is_some() {
        for (x, y, pixel) in local.enumerate_pixels_mut() {
            if x == 0 && !is_wanted() {
                return Err("已取消当前图片的解码".into());
            }
            let mut a = if !vis {
                0
            } else {
                (u32::from(pixel[3]) * opa / 255) as u8
            };
            if let Some(gm) = user_mask.as_ref() {
                let px = i64::from(lr_left) + i64::from(x) - i64::from(gm.left);
                let py = i64::from(lr_top) + i64::from(y) - i64::from(gm.top);
                let mut mv = if px >= 0
                    && py >= 0
                    && px < i64::from(gm.width)
                    && py < i64::from(gm.height)
                {
                    gm.data[py as usize * gm.width as usize + px as usize]
                } else {
                    gm.default_value
                };
                if mask_inv {
                    mv = 255 - mv;
                }
                a = ((a as u32 * mv as u32) / 255) as u8;
            }
            pixel[3] = a;
            if !full_doc && a > 0 {
                if (x as i32) < min_x {
                    min_x = x as i32;
                }
                if (y as i32) < min_y {
                    min_y = y as i32;
                }
                if (x as i32) > max_x {
                    max_x = x as i32;
                }
                if (y as i32) > max_y {
                    max_y = y as i32;
                }
            }
        }
    }
    if full_doc {
        if lr_left == 0 && lr_top == 0 && (lw, lh) == (doc_w, doc_h) {
            return Ok((local, doc_w, doc_h, name));
        }
        let mut canvas = RgbaImage::new(doc_w, doc_h);
        let dst_x0 = lr_left.max(0) as u32;
        let dst_y0 = lr_top.max(0) as u32;
        let src_x0 = lr_left.min(0).unsigned_abs();
        let src_y0 = lr_top.min(0).unsigned_abs();
        let copy_w = lw.saturating_sub(src_x0).min(doc_w.saturating_sub(dst_x0)) as usize * 4;
        let copy_h = lh.saturating_sub(src_y0).min(doc_h.saturating_sub(dst_y0));
        if copy_w > 0 {
            for y in 0..copy_h {
                let si = ((src_y0 + y) as usize * lw as usize + src_x0 as usize) * 4;
                let di = ((dst_y0 + y) as usize * doc_w as usize + dst_x0 as usize) * 4;
                canvas.as_mut()[di..di + copy_w].copy_from_slice(&local.as_raw()[si..si + copy_w]);
            }
        }
        return Ok((canvas, doc_w, doc_h, name));
    }

    // 缩略图：裁剪到非空包围盒（带 4px 留白），最长边缩到 thumb_max，既不空也能看清小字/小形状
    let (cx0, cy0, cw, ch) = if max_x >= min_x && max_y >= min_y {
        let pad = 4i32;
        let x0 = (min_x - pad).max(0) as u32;
        let y0 = (min_y - pad).max(0) as u32;
        let x1 = ((max_x + pad + 1) as u32).min(lw);
        let y1 = ((max_y + pad + 1) as u32).min(lh);
        (
            x0,
            y0,
            x1.saturating_sub(x0).max(1),
            y1.saturating_sub(y0).max(1),
        )
    } else {
        (0, 0, lw.min(64), lh.min(64))
    };
    let cropped = image::imageops::crop_imm(&local, cx0, cy0, cw, ch);
    let th = if cw.max(ch) > thumb_max {
        thumbnail_rgba(&*cropped, thumb_max)
    } else {
        cropped.to_image()
    };
    let (tw, th_h) = (th.width(), th.height());
    Ok((th, tw, th_h, name))
}

fn decode_psd_group(
    file: &rust_motion_psd::PsdFile,
    layer_index: usize,
    max_edge: Option<u32>,
    is_wanted: &impl Fn() -> bool,
) -> Result<(RgbaImage, String), String> {
    let tree = file.layer_tree_max_depth(64);
    fn find_node(
        nodes: &[rust_motion_psd::LayerNode],
        index: usize,
    ) -> Option<&rust_motion_psd::LayerNode> {
        for node in nodes {
            if node.index() == index {
                return Some(node);
            }
            if let Some(found) = find_node(node.children(), index) {
                return Some(found);
            }
        }
        None
    }
    let node = find_node(&tree, layer_index).ok_or_else(|| "图层索引越界".to_string())?;
    if !node.is_group() {
        return Err("所选图层不是组".to_string());
    }
    let name = file
        .layers()
        .get(layer_index)
        .ok_or_else(|| "图层索引越界".to_string())?
        .name();
    let image = match max_edge {
        Some(edge) => {
            crate::psd_compose::compose_subtree_bounded(file, node, edge, &|| is_wanted())?
        }
        None => crate::psd_compose::compose_subtree(file, node, &|| is_wanted())?,
    };
    Ok((image, name))
}

pub fn decode_psd_single_layer(path: &Path, layer_index: usize) -> Result<DecodedImage, String> {
    decode_psd_single_layer_cancellable(path, layer_index, || true)
}

pub fn decode_psd_single_layer_cancellable(
    path: &Path,
    layer_index: usize,
    is_wanted: impl Fn() -> bool,
) -> Result<DecodedImage, String> {
    if !is_wanted() {
        return Err("已取消当前图片的解码".into());
    }
    let file = read_psd(path)?;
    let layer = file
        .layers()
        .get(layer_index)
        .ok_or_else(|| "图层索引越界".to_string())?;
    let is_group = layer.section_type().is_folder();
    let (canvas, name) = if is_group {
        decode_psd_group(&file, layer_index, None, &is_wanted)?
    } else {
        let (image, _, _, name) =
            decode_psd_layer_core(&file, layer_index, true, 0, true, &is_wanted)?;
        (image, name)
    };
    if !is_wanted() {
        return Err("已取消当前图片的解码".into());
    }
    let cw = canvas.width();
    let ch = canvas.height();
    let meta = FileMeta {
        width: cw,
        height: ch,
        page_count: 1,
        color_mode: format!("单图层 · {cw} × {ch} px"),
        layer_count: 0,
        extra: format!("图层「{}」", name),
        ..Default::default()
    };
    Ok(DecodedImage {
        rgba: Arc::new(canvas),
        meta,
        kind: FileKind::Psd,
        layers: Vec::new(),
        gif_frames: Vec::new(),
    })
}

pub fn decode_psd_layer_thumb(path: &Path, layer_index: usize) -> Result<RgbaImage, String> {
    decode_psd_layer_thumb_cancellable(path, layer_index, || true)
}

pub fn decode_psd_layer_thumb_cancellable(
    path: &Path,
    layer_index: usize,
    is_wanted: impl Fn() -> bool,
) -> Result<RgbaImage, String> {
    if !is_wanted() {
        return Err("已取消当前图片的解码".into());
    }
    let file = read_psd(path)?;
    let is_folder = file
        .layers()
        .get(layer_index)
        .is_some_and(|l| l.section_type().is_folder());
    let result = if is_folder {
        decode_psd_group(&file, layer_index, Some(THUMB_EDGE), &is_wanted).map(|(img, _)| {
            if img.width().max(img.height()) > THUMB_EDGE {
                thumbnail_rgba(&img, THUMB_EDGE)
            } else {
                img
            }
        })
    } else {
        decode_psd_layer_core(&file, layer_index, false, THUMB_EDGE, false, &is_wanted)
            .map(|t| t.0)
    };
    if is_wanted() {
        result
    } else {
        Err("已取消当前图片的解码".into())
    }
}

pub(crate) fn pdfium_mutex() -> &'static Mutex<()> {
    static M: OnceLock<Mutex<()>> = OnceLock::new();
    M.get_or_init(|| Mutex::new(()))
}

thread_local! {
    static PDFIUM_LOCK_DEPTH: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

pub struct PdfiumLockGuard {
    _inner: Option<std::sync::MutexGuard<'static, ()>>,
    reentrant: bool,
}

impl Drop for PdfiumLockGuard {
    fn drop(&mut self) {
        if self.reentrant {
            PDFIUM_LOCK_DEPTH.with(|d| d.set(d.get().saturating_sub(1)));
        }
        // _inner drops here (MutexGuard releases lock); decrement after release if non-reentrant
        if !self.reentrant {
            PDFIUM_LOCK_DEPTH.with(|d| d.set(d.get().saturating_sub(1)));
        }
    }
}

pub(crate) fn lock_pdfium() -> PdfiumLockGuard {
    let depth = PDFIUM_LOCK_DEPTH.with(|d| d.get());
    if depth > 0 {
        PDFIUM_LOCK_DEPTH.with(|d| d.set(depth + 1));
        return PdfiumLockGuard { _inner: None, reentrant: true };
    }
    let guard = pdfium_mutex().lock().unwrap_or_else(|e| e.into_inner());
    PDFIUM_LOCK_DEPTH.with(|d| d.set(1));
    PdfiumLockGuard { _inner: Some(guard), reentrant: false }
}

pub(crate) fn pdfium_instance() -> Result<&'static Pdfium, String> {
    static INSTANCE: OnceLock<Result<Pdfium, String>> = OnceLock::new();
    let res = INSTANCE.get_or_init(|| {
        let name = Pdfium::pdfium_platform_library_name();
        let mut candidates = Vec::new();
        if let Ok(exe) = std::env::current_exe() {
            if let Some(dir) = exe.parent() {
                candidates.push(dir.join("assets").join(&name));
                candidates.push(dir.join(&name));
            }
        }
        candidates.push(
            PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("assets")
                .join(&name),
        );
        candidates.push(PathBuf::from(&name));
        for p in &candidates {
            if p.is_file() {
                if let Ok(bind) = Pdfium::bind_to_library(p) {
                    return Ok(Pdfium::new(bind));
                }
            }
        }
        Pdfium::bind_to_library(&name)
            .map(Pdfium::new)
            .map_err(|e| format!("找不到 pdfium.dll，无法解析 PDF/AI：{e}"))
    });
    res.as_ref().map_err(|e| e.clone())
}

pub fn render_pdf_bytes(
    bytes: Vec<u8>,
    page: usize,
    max_px: u32,
    kind: FileKind,
) -> Result<DecodedImage, String> {
    let _guard = lock_pdfium();
    let pdfium = pdfium_instance()?;
    let doc = pdfium
        .load_pdf_from_byte_vec(bytes, None)
        .map_err(|e| format!("PDF 文档无法打开（可能已加密或损坏）：{e}"))?;
    render_pdf_document(&doc, page, max_px, kind)
}

pub const PDF_PASSWORD_REQUIRED_ERR: &str = "PDF_PASSWORD_REQUIRED";

const FPDF_ERR_PASSWORD_CODE: u32 = 4;

static PDF_PASSWORDS: OnceLock<Mutex<HashMap<String, String>>> = OnceLock::new();

fn pdf_passwords() -> &'static Mutex<HashMap<String, String>> {
    PDF_PASSWORDS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn pdf_password_key(path: &Path) -> String {
    let canon = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    canon.to_string_lossy().to_lowercase()
}

/// 记录某个 PDF 文件的会话密码，后续 `decode_any` / `decode_pdf` 自动使用。
pub fn set_pdf_password(path: &Path, password: &str) {
    if let Ok(mut map) = pdf_passwords().lock() {
        map.insert(pdf_password_key(path), password.to_string());
    }
}

/// 清除某个 PDF 文件已记录的会话密码。
pub fn clear_pdf_password(path: &Path) {
    if let Ok(mut map) = pdf_passwords().lock() {
        map.remove(&pdf_password_key(path));
    }
}

/// 读取某个 PDF 文件当前已记录的会话密码。
pub fn get_pdf_password(path: &Path) -> Option<String> {
    pdf_passwords()
        .lock()
        .ok()
        .and_then(|map| map.get(&pdf_password_key(path)).cloned())
}

/// 判断错误字符串是否表示 PDF 需要密码或密码不正确。
pub fn is_pdf_password_required_err(err: &str) -> bool {
    err.contains(PDF_PASSWORD_REQUIRED_ERR)
}

fn pdf_password_err_message(password: Option<&str>) -> String {
    format!(
        "{}{}",
        PDF_PASSWORD_REQUIRED_ERR,
        if password.is_some() {
            "：密码不正确，请重新输入"
        } else {
            "：此 PDF 已加密，需要输入密码"
        }
    )
}

fn load_pdf_doc<'a>(
    pdfium: &'a Pdfium,
    path: &Path,
    password: Option<&'a str>,
) -> Result<PdfDocument<'a>, String> {
    pdfium.load_pdf_from_file(path, password).map_err(|e| {
        let last_err = pdfium.bindings().FPDF_GetLastError() as u32;
        let is_pw = last_err == FPDF_ERR_PASSWORD_CODE
            || matches!(
                e,
                PdfiumError::PdfiumLibraryInternalError(PdfiumInternalError::PasswordError)
            );
        if is_pw {
            pdf_password_err_message(password)
        } else {
            format!("PDF 文档无法打开（可能已加密或损坏）：{e}")
        }
    })
}

fn render_pdf_document(
    doc: &PdfDocument<'_>,
    page: usize,
    max_px: u32,
    kind: FileKind,
) -> Result<DecodedImage, String> {
    let pages = doc.pages();
    let count = pages.len() as usize;
    if count == 0 {
        return Err("PDF 文档没有页面".into());
    }
    let idx = (page.min(count - 1)) as pdfium_render::prelude::PdfPageIndex;
    let p = pages
        .get(idx)
        .map_err(|e| format!("读取第 {} 页失败：{e}", idx + 1))?;
    let pw = p.width().value.max(1.0);
    let ph = p.height().value.max(1.0);
    let scale = (max_px as f32 / pw.max(ph)).min(24.0);
    let extra = if kind == FileKind::AiPdf {
        format!(
            "第 {} / {} 页 · {:.0} × {:.0} pt · AI PDF（当前 PDFium 不提供 OCG 图层接口）",
            idx + 1,
            count,
            pw,
            ph
        )
    } else {
        format!("第 {} / {} 页 · {:.0} × {:.0} pt", idx + 1, count, pw, ph)
    };
    let meta = FileMeta {
        width: (pw * scale).round().max(1.0) as u32,
        height: (ph * scale).round().max(1.0) as u32,
        page_count: count,
        extra,
        ..Default::default()
    };
    let decoded = |img, meta| DecodedImage {
        rgba: Arc::new(img),
        meta,
        kind,
        layers: Vec::new(),
        gif_frames: Vec::new(),
    };

    // 有些大型页面的大部分成本来自源图像解压，降低渲染尺寸也几乎一样慢。
    // 直接使用文档提供的预览，避免为第一帧完整绘制页面两次。
    if max_px <= THUMB_EDGE
        && let Some(provisional) = embedded_pdf_preview(&p, kind, max_px, meta.clone())
    {
        return Ok(provisional);
    }

    let config = PdfRenderConfig::new()
        .scale_page_by_factor(scale)
        .render_annotations(crate::config::pdf_render_annotations_enabled());
    let bmp = p
        .render_with_config(&config)
        .map_err(|e| format!("PDF 渲染失败：{e}"))?;
    let img = bmp.as_image().into_rgba8();
    Ok(decoded(img, meta))
}

fn embedded_pdf_preview(
    page: &PdfPage<'_>,
    kind: FileKind,
    max_px: u32,
    meta: FileMeta,
) -> Option<DecodedImage> {
    let bitmap = page.embedded_thumbnail().ok()?;
    if !(1..=2048).contains(&bitmap.width()) || !(1..=2048).contains(&bitmap.height()) {
        return None;
    }
    let rgba = bitmap.as_image().into_rgba8();
    let rgba = if rgba.width().max(rgba.height()) > max_px {
        thumbnail_rgba(&rgba, max_px)
    } else {
        rgba
    };
    let meta = FileMeta {
        extra: format!("{} · 内嵌预览，最终颜色以完整渲染为准", meta.extra),
        ..meta
    };
    Some(DecodedImage {
        rgba: Arc::new(rgba),
        meta,
        kind,
        layers: Vec::new(),
        gif_frames: Vec::new(),
    })
}

pub fn decode_pdf(path: &Path, page: usize, max_px: u32) -> Result<DecodedImage, String> {
    decode_pdf_with_password(path, page, max_px, get_pdf_password(path).as_deref())
}

/// 使用指定密码（或 `None`）解码 PDF / AI PDF 的指定页。
pub fn decode_pdf_with_password(
    path: &Path,
    page: usize,
    max_px: u32,
    password: Option<&str>,
) -> Result<DecodedImage, String> {
    let detected = detect_kind(path);
    let kind = match detected {
        FileKind::Pdf | FileKind::AiPdf => detected,
        _ => FileKind::Pdf,
    };
    let _guard = lock_pdfium();
    let pdfium = pdfium_instance()?;
    let doc = load_pdf_doc(pdfium, path, password)?;
    render_pdf_document(&doc, page, max_px, kind)
}

pub(crate) fn decode_pdf_progressive(
    path: &Path,
    page: usize,
    kind: FileKind,
    preview: impl FnOnce(DecodedImage) -> bool,
    is_wanted: impl Fn() -> bool,
) -> Result<DecodedImage, String> {
    let decode_started = Instant::now();
    let guard = lock_pdfium();
    const MAX_EDGE: u32 = 3200;
    const AI_GHOSTSCRIPT_MIN_BYTES: u64 = 64 * 1024 * 1024;
    const EMBEDDED_PREVIEW_MIN_BYTES: u64 = 32 * 1024 * 1024;
    let file_size = std::fs::metadata(path)
        .map(|metadata| metadata.len())
        .unwrap_or(0);
    let use_ghostscript = kind == FileKind::AiPdf
        && file_size >= AI_GHOSTSCRIPT_MIN_BYTES
        && find_ghostscript().is_some();
    let use_embedded_preview = file_size >= EMBEDDED_PREVIEW_MIN_BYTES;

    let pdfium = pdfium_instance()?;
    let pw = get_pdf_password(path);
    let doc = load_pdf_doc(pdfium, path, pw.as_deref())?;
    crate::perf::mark("pdfium-load", path, decode_started);
    let (page_index, page_count, page_width, page_height, embedded_preview) = {
        let pages = doc.pages();
        let page_count = pages.len() as usize;
        if page_count == 0 {
            return Err("PDF 文档没有页面".into());
        }
        let page_index = (page.min(page_count - 1)) as pdfium_render::prelude::PdfPageIndex;
        let pdf_page = pages
            .get(page_index)
            .map_err(|e| format!("读取第 {} 页失败：{e}", page_index + 1))?;
        let page_width = pdf_page.width().value.max(1.0);
        let page_height = pdf_page.height().value.max(1.0);
        let scale = (MAX_EDGE as f32 / page_width.max(page_height)).min(12.0);
        let meta = FileMeta {
            width: (page_width * scale).round().max(1.0) as u32,
            height: (page_height * scale).round().max(1.0) as u32,
            page_count,
            extra: format!(
                "第 {} / {} 页 · {:.0} × {:.0} pt · AI PDF（PDFium 未提供 OCG 图层接口）",
                page_index + 1,
                page_count,
                page_width,
                page_height,
            ),
            ..Default::default()
        };
        (
            page_index,
            page_count,
            page_width,
            page_height,
            embedded_pdf_preview(&pdf_page, kind, MAX_EDGE, meta),
        )
    };
    crate::perf::mark("embedded-preview-extract", path, decode_started);

    if use_embedded_preview && let Some(image) = embedded_preview {
        let accepted = preview(image);
        crate::perf::mark("embedded-preview-send", path, decode_started);
        if !accepted {
            return Err("已取消当前页的渲染".into());
        }
    }
    if !is_wanted() {
        return Err("已取消当前页的渲染".into());
    }
    drop(doc);
    drop(guard);

    if use_ghostscript {
        if let Some(image) = render_large_ai_pdf_with_ghostscript(
            path,
            page_index,
            page_count,
            page_width,
            page_height,
            MAX_EDGE,
            &is_wanted,
        )? {
            crate::perf::mark("ghostscript-complete", path, decode_started);
            return Ok(image);
        }
        if !is_wanted() {
            return Err("已取消当前页的渲染".into());
        }
        let _guard = lock_pdfium();
        let doc = load_pdf_doc(pdfium, path, pw.as_deref())?;
        crate::perf::mark("pdfium-reload", path, decode_started);
        return render_pdf_document(&doc, page, MAX_EDGE, kind);
    }
    if !is_wanted() {
        return Err("已取消当前页的渲染".into());
    }

    let _guard = lock_pdfium();
    let doc = load_pdf_doc(pdfium, path, pw.as_deref())?;
    crate::perf::mark("pdfium-reload", path, decode_started);
    render_pdf_document(&doc, page, MAX_EDGE, kind)
}

fn render_large_ai_pdf_with_ghostscript(
    path: &Path,
    page_index: pdfium_render::prelude::PdfPageIndex,
    page_count: usize,
    page_width: f32,
    page_height: f32,
    max_edge: u32,
    is_wanted: &impl Fn() -> bool,
) -> Result<Option<DecodedImage>, String> {
    let render_started = Instant::now();
    let Some(gs_exe) = find_ghostscript() else {
        return Ok(None);
    };
    if !is_wanted() {
        return Err("已取消当前页的渲染".into());
    }

    let scale = (max_edge as f32 / page_width.max(page_height)).min(12.0);
    let width = (page_width * scale).round().clamp(1.0, max_edge as f32) as u32;
    let height = (page_height * scale).round().clamp(1.0, max_edge as f32) as u32;
    let id = RENDER_COUNTER.fetch_add(1, Ordering::Relaxed);
    let output = std::env::temp_dir().join(format!("kakaview-ai-{}-{id}.png", std::process::id()));
    let gs_root = gs_root_dir(&gs_exe);
    let search_paths = gs_root
        .iter()
        .flat_map(|root| ["Resource", "lib", "iccprofiles"].map(|sub| root.join(sub)))
        .filter(|directory| directory.is_dir())
        .map(|directory| directory.to_string_lossy().into_owned())
        .collect::<Vec<_>>();

    let mut command = Command::new(gs_exe);
    command
        .arg("-q")
        .arg("-dSAFER")
        .arg("-dBATCH")
        .arg("-dNOPAUSE")
        .arg(format!("-dFirstPage={}", page_index + 1))
        .arg(format!("-dLastPage={}", page_index + 1))
        .arg("-dUseCropBox")
        .arg("-dShowAnnots=false")
        .arg("-dShowAcroForm=false")
        .arg("-sDEVICE=png16m")
        .arg(format!("-g{width}x{height}"))
        .arg(format!("-r{:.6}", scale * 72.0))
        .arg("-dTextAlphaBits=4")
        .arg("-dGraphicsAlphaBits=4")
        .arg("-dMaxBitmap=67108864")
        .arg(format!("-sOutputFile={}", output.display()))
        .arg(format!("-I{}", search_paths.join(";")))
        .arg("-f")
        .arg(path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x08000000;
        command.creation_flags(CREATE_NO_WINDOW);
    }

    let result = (|| {
        let mut child = command.spawn().ok()?;
        let started = Instant::now();
        loop {
            match child.try_wait() {
                Ok(Some(status)) => {
                    if !status.success() || !output.is_file() {
                        return Some(Ok(None));
                    }
                    if !is_wanted() {
                        return Some(Err("已取消当前页的渲染".into()));
                    }
                    let mut reader = image::ImageReader::open(&output)
                        .and_then(|reader| reader.with_guessed_format())
                        .ok()?;
                    let mut limits = image::Limits::default();
                    limits.max_image_width = Some(max_edge);
                    limits.max_image_height = Some(max_edge);
                    limits.max_alloc = Some(64 * 1024 * 1024);
                    reader.limits(limits);
                    let rgba = reader.decode().ok()?.into_rgba8();
                    crate::perf::mark("ghostscript-png-decode", path, render_started);
                    if rgba.width() != width || rgba.height() != height {
                        return Some(Ok(None));
                    }
                    return Some(Ok(Some(DecodedImage {
                        rgba: Arc::new(rgba),
                        meta: FileMeta {
                            width,
                            height,
                            page_count,
                            extra: format!(
                                "第 {} / {} 页 · {:.0} × {:.0} pt · AI PDF（Ghostscript）",
                                page_index + 1,
                                page_count,
                                page_width,
                                page_height,
                            ),
                            ..Default::default()
                        },
                        kind: FileKind::AiPdf,
                        layers: Vec::new(),
                        gif_frames: Vec::new(),
                    })));
                }
                Ok(None) => {
                    if !is_wanted() {
                        let _ = child.kill();
                        let _ = child.wait();
                        return Some(Err("已取消当前页的渲染".into()));
                    }
                    if started.elapsed() > Duration::from_secs(18) {
                        let _ = child.kill();
                        let _ = child.wait();
                        return Some(Ok(None));
                    }
                    std::thread::sleep(Duration::from_millis(12));
                }
                Err(_) => return Some(Ok(None)),
            }
        }
    })();
    let _ = fs::remove_file(output);
    crate::perf::mark("ghostscript-process", path, render_started);
    result.unwrap_or(Ok(None))
}

pub fn decode_svg(path: &Path, max_px: u32) -> Result<DecodedImage, String> {
    let max_px = max_px.max(1);
    let bytes = fs::read(path).map_err(|e| format!("无法读取 SVG：{e}"))?;
    static FONT_DB: OnceLock<Arc<usvg::fontdb::Database>> = OnceLock::new();
    let fontdb = FONT_DB.get_or_init(|| {
        let mut fonts = usvg::fontdb::Database::new();
        fonts.load_system_fonts();
        Arc::new(fonts)
    });
    let opt = usvg::Options {
        font_family: "Microsoft YaHei".to_string(),
        fontdb: Arc::clone(fontdb),
        ..Default::default()
    };
    let tree =
        resvg::usvg::Tree::from_data(&bytes, &opt).map_err(|e| format!("SVG 解析失败：{e}"))?;
    let size = tree.size();
    let (w, h) = (size.width().max(1.0), size.height().max(1.0));
    let mut scale = max_px as f32 / w.max(h);
    let area = w * h * scale * scale;
    if area > 40_000_000.0 {
        scale *= (40_000_000.0 / area).sqrt();
    }
    let mut pw = ((w * scale).round() as u32).clamp(1, max_px);
    let mut ph = ((h * scale).round() as u32).clamp(1, max_px);
    if pw.max(ph) > max_px {
        let shrink = max_px as f32 / pw.max(ph) as f32;
        pw = ((pw as f32 * shrink).round() as u32).clamp(1, max_px);
        ph = ((ph as f32 * shrink).round() as u32).clamp(1, max_px);
    }
    let render_scale_x = pw as f32 / w;
    let render_scale_y = ph as f32 / h;
    let mut pixmap =
        resvg::tiny_skia::Pixmap::new(pw, ph).ok_or_else(|| "SVG 画布分配失败".to_string())?;
    resvg::render(
        &tree,
        resvg::tiny_skia::Transform::from_scale(render_scale_x, render_scale_y),
        &mut pixmap.as_mut(),
    );
    let rgba = pixmap.take();
    let img =
        RgbaImage::from_raw(pw, ph, rgba).ok_or_else(|| "SVG 像素缓冲转换失败".to_string())?;
    let meta = FileMeta {
        width: w.round().max(1.0) as u32,
        height: h.round().max(1.0) as u32,
        page_count: 1,
        extra: "矢量 SVG".into(),
        ..Default::default()
    };
    Ok(DecodedImage {
        rgba: Arc::new(img),
        meta,
        kind: FileKind::Svg,
        layers: Vec::new(),
        gif_frames: Vec::new(),
    })
}

/// 高倍放大时的矢量高清重渲染（PDF / AI PDF / SVG）。
/// 返回的 `meta.width` / `meta.height` 与 `rgba.width()` / `rgba.height()` 一致，均为本次渲染像素尺寸。
pub fn decode_vector_for_zoom(
    path: &Path,
    page: usize,
    max_px: u32,
) -> Result<DecodedImage, String> {
    match detect_kind(path) {
        FileKind::Pdf | FileKind::AiPdf => {
            decode_pdf_with_password(path, page, max_px.min(8192), get_pdf_password(path).as_deref())
        }
        FileKind::Svg => decode_svg(path, max_px.min(8192)),
        _ => decode_any(path, page, true, None),
    }
}

fn raster_color_mode(color_type: image::ExtendedColorType) -> &'static str {
    use image::ExtendedColorType::*;
    match color_type {
        Cmyk8 | Cmyk16 => "CMYK 颜色",
        L1 | L2 | L4 | L8 | L16 | La1 | La2 | La4 | La8 | La16 | A8 => "灰度",
        _ => "RGB 颜色",
    }
}

struct CancellableReader<R, F> {
    inner: R,
    is_wanted: F,
}

impl<R: std::io::Seek, F> std::io::Seek for CancellableReader<R, F> {
    fn seek(&mut self, pos: std::io::SeekFrom) -> std::io::Result<u64> {
        self.inner.seek(pos)
    }
}

impl<R: std::io::Read, F: Fn() -> bool> std::io::Read for CancellableReader<R, F> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if !(self.is_wanted)() {
            return Err(std::io::Error::new(std::io::ErrorKind::Interrupted, "已取消"));
        }
        self.inner.read(buf)
    }
}

pub fn decode_raster(path: &Path, full: bool) -> Result<DecodedImage, String> {
    decode_raster_cancellable(path, full, || true)
}

fn decode_raster_cancellable<F: Fn() -> bool>(
    path: &Path,
    full: bool,
    is_wanted: F,
) -> Result<DecodedImage, String> {
    let kind = detect_kind(path);
    if !is_wanted() {
        return Err("已取消当前图片的解码".into());
    }
    if kind == FileKind::Gif && full {
        if let Ok(res) = decode_gif(path) {
            if !res.gif_frames.is_empty() || res.rgba.width() > 0 {
                return Ok(res);
            }
        }
    }
    if full
        && kind == FileKind::Raster
        && path
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("webp"))
        && let Some(mut frames) = crate::webp_anim::decode_webp_animation(path)
        && !frames.is_empty()
    {
        let icc = webp_icc_profile(path);
        let non_srgb_icc = icc.as_deref().filter(|p| {
            p.get(16..20) == Some(b"RGB ") && !crate::color_mgmt::is_srgb_profile(p)
        });
        if let Some(profile) = non_srgb_icc {
            for frame in &mut frames {
                if let Some(img) = Arc::get_mut(&mut frame.image) {
                    crate::color_mgmt::rgb_profile_to_srgba(img.as_mut(), profile);
                } else {
                    let mut owned = (*frame.image).clone();
                    if crate::color_mgmt::rgb_profile_to_srgba(owned.as_mut(), profile) {
                        frame.image = Arc::new(owned);
                    }
                }
            }
        }
        let first = Arc::clone(&frames[0].image);
        let (w, h) = (first.width(), first.height());
        let mut meta = FileMeta {
            width: w,
            height: h,
            page_count: 1,
            color_mode: "RGB 颜色".into(),
            bit_depth: "8 位/通道".into(),
            channels: 4,
            icc_present: icc.is_some(),
            extra: format!("WebP 动图 · {} 帧", frames.len()),
            ..FileMeta::default()
        };
        meta.dpi = String::new();
        return Ok(DecodedImage {
            rgba: first,
            meta,
            kind: FileKind::Raster,
            layers: Vec::new(),
            gif_frames: frames,
        });
    }
    if full
        && kind == FileKind::Raster
        && let Some(mut decoded) =
            crate::fast_preview::jpeg_full(path).or_else(|| crate::fast_preview::png_full(path))
    {
        if !is_wanted() {
            return Err("已取消当前图片的解码".into());
        }
        if decoded.meta.icc_present {
            if let Some(rgba) = Arc::get_mut(&mut decoded.rgba) {
                crate::icc::convert_icc_in_place(path, rgba);
            }
        }
        return Ok(decoded);
    }
    let cb = &is_wanted;
    let image_decode = (|| -> Result<DecodedImage, String> {
        let orientation = crate::exif_meta::exif_orientation(path);
        let mut limits = image::Limits::default();
        limits.max_alloc = Some(768 * 1024 * 1024);
        let file = fs::File::open(path).map_err(|e| format!("无法打开图片：{e}"))?;
        let wrapped = CancellableReader {
            inner: file,
            is_wanted: cb,
        };
        let mut reader = image::ImageReader::new(std::io::BufReader::new(wrapped))
            .with_guessed_format()
            .map_err(|e| format!("无法识别图片格式：{e}"))?;
        reader.limits(limits);
        let mut decoder = reader
            .into_decoder()
            .map_err(|e| format!("无法创建图片解码器：{e}"))?;
        if decoder.total_bytes() > 1024 * 1024 * 1024 {
            return Err("图片解码所需内存超过 1GB 上限".into());
        }
        let original_type = decoder.original_color_type();
        // 缩略图任务只需要像素和尺寸，避免为每个缩略图复制可能很大的 ICC 数据。
        // 完整图解码时再读取配置文件状态并展示在信息栏。
        let icc_present = full && decoder.icc_profile().ok().flatten().is_some();
        let channel_count = original_type.channel_count().max(1) as u16;
        let bits_per_channel = (original_type.bits_per_pixel() / channel_count).max(1);
        let img = image::DynamicImage::from_decoder(decoder).map_err(|e| match e {
            image::ImageError::IoError(ref ioe) if ioe.kind() == std::io::ErrorKind::Interrupted => {
                "已取消当前图片的解码".to_string()
            }
            other => format!("图片解码失败：{other}"),
        })?;
        if !(cb)() {
            return Err("已取消当前图片的解码".into());
        }
        let img = apply_exif_orientation(img, orientation);
        let (orig_w, orig_h) = (img.width(), img.height());
        let display_is_too_large =
            u64::from(orig_w) * u64::from(orig_h) > 64_000_000 || orig_w.max(orig_h) > DISPLAY_EDGE;
        // 先缩略 DynamicImage 再转 RGBA，避免同时保留全尺寸 RGBA 与缩略副本。
        let rgba = if (!full && orig_w.max(orig_h) > THUMB_EDGE) || (full && display_is_too_large) {
            let edge = if full { DISPLAY_EDGE } else { THUMB_EDGE };
            img.thumbnail(edge, edge).into_rgba8()
        } else {
            img.into_rgba8()
        };
        let mut rgba = rgba;
        if icc_present {
            crate::icc::convert_icc_in_place(path, &mut rgba);
        }
        let meta = FileMeta {
            width: orig_w,
            height: orig_h,
            page_count: 1,
            color_mode: raster_color_mode(original_type).into(),
            bit_depth: format!("{} 位/通道", bits_per_channel),
            channels: channel_count,
            icc_present,
            ..Default::default()
        };
        Ok(DecodedImage {
            rgba: Arc::new(rgba),
            meta,
            kind,
            layers: Vec::new(),
            gif_frames: Vec::new(),
        })
    })();

    match image_decode {
        Ok(decoded) => Ok(decoded),
        Err(image_err) => {
            if !is_wanted() || image_err.contains("已取消") {
                return Err("已取消当前图片的解码".into());
            }
            let ext = path
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or("");
            let target_edge = if full {
                DISPLAY_EDGE
            } else {
                THUMB_EDGE
            };
            match decode_wic_raster(path, target_edge, &is_wanted) {
                Ok(decoded) => Ok(decoded),
                Err(wic_err) => {
                    if is_wic_extended_ext(ext) {
                        Err(format!(
                            "此 RAW/HEIC 格式需要系统安装对应的 Windows 解码扩展（如 HEIF 图像扩展 / 相机 RAW 编解码器），或在资源管理器右键用其他软件打开（image 解码失败：{image_err}；WIC：{wic_err}）"
                        ))
                    } else {
                        Err(image_err)
                    }
                }
            }
        }
    }
}

fn webp_icc_profile(path: &Path) -> Option<Vec<u8>> {
    let reader = image::ImageReader::open(path).ok()?.with_guessed_format().ok()?;
    let mut decoder = reader.into_decoder().ok()?;
    decoder.icc_profile().ok().flatten()
}

fn decode_gif(path: &Path) -> Result<DecodedImage, String> {
    let file = fs::File::open(path).map_err(|e| e.to_string())?;
    let mut decoder = image::codecs::gif::GifDecoder::new(std::io::BufReader::new(file))
        .map_err(|e| e.to_string())?;
    let (canvas_w, canvas_h) = image::ImageDecoder::dimensions(&decoder);
    if u64::from(canvas_w) * u64::from(canvas_h) > 100_000_000 {
        return Err("GIF 画布尺寸过大".into());
    }
    let mut limits = image::Limits::default();
    limits.max_alloc = Some(512 * 1024 * 1024);
    decoder
        .set_limits(limits)
        .map_err(|e| format!("GIF 超出解码限制：{e}"))?;
    let mut frames = image::AnimationDecoder::into_frames(decoder);
    let mut out = Vec::new();
    let mut decoded_bytes = 0usize;
    let mut truncated = false;
    const MAX_GIF_FRAMES: usize = 200;
    const MAX_GIF_BYTES: usize = 96 * 1024 * 1024;
    loop {
        if out.len() >= MAX_GIF_FRAMES {
            truncated = true;
            break;
        }
        let Some(next) = frames.next() else {
            break;
        };
        match next {
            Ok(fr) => {
                let (num, den) = fr.delay().numer_denom_ms();
                let delay_ms = if den == 0 {
                    100
                } else {
                    ((num as f32 / den as f32).max(20.0)) as u32
                };
                let frame_bytes = fr.buffer().len();
                if frame_bytes > MAX_GIF_BYTES
                    || decoded_bytes.saturating_add(frame_bytes) > MAX_GIF_BYTES
                {
                    truncated = true;
                    break;
                }
                let image = fr.into_buffer();
                decoded_bytes = decoded_bytes.saturating_add(image.len());
                out.push(GifFrame {
                    image: Arc::new(image),
                    delay_ms,
                });
            }
            Err(_) => break,
        }
    }
    let first = out
        .first()
        .map(|f| Arc::clone(&f.image))
        .ok_or_else(|| "GIF 没有可显示的帧".to_string())?;
    let extra = if out.len() > 1 {
        if truncated {
            format!("GIF 动图 · 已预览前 {} 帧（动图过长已截断）", out.len())
        } else {
            format!("GIF 动图 · {} 帧", out.len())
        }
    } else {
        String::new()
    };
    let meta = FileMeta {
        width: first.width(),
        height: first.height(),
        page_count: 1,
        extra,
        ..Default::default()
    };
    Ok(DecodedImage {
        rgba: first,
        meta,
        kind: FileKind::Gif,
        layers: Vec::new(),
        gif_frames: out,
    })
}

// ---------------------------------------------------------------------------
// Ghostscript 便携管线：支持 CorelDRAW 导出的老版 .ai 与 EPS 刀版图
// ---------------------------------------------------------------------------

static RENDER_COUNTER: AtomicU64 = AtomicU64::new(0);

pub fn find_ghostscript() -> Option<PathBuf> {
    let mut candidates = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.push(
                dir.join("assets")
                    .join("gs")
                    .join("bin")
                    .join("gswin64c.exe"),
            );
            candidates.push(dir.join("gs").join("bin").join("gswin64c.exe"));
            // 单文件部署：exe 同级 assets
        }
    }
    candidates.push(
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("assets")
            .join("gs")
            .join("bin")
            .join("gswin64c.exe"),
    );
    candidates.into_iter().find(|p| p.is_file())
}

fn gs_root_dir(gs_exe: &Path) -> Option<PathBuf> {
    let bin = gs_exe.parent()?;
    bin.parent().map(|p| p.to_path_buf())
}

fn cleanup_stale_gs_dirs() {
    static CLEANED: OnceLock<()> = OnceLock::new();
    if CLEANED.set(()).is_err() {
        return;
    }
    let temp = std::env::temp_dir();
    let Ok(entries) = fs::read_dir(&temp) else {
        return;
    };
    let cutoff = Duration::from_secs(24 * 60 * 60);
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if !name_str.starts_with("yc-gs-") && !name_str.starts_with("kakaview-ai-") {
            continue;
        }
        let is_target = if name_str.starts_with("yc-gs-") {
            entry.file_type().map(|t| t.is_dir()).unwrap_or(false)
        } else {
            name_str.ends_with(".png")
                && entry.file_type().map(|t| t.is_file()).unwrap_or(false)
        };
        if !is_target {
            continue;
        }
        let modified = entry
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|m| m.elapsed().ok());
        if !modified.is_some_and(|age| age > cutoff) {
            continue;
        }
        let path = entry.path();
        if name_str.starts_with("yc-gs-") {
            let _ = fs::remove_dir_all(&path);
        } else {
            let _ = fs::remove_file(&path);
        }
    }
}

/// 建立一次性的运行目录（含 ASCII 输入副本、procset 前导脚本、CIDFSubst cidfmap）。
fn prepare_gs_workspace(input: &Path) -> Result<(PathBuf, PathBuf, Vec<String>), String> {
    cleanup_stale_gs_dirs();
    let counter = RENDER_COUNTER.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let base = std::env::temp_dir().join(format!("yc-gs-{pid}"));
    let run_dir = base.join(format!("r{counter}"));
    let res_dir = run_dir.join("Resource");
    let cidf_dir = res_dir.join("CIDFSubst");
    fs::create_dir_all(&cidf_dir).map_err(|e| format!("无法创建临时目录：{e}"))?;

    // ASCII 文件名副本，避免中文/空格路径在部分 PostScript 中的编码问题
    let ext = input.extension().and_then(|e| e.to_str()).unwrap_or("ai");
    let ascii_copy = run_dir.join(format!("input.{ext}"));
    fs::copy(input, &ascii_copy).map_err(|e| format!("复制临时文件失败：{e}"))?;

    // cidfmap：让 GS 能找到 Windows 中文字体（必须纯 ASCII 内容）
    let windir = std::env::var("WINDIR")
        .unwrap_or_else(|_| "C:/Windows".to_string())
        .replace('\\', "/");
    let cidfmap = format!(
        "/STSong-Light << /FileType /TrueType /Path ({windir}/Fonts/simsun.ttc) /SubfontID 0 /CSI [(GB1) 5] >> ;\n\
         /STSongStd-Light << /FileType /TrueType /Path ({windir}/Fonts/simsun.ttc) /SubfontID 0 /CSI [(GB1) 5] >> ;\n\
         /AdobeSongStd-Light << /FileType /TrueType /Path ({windir}/Fonts/simsun.ttc) /SubfontID 0 /CSI [(GB1) 5] >> ;\n\
         /AdobeHeitiStd-Regular << /FileType /TrueType /Path ({windir}/Fonts/simhei.ttf) /SubfontID 0 /CSI [(GB1) 5] >> ;\n\
         /SimSun << /FileType /TrueType /Path ({windir}/Fonts/simsun.ttc) /SubfontID 0 /CSI [(GB1) 5] >> ;\n\
         /SimSun-Bold << /FileType /TrueType /Path ({windir}/Fonts/simsun.ttc) /SubfontID 0 /CSI [(GB1) 5] >> ;\n\
         /NSimSun << /FileType /TrueType /Path ({windir}/Fonts/simsun.ttc) /SubfontID 0 /CSI [(GB1) 5] >> ;\n\
         /SimHei << /FileType /TrueType /Path ({windir}/Fonts/simhei.ttf) /SubfontID 0 /CSI [(GB1) 5] >> ;\n\
         /SimHei-Bold << /FileType /TrueType /Path ({windir}/Fonts/simhei.ttf) /SubfontID 0 /CSI [(GB1) 5] >> ;\n\
         /MicrosoftYaHei << /FileType /TrueType /Path ({windir}/Fonts/msyh.ttc) /SubfontID 0 /CSI [(GB1) 5] >> ;\n\
         /MicrosoftYaHei-Bold << /FileType /TrueType /Path ({windir}/Fonts/msyhbd.ttc) /SubfontID 0 /CSI [(GB1) 5] >> ;\n\
         /MicrosoftYaHeiUI << /FileType /TrueType /Path ({windir}/Fonts/msyh.ttc) /SubfontID 0 /CSI [(GB1) 5] >> ;\n\
         /KaiTi << /FileType /TrueType /Path ({windir}/Fonts/simkai.ttf) /SubfontID 0 /CSI [(GB1) 5] >> ;\n\
         /FangSong << /FileType /TrueType /Path ({windir}/Fonts/simfang.ttf) /SubfontID 0 /CSI [(GB1) 5] >> ;\n\
         /SourceHanSansSC-Regular << /FileType /TrueType /Path ({windir}/Fonts/msyh.ttc) /SubfontID 0 /CSI [(GB1) 5] >> ;\n\
         /NotoSansCJKsc-Regular << /FileType /TrueType /Path ({windir}/Fonts/msyh.ttc) /SubfontID 0 /CSI [(GB1) 5] >> ;\n\
         /MSung-Light << /FileType /TrueType /Path ({windir}/Fonts/mingliu.ttc) /SubfontID 0 /CSI [(CNS1) 4] >> ;\n\
         /PMingLiU << /FileType /TrueType /Path ({windir}/Fonts/mingliu.ttc) /SubfontID 0 /CSI [(CNS1) 4] >> ;\n\
         << /SubstFont /STSong-Light /CSI [(GB1) 5] >> .setcidfontsubst\n"
    );
    let _ = fs::write(cidf_dir.join("cidfmap"), cidfmap.as_bytes());

    let mut search_paths = vec![run_dir.to_string_lossy().replace('\\', "/")];
    if let Some(root) = find_ghostscript().as_deref().and_then(gs_root_dir) {
        for sub in ["Resource", "lib", "iccprofiles"] {
            let p = root.join(sub);
            if p.is_dir() {
                search_paths.push(p.to_string_lossy().replace('\\', "/"));
            }
        }
    }

    Ok((run_dir, ascii_copy, search_paths))
}

fn ps_escape(path: &Path) -> String {
    path.to_string_lossy()
        .replace('\\', "/")
        .replace('(', "\\(")
        .replace(')', "\\)")
}

/// 解析 BoundingBox，返回 (x0, y0, x1, y1)（单位 pt）。
fn parse_bounding_box(text: &str) -> Option<(f32, f32, f32, f32)> {
    let parse_line = |line: &str| -> Option<(f32, f32, f32, f32)> {
        let rest = line.split(':').nth(1)?.trim();
        if rest.starts_with('(') {
            return None; // (atend)
        }
        let nums: Vec<f32> = rest
            .split_whitespace()
            .filter_map(|s| s.parse::<f32>().ok())
            .collect();
        if nums.len() >= 4 {
            let (x0, y0, x1, y1) = (nums[0], nums[1], nums[2], nums[3]);
            if x1 > x0 && y1 > y0 && (x1 - x0) < 1_000_000.0 && (y1 - y0) < 1_000_000.0 {
                return Some((x0, y0, x1, y1));
            }
        }
        None
    };
    let mut hi_res = None;
    let mut bb = None;
    for line in text.lines() {
        if line.starts_with("%%HiResBoundingBox:") {
            hi_res = parse_line(line).or(hi_res);
        } else if line.starts_with("%%BoundingBox:") {
            bb = parse_line(line).or(bb);
        }
    }
    hi_res.or(bb)
}

pub fn render_ai_eps(path: &Path, full: bool) -> Result<DecodedImage, String> {
    render_ai_eps_cancellable(path, full, &|| false)
}

pub fn render_ai_eps_cancellable(
    path: &Path,
    full: bool,
    is_cancelled: &dyn Fn() -> bool,
) -> Result<DecodedImage, String> {
    if is_cancelled() {
        return Err("已取消 Ghostscript 转换".to_string());
    }
    let gs_exe = find_ghostscript()
        .ok_or_else(|| "未找到内置 Ghostscript（assets/gs/bin/gswin64c.exe）".to_string())?;

    let (run_dir, ascii_copy, search_paths) = prepare_gs_workspace(path)?;
    let base_dir = run_dir.parent().map(|p| p.to_path_buf());
    let result = run_gs_inner(
        path,
        &gs_exe,
        &run_dir,
        &ascii_copy,
        &search_paths,
        full,
        is_cancelled,
        None,
    );
    // 清理本次临时目录（尽力而为）
    let _ = fs::remove_dir_all(&run_dir);
    if let Some(base) = base_dir {
        let _ = fs::remove_dir(base);
    }
    result
}

fn read_gs_png(path: &Path) -> Option<RgbaImage> {
    let mut reader = image::ImageReader::open(path)
        .and_then(|r| r.with_guessed_format())
        .ok()?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(4096);
    limits.max_image_height = Some(4096);
    limits.max_alloc = Some(128 * 1024 * 1024);
    reader.limits(limits);
    let im = reader.decode().ok()?.into_rgba8();
    if im.width() >= 16 && im.height() >= 16 {
        Some(im)
    } else {
        None
    }
}

/// CorelDRAW 导出的老式 PostScript AI 使用私有图层/颜色扩展算子（Lb 10参、Xy 等），
/// 且其 Prolog 中的 initialize 调用行参数不平衡，直接跑 Adobe procset 会污染字典栈与颜色缓存。
/// 这里把其中的路径、颜色、线型指令精确翻译为 100% 标准 PostScript Level 2，再交给 Ghostscript 渲染。
fn translate_corel_to_ps(raw: &[u8]) -> String {
    let text = String::from_utf8_lossy(raw);
    let mut out = String::with_capacity(raw.len() * 2);
    let (mut cur_width, mut stroke_cmyk, mut fill_cmyk) = (
        1.0f32,
        (0.0f32, 0.0f32, 0.0f32, 1.0f32),
        (0.0f32, 0.0f32, 0.0f32, 1.0f32),
    );

    let fmt_num = |s: &str| -> String {
        let v = s.parse::<f32>().unwrap_or(0.0);
        let t = format!("{v:.4}");
        let t = t.trim_end_matches('0').trim_end_matches('.');
        if t.is_empty() || t == "-0" {
            "0".to_string()
        } else {
            t.to_string()
        }
    };
    let clamp01 = |v: f32| v.clamp(0.0, 1.0);
    let stroke_line = |c: (f32, f32, f32, f32), w: f32| -> String {
        format!(
            "{:.3} {:.3} {:.3} {:.3} setcmykcolor {:.3} setlinewidth stroke newpath",
            c.0,
            c.1,
            c.2,
            c.3,
            if w >= 0.35 { w } else { 0.85 }
        )
    };

    for line in text.lines() {
        let s = line.trim();
        if s.is_empty() || s.starts_with('%') || s.starts_with('(') {
            continue;
        }
        // 去掉行内括号字符串与 % 注释
        let mut cleaned = String::with_capacity(s.len());
        let mut depth = 0usize;
        let mut chars = s.chars().peekable();
        while let Some(ch) = chars.next() {
            if depth > 0 {
                if ch == '\\' {
                    let _ = chars.next();
                    continue;
                }
                if ch == '(' {
                    depth += 1;
                } else if ch == ')' {
                    depth = depth.saturating_sub(1);
                }
                continue;
            }
            if ch == '%' {
                break;
            }
            if ch == '(' {
                depth = 1;
                continue;
            }
            cleaned.push(ch);
        }
        let toks: Vec<&str> = cleaned.split_whitespace().collect();
        if toks.is_empty() {
            continue;
        }
        let op = toks[toks.len() - 1];
        let args = &toks[..toks.len() - 1];
        let nums: Option<Vec<f32>> = if args.iter().all(|a| a.parse::<f32>().is_ok()) {
            Some(
                args.iter()
                    .map(|a| a.parse::<f32>().unwrap_or(0.0))
                    .collect(),
            )
        } else {
            None
        };
        let nlen = nums.as_ref().map(|n| n.len()).unwrap_or(usize::MAX);

        match op {
            "m" if nlen == 2 => {
                out.push_str(&format!(
                    "{} {} moveto\n",
                    fmt_num(toks[0]),
                    fmt_num(toks[1])
                ));
            }
            "L" | "l" if nlen == 2 => {
                out.push_str(&format!(
                    "{} {} lineto\n",
                    fmt_num(toks[0]),
                    fmt_num(toks[1])
                ));
            }
            "c" | "C" if nlen == 6 => {
                let f: Vec<String> = toks[..6].iter().map(|t| fmt_num(t)).collect();
                out.push_str(&format!("{} curveto\n", f.join(" ")));
            }
            "v" if nlen == 4 => {
                out.push_str(&format!(
                    "{} {} {} {} currentpoint 6 2 roll curveto\n",
                    fmt_num(toks[0]),
                    fmt_num(toks[1]),
                    fmt_num(toks[2]),
                    fmt_num(toks[3])
                ));
            }
            "y" if nlen == 4 => {
                out.push_str(&format!(
                    "{} {} {} {} {} {} curveto\n",
                    fmt_num(toks[0]),
                    fmt_num(toks[1]),
                    fmt_num(toks[2]),
                    fmt_num(toks[3]),
                    fmt_num(toks[2]),
                    fmt_num(toks[3])
                ));
            }
            "h" => out.push_str("closepath\n"),
            "S" => out.push_str(&format!("{}\n", stroke_line(stroke_cmyk, cur_width))),
            "s" => out.push_str(&format!(
                "closepath {}\n",
                stroke_line(stroke_cmyk, cur_width)
            )),
            "F" => out.push_str(&format!(
                "{:.3} {:.3} {:.3} {:.3} setcmykcolor fill newpath\n",
                fill_cmyk.0, fill_cmyk.1, fill_cmyk.2, fill_cmyk.3
            )),
            "f" => out.push_str(&format!(
                "{:.3} {:.3} {:.3} {:.3} setcmykcolor closepath fill newpath\n",
                fill_cmyk.0, fill_cmyk.1, fill_cmyk.2, fill_cmyk.3
            )),
            "B" => out.push_str(&format!(
                "gsave {:.3} {:.3} {:.3} {:.3} setcmykcolor fill grestore {}\n",
                fill_cmyk.0,
                fill_cmyk.1,
                fill_cmyk.2,
                fill_cmyk.3,
                stroke_line(stroke_cmyk, cur_width)
            )),
            "b" => out.push_str(&format!(
                "closepath gsave {:.3} {:.3} {:.3} {:.3} setcmykcolor fill grestore {}\n",
                fill_cmyk.0,
                fill_cmyk.1,
                fill_cmyk.2,
                fill_cmyk.3,
                stroke_line(stroke_cmyk, cur_width)
            )),
            "N" | "n" => out.push_str("newpath\n"),
            "K" if nlen == 4 => {
                if let Some(n) = &nums {
                    stroke_cmyk = (clamp01(n[0]), clamp01(n[1]), clamp01(n[2]), clamp01(n[3]));
                }
            }
            "k" if nlen == 4 => {
                if let Some(n) = &nums {
                    fill_cmyk = (clamp01(n[0]), clamp01(n[1]), clamp01(n[2]), clamp01(n[3]));
                }
            }
            "G" if nlen == 1 => {
                if let Some(n) = &nums {
                    stroke_cmyk = (0.0, 0.0, 0.0, clamp01(1.0 - n[0]));
                }
            }
            "g" if nlen == 1 => {
                if let Some(n) = &nums {
                    fill_cmyk = (0.0, 0.0, 0.0, clamp01(1.0 - n[0]));
                }
            }
            "w" if nlen == 1 => {
                if let Some(n) = &nums {
                    cur_width = n[0].max(0.1);
                }
            }
            "J" if nlen == 1 => {
                if let Some(n) = &nums {
                    out.push_str(&format!("{} setlinecap\n", (n[0] as i32).clamp(0, 2)));
                }
            }
            "j" if nlen == 1 => {
                if let Some(n) = &nums {
                    out.push_str(&format!("{} setlinejoin\n", (n[0] as i32).clamp(0, 2)));
                }
            }
            "d" if toks.len() >= 3 && toks[0] == "[" && toks.iter().any(|t| *t == "]") => {
                out.push_str(&format!("{cleaned}\n"));
            }
            "q" | "Mb" => out.push_str("gsave\n"),
            "Q" | "MB" => out.push_str("grestore\n"),
            _ => {}
        }
    }
    out.push_str("showpage\n");
    out
}

fn write_minimal_prelude(run_dir: &Path) -> Result<PathBuf, String> {
    // 标准 EPS / 非 Corel AI：预定义 procset 字典（不主动执行 initialize，文档自身负责），
    // 仅初始化安全的 Adobe_packedarray 并补全 Adobe_ColorImage_AI6 空壳，避免污染字典栈。
    let procsets = include_bytes!("../assets/ai_procsets.ps");
    let mut prelude = Vec::with_capacity(procsets.len() + 2048);
    prelude.extend_from_slice(procsets);
    prelude.extend_from_slice(
        b"\n% KakaView minimal procset preload (no eager initialize)\n\
        /packedarray where not { /packedarray { array astore readonly } bind def } if\n\
        /setpacking where not { /setpacking { pop } bind def } if\n\
        /currentpacking where not { /currentpacking { false } bind def } if\n\
        /Adobe_packedarray where { pop Adobe_packedarray /initialize get exec } if\n\
        userdict /Adobe_ColorImage_AI6 8 dict dup begin /initialize {} bind def /terminate {} bind def end put\n\
        userdict /Adobe_ColorImage_AI6_vars 8 dict dup begin end put\n",
    );
    let prelude_path = run_dir.join("prelude.ps");
    fs::write(&prelude_path, &prelude).map_err(|e| format!("写入前导脚本失败：{e}"))?;
    Ok(prelude_path)
}

fn run_gs_inner(
    orig_path: &Path,
    gs_exe: &Path,
    run_dir: &Path,
    ascii_copy: &Path,
    search_paths: &[String],
    full: bool,
    is_cancelled: &dyn Fn() -> bool,
    max_px_override: Option<u32>,
) -> Result<DecodedImage, String> {
    use std::io::{Read, Seek, SeekFrom};
    use std::sync::Mutex;

    const CANCEL_ERR: &str = "已取消 Ghostscript 转换";
    const MAX_LOG_BYTES: usize = 64 * 1024;
    const TOTAL_BUDGET_SECS: u64 = 30;

    let total_start = Instant::now();
    let remaining_budget = || -> Option<Duration> {
        Duration::from_secs(TOTAL_BUDGET_SECS).checked_sub(total_start.elapsed())
    };

    let head_buf = read_head(orig_path, 512 * 1024).unwrap_or_default();
    let head_str = String::from_utf8_lossy(&head_buf);
    let mut bb = parse_bounding_box(&head_str);
    if bb.is_none()
        && let Ok(mut file) = fs::File::open(orig_path)
        && let Ok(meta) = file.metadata()
        && file
            .seek(SeekFrom::Start(meta.len().saturating_sub(128 * 1024)))
            .is_ok()
    {
        let mut tail = Vec::new();
        if file.take(128 * 1024).read_to_end(&mut tail).is_ok() {
            bb = parse_bounding_box(&String::from_utf8_lossy(&tail));
        }
    }

    let timeout = if full { 18 } else { 10 };
    let max_px = max_px_override.map(|v| v.max(1) as f32).unwrap_or(if full { 3000.0 } else { THUMB_EDGE as f32 });

    // 通用单次执行器：ps_files 按顺序传给 GS 执行
    let run_gs = |args: &[String],
                  ps_files: &[&Path],
                  timeout_secs: u64,
                  tag: &str|
     -> Result<(), (String, bool)> {
        if is_cancelled() {
            return Err((CANCEL_ERR.to_string(), true));
        }
        let budget = remaining_budget()
            .ok_or_else(|| ("矢量渲染超时（总耗时超限）".to_string(), true))?;
        if budget.is_zero() {
            return Err(("矢量渲染超时（总耗时超限）".to_string(), true));
        }

        let out_png = run_dir.join(format!("out-{tag}.png"));
        let _ = fs::remove_file(&out_png);
        let out_str = ps_escape(&out_png);
        let mut cmd = Command::new(gs_exe);
        cmd.arg("-q")
            .arg("-dNOPAUSE")
            .arg("-dBATCH")
            .arg("-dSAFER")
            .arg("-dAutoRotatePages=/None")
            .arg(format!("-I{}", search_paths.join(";")))
            .arg("-sDEVICE=png16m")
            .arg("-dTextAlphaBits=4")
            .arg("-dGraphicsAlphaBits=4")
            .arg("-dBackgroundColor=16#FFFFFF")
            .arg(format!("-sOutputFile={out_str}"));
        for a in args {
            cmd.arg(a);
        }
        for p in ps_files {
            cmd.arg(p);
        }
        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x08000000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }

        let mut child = cmd
            .spawn()
            .map_err(|e| (format!("无法启动 Ghostscript：{e}"), false))?;

        let stdout_buf = Arc::new(Mutex::new(Vec::<u8>::new()));
        let stderr_buf = Arc::new(Mutex::new(Vec::<u8>::new()));
        fn spawn_reader<R: Read + Send + 'static>(
            pipe: Option<R>,
            buf: Arc<Mutex<Vec<u8>>>,
        ) -> std::thread::JoinHandle<()> {
            std::thread::spawn(move || {
                let Some(mut pipe) = pipe else { return };
                let mut chunk = [0u8; 8192];
                loop {
                    match pipe.read(&mut chunk) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            if let Ok(mut data) = buf.lock() {
                                data.extend_from_slice(&chunk[..n]);
                                if data.len() > MAX_LOG_BYTES {
                                    let excess = data.len() - MAX_LOG_BYTES;
                                    data.drain(..excess);
                                }
                            }
                        }
                    }
                }
            })
        }
        let stdout_handle = spawn_reader(child.stdout.take(), Arc::clone(&stdout_buf));
        let stderr_handle = spawn_reader(child.stderr.take(), Arc::clone(&stderr_buf));

        let effective_timeout =
            Duration::from_secs(timeout_secs).min(remaining_budget().unwrap_or(Duration::ZERO));
        let start = Instant::now();
        let status_result: Result<std::process::ExitStatus, String> = loop {
            match child.try_wait() {
                Ok(Some(status)) => break Ok(status),
                Ok(None) => {
                    if is_cancelled() {
                        let _ = child.kill();
                        let _ = child.wait();
                        break Err(CANCEL_ERR.to_string());
                    }
                    if start.elapsed() >= effective_timeout {
                        let _ = child.kill();
                        let _ = child.wait();
                        break Err(if total_start.elapsed()
                            >= Duration::from_secs(TOTAL_BUDGET_SECS)
                        {
                            "矢量渲染超时（总耗时超限）".to_string()
                        } else {
                            format!("矢量渲染超时（超过 {timeout_secs} 秒）")
                        });
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
                Err(e) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    break Err(format!("读取渲染进程状态失败：{e}"));
                }
            }
        };

        let _ = stdout_handle.join();
        let _ = stderr_handle.join();

        let status = match status_result {
            Ok(s) => s,
            Err(e) => {
                let fatal = e == CANCEL_ERR || e.contains("超时");
                return Err((e, fatal));
            }
        };

        if status.success() && out_png.is_file() {
            return Ok(());
        }

        let stdout_bytes = stdout_buf.lock().map(|v| v.clone()).unwrap_or_default();
        let stderr_bytes = stderr_buf.lock().map(|v| v.clone()).unwrap_or_default();
        let stdout = String::from_utf8_lossy(&stdout_bytes);
        let stderr = String::from_utf8_lossy(&stderr_bytes);
        let err_line = stdout
            .lines()
            .chain(stderr.lines())
            .find(|l| l.starts_with("Error:"))
            .unwrap_or("");
        let last_lines: String = stderr
            .lines()
            .filter(|l| !l.trim().is_empty())
            .rev()
            .take(2)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect::<Vec<_>>()
            .join(" · ");
        let detail = if !err_line.is_empty() {
            err_line.to_string()
        } else if !last_lines.is_empty() {
            last_lines
        } else {
            format!("退出码 {:?}", status.code())
        };
        Err((format!("矢量解析失败：{detail}"), false))
    };

    let bbox_geometry = |pad: f32| -> (Vec<String>, f32, f32) {
        let (x0, y0, x1, y1) = bb.unwrap_or((0.0, 0.0, 595.0, 842.0));
        let bw = ((x1 - x0) + 2.0 * pad).max(16.0);
        let bh = ((y1 - y0) + 2.0 * pad).max(16.0);
        let min_dpi = if full { 36.0 } else { 0.01 };
        let dpi = ((max_px / bw.max(bh)) * 72.0).clamp(min_dpi, 300.0);
        let px_w = ((bw * dpi / 72.0).round() as i32).clamp(32, 4096);
        let px_h = ((bh * dpi / 72.0).round() as i32).clamp(32, 4096);
        (
            vec![format!("-g{}x{}", px_w, px_h), format!("-r{:.2}", dpi)],
            -x0 + pad,
            -y0 + pad,
        )
    };

    let is_corel = head_str.contains("CorelDRAW");
    let mut rendered: Option<image::RgbaImage> = None;
    let mut last_err = String::new();
    let mut fatal = false;

    if is_corel {
        let std_ps = run_dir.join("corel-clean.ps");
        fs::write(&std_ps, translate_corel_to_ps(&head_buf)).map_err(|e| e.to_string())?;
        let (args, tx, ty) = bbox_geometry(14.0);
        let trans_ps = run_dir.join("trans-corel.ps");
        fs::write(
            &trans_ps,
            format!("newpath {tx:.3} {ty:.3} translate\n").as_bytes(),
        )
        .map_err(|e| e.to_string())?;
        match run_gs(&args, &[&trans_ps, &std_ps], timeout, "corel") {
            Ok(()) => {
                if let Some(im) = read_gs_png(&run_dir.join("out-corel.png")) {
                    rendered = Some(im);
                }
            }
            Err((e, is_fatal)) => {
                last_err = e;
                fatal = is_fatal;
            }
        }
    }

    if rendered.is_none() && !fatal && !is_cancelled() && remaining_budget().is_some_and(|d| !d.is_zero()) {
        let prelude_path = write_minimal_prelude(run_dir)?;
        let empty_ps = run_dir.join("empty.ps");
        let _ = fs::write(&empty_ps, b"");
        // 策略 A：-dEPSCrop（标准 EPS / Illustrator PS 的理想裁切方式）
        let crop_dpi = if full {
            240.0
        } else {
            bb.map_or(54.0, |(x0, y0, x1, y1)| {
                (max_px * 72.0 / (x1 - x0).max(y1 - y0)).clamp(0.01, 54.0)
            })
        };
        let crop_args = vec!["-dEPSCrop".to_string(), format!("-r{crop_dpi:.3}")];
        match run_gs(
            &crop_args,
            &[&prelude_path, &empty_ps, ascii_copy],
            timeout,
            "epscrop",
        ) {
            Ok(()) => {
                if let Some(im) = read_gs_png(&run_dir.join("out-epscrop.png")) {
                    rendered = Some(im);
                }
            }
            Err((e, is_fatal)) => {
                last_err = e;
                fatal = is_fatal;
            }
        }
        if rendered.is_none() && !fatal && !is_cancelled() {
            let (args, tx, ty) = bbox_geometry(14.0);
            let trans_ps = run_dir.join("trans-body.ps");
            let _ = fs::write(
                &trans_ps,
                format!("newpath {tx:.3} {ty:.3} translate\n").as_bytes(),
            );
            match run_gs(
                &args,
                &[&prelude_path, &trans_ps, ascii_copy],
                timeout,
                "body",
            ) {
                Ok(()) => {
                    if let Some(im) = read_gs_png(&run_dir.join("out-body.png")) {
                        rendered = Some(im);
                    }
                }
                Err((e, _)) => {
                    if !last_err.contains("超时") && !last_err.starts_with(CANCEL_ERR) {
                        last_err = e;
                    }
                }
            }
        }
    }

    if is_cancelled() {
        return Err(CANCEL_ERR.to_string());
    }

    let img = rendered.ok_or_else(|| {
        if last_err.is_empty() {
            "矢量渲染失败".to_string()
        } else {
            last_err
        }
    })?;
    let trimmed = auto_trim_white(&img, 28).unwrap_or(img);
    let output_edge = if full { 4096 } else { THUMB_EDGE };
    let trimmed = if trimmed.width().max(trimmed.height()) > output_edge {
        thumbnail_rgba(&trimmed, output_edge)
    } else {
        trimmed
    };

    let kind = detect_kind(orig_path);
    let extra = if kind == FileKind::AiEps {
        if is_corel {
            "矢量 · CorelDRAW · EPS 格式无标准图层信息".into()
        } else {
            "矢量 · PostScript · EPS 格式无标准图层信息".into()
        }
    } else if is_corel {
        "矢量 · CorelDRAW".into()
    } else {
        "矢量 · PostScript".into()
    };
    let meta = FileMeta {
        width: trimmed.width(),
        height: trimmed.height(),
        page_count: 1,
        extra,
        ..Default::default()
    };
    Ok(DecodedImage {
        rgba: Arc::new(trimmed),
        meta,
        kind,
        layers: Vec::new(),
        gif_frames: Vec::new(),
    })
}

fn auto_trim_white(img: &RgbaImage, margin: u32) -> Option<RgbaImage> {
    let (w, h) = (img.width(), img.height());
    if w == 0 || h == 0 {
        return None;
    }
    let is_bg = |x: u32, y: u32| -> bool {
        let p = img.get_pixel(x, y);
        p[0] > 246 && p[1] > 246 && p[2] > 246
    };
    let mut min_x = w;
    let mut min_y = h;
    let mut max_x = 0;
    let mut max_y = 0;
    let mut found = false;
    let step = if w.max(h) > 1500 { 2 } else { 1 };
    let mut y = 0;
    while y < h {
        let mut x = 0;
        while x < w {
            if !is_bg(x, y) {
                found = true;
                min_x = min_x.min(x);
                min_y = min_y.min(y);
                max_x = max_x.max(x);
                max_y = max_y.max(y);
            }
            x += step;
        }
        y += step;
    }
    if !found {
        return None;
    }
    let x0 = min_x.saturating_sub(margin);
    let y0 = min_y.saturating_sub(margin);
    let x1 = (max_x + margin + 1).min(w);
    let y1 = (max_y + margin + 1).min(h);
    if x1 <= x0 + 8 || y1 <= y0 + 8 || (x0 == 0 && y0 == 0 && x1 == w && y1 == h) {
        return None;
    }
    Some(image::imageops::crop_imm(img, x0, y0, x1 - x0, y1 - y0).to_image())
}

pub fn decode_any(
    path: &Path,
    page: usize,
    full: bool,
    layer_index: Option<usize>,
) -> Result<DecodedImage, String> {
    decode_any_cancellable(path, page, full, layer_index, || true)
}

/// Decode with a cooperative cancellation callback. Formats whose decoder is a single
/// blocking call are checked before and after that call. PSD composition and vector
/// paths also use the checks between their major phases.
pub fn decode_any_cancellable(
    path: &Path,
    page: usize,
    full: bool,
    layer_index: Option<usize>,
    is_wanted: impl Fn() -> bool,
) -> Result<DecodedImage, String> {
    if !is_wanted() {
        return Err("已取消当前图片的解码".into());
    }
    const PSD_STREAMING_THRESHOLD: u64 = 256 * 1024 * 1024;
    const PSD_FALLBACK_LIMIT: u64 = 1024 * 1024 * 1024;
    let max_px = if full { 3200 } else { THUMB_EDGE };
    if let Some(li) = layer_index {
        if detect_kind(path) == FileKind::Psd {
            let result = decode_psd_single_layer_cancellable(path, li, &is_wanted).map(|mut d| {
                if d.rgba.width().max(d.rgba.height()) > max_px {
                    d.rgba = Arc::new(resize_rgba_longest_exact(
                        Arc::unwrap_or_clone(d.rgba),
                        max_px,
                    ));
                }
                d
            });
            return if is_wanted() { result } else { Err("已取消当前图片的解码".into()) };
        }
        return Err("当前文件格式不支持单独查看图层".to_string());
    }
    let result = match detect_kind(path) {
        FileKind::Psd if full => {
            let file_size = fs::metadata(path)
                .map(|metadata| metadata.len())
                .unwrap_or(0);
            let dims = crate::psd_preview::dimensions(path);
            let pixels = dims.map(|(width, height)| u64::from(width) * u64::from(height));
            let use_bounded_composite = file_size >= PSD_STREAMING_THRESHOLD
                || pixels.is_some_and(|count| count > 16_000_000);
            if !use_bounded_composite {
                decode_psd_cancellable_with_limit(path, true, Some(3200), &is_wanted)
            } else {
                match decode_psd_cancellable_with_limit(path, true, Some(3200), &is_wanted) {
                    Ok(mut image) => {
                        image.meta.extra = "大型 PSD/PSB · 快速合成图，图层面板未读取".into();
                        Ok(image)
                    }
                    Err(stream_error)
                        if file_size <= PSD_FALLBACK_LIMIT
                            && pixels.is_none_or(|count| {
                                count <= crate::psd_preview::MAX_COMPOSITE_PIXELS
                            }) =>
                    {
                        decode_psd_cancellable_with_limit(path, true, Some(3200), &is_wanted).map_err(|fallback_error| {
                            format!("{stream_error}；完整 PSD 解码也失败：{fallback_error}")
                        })
                    }
                    Err(error) => crate::psd_preview::embedded_preview(path)
                        .map(|mut preview| {
                            preview.meta.extra = format!(
                                "{} · 超大 PSD 使用内嵌预览，避免一次分配完整像素",
                                preview.meta.extra
                            );
                            preview
                        })
                        .ok_or(error),
                }
            }
        }
        FileKind::Psd => decode_psd_cancellable(path, false, &is_wanted),
        FileKind::Pdf | FileKind::AiPdf => decode_pdf(path, page, max_px),
        FileKind::Tiff => crate::tiff_pages::decode_tiff_frame(path, page, max_px),
        FileKind::AiEps | FileKind::Eps => render_ai_eps(path, full),
        FileKind::Svg => decode_svg(path, max_px),
        _ => decode_raster_cancellable(path, full, &is_wanted),
    };
    if is_wanted() {
        result
    } else {
        Err("已取消当前图片的解码".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exif_orientation_2x3_matches_reference_pixels() {
        let buf = RgbaImage::from_fn(2, 3, |x, y| {
            image::Rgba([(y * 2 + x) as u8, 0, 0, 255])
        });
        let expected: [(u32, u32, Vec<u8>); 9] = [
            (2, 3, vec![0, 1, 2, 3, 4, 5]),
            (2, 3, vec![0, 1, 2, 3, 4, 5]),
            (2, 3, vec![1, 0, 3, 2, 5, 4]),
            (2, 3, vec![5, 4, 3, 2, 1, 0]),
            (2, 3, vec![4, 5, 2, 3, 0, 1]),
            (3, 2, vec![0, 2, 4, 1, 3, 5]),
            (3, 2, vec![4, 2, 0, 5, 3, 1]),
            (3, 2, vec![5, 3, 1, 4, 2, 0]),
            (3, 2, vec![1, 3, 5, 0, 2, 4]),
        ];
        for (orientation, (w, h, pixels)) in expected.into_iter().enumerate() {
            let out = apply_exif_orientation(
                image::DynamicImage::ImageRgba8(buf.clone()),
                orientation as u16,
            )
            .into_rgba8();
            assert_eq!((out.width(), out.height()), (w, h), "orientation {orientation}");
            let actual: Vec<u8> = out.pixels().map(|p| p[0]).collect();
            assert_eq!(actual, pixels, "orientation {orientation}");
        }
    }

    #[test]
    fn exif_orientation_unknown_value_is_identity() {
        let img = image::DynamicImage::ImageRgba8(RgbaImage::from_fn(3, 2, |x, y| {
            image::Rgba([(y * 3 + x) as u8, 1, 2, 255])
        }));
        let out = apply_exif_orientation(img, 99);
        assert_eq!((out.width(), out.height()), (3, 2));
        assert_eq!(out.to_rgba8().pixels().map(|p| p[0]).collect::<Vec<_>>(), vec![0, 1, 2, 3, 4, 5]);
    }

    #[test]
    fn svg_decode_respects_max_px_and_intrinsic_size() {
        let dir = std::env::temp_dir().join(format!("kv-svg-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("icon.svg");
        std::fs::write(
            &p,
            br##"<svg xmlns="http://www.w3.org/2000/svg" width="100" height="50" viewBox="0 0 100 50"><rect width="100" height="50" fill="#336699"/></svg>"##,
        )
        .unwrap();

        let up = decode_svg(&p, 8192).unwrap();
        assert_eq!((up.rgba.width(), up.rgba.height()), (8192, 4096));
        assert!(up.rgba.width().max(up.rgba.height()) <= 8192);

        let native = decode_uncapped(&p, 0, FileKind::Svg, 0, &|| true).unwrap();
        assert_eq!((native.rgba.width(), native.rgba.height()), (100, 50));

        let wide_path = dir.join("banner.svg");
        std::fs::write(
            &wide_path,
            br##"<svg xmlns="http://www.w3.org/2000/svg" width="4000" height="1000"><rect width="4000" height="1000" fill="#ff0000"/></svg>"##,
        )
        .unwrap();
        let banner = decode_svg(&wide_path, 8192).unwrap();
        assert!(banner.rgba.width() <= 8192 && banner.rgba.height() <= 8192);
        assert_eq!(banner.rgba.width().max(banner.rgba.height()), 8192);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn psd_with_limit_respects_explicit_max_edge_and_layers_fallback() {
        use rust_motion_psd::builder::{LayerSpec, PixelData};
        use rust_motion_psd::{ColorMode, Compression, PsdBuilder};

        let dir = std::env::temp_dir().join(format!("kv-psd-limit-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();

        let (w, h) = (1200u32, 600u32);
        let mut b = PsdBuilder::new(w, h).compression(Compression::Rle);
        let mut rgba = Vec::with_capacity((w * h * 4) as usize);
        for _y in 0..h {
            for x in 0..w {
                let c: u8 = if x < w / 2 { 180 } else { 30 };
                rgba.extend_from_slice(&[c, 40, 200 - c, 255]);
            }
        }
        b.composite(PixelData::Rgba8(rgba));
        let p1 = dir.join("merged.psd");
        std::fs::write(&p1, b.to_bytes().unwrap()).unwrap();

        let scaled = decode_psd_cancellable_with_limit(&p1, false, Some(1024), || true).unwrap();
        assert_eq!(scaled.rgba.width(), 1024);
        assert_eq!(scaled.rgba.height(), 512);

        let thumb_default = decode_psd_cancellable(&p1, false, || true).unwrap();
        assert_eq!(thumb_default.rgba.width().max(thumb_default.rgba.height()), THUMB_EDGE);

        let mut b2 = PsdBuilder::new(w, h).color_mode(ColorMode::Rgb).compression(Compression::Rle);
        b2.push_layer(LayerSpec::new(
            "bg",
            0,
            0,
            w,
            h,
            PixelData::Rgba8((0..w * h).flat_map(|_| [200u8, 50, 60, 255]).collect()),
        ));
        let p2 = dir.join("layers_only.psd");
        let bytes2 = b2.to_bytes().unwrap();
        std::fs::write(&p2, &bytes2).unwrap();

        if let Ok(parsed) = rust_motion_psd::PsdFile::from_bytes(&bytes2)
            && !parsed.has_real_merged_data().unwrap_or(true)
        {
            let out = decode_psd_cancellable_with_limit(&p2, true, Some(1024), || true).unwrap();
            assert_eq!(out.rgba.width(), 1024);
            assert_eq!(out.rgba.height(), 512);
            assert_eq!(out.rgba.get_pixel(10, 10).0, [200, 50, 60, 255]);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn large_psb_preview_bounds_pixels_and_keeps_native_meta() {
        use rust_motion_psd::builder::{LayerSpec, PixelData};
        use rust_motion_psd::{Compression, PsdBuilder, Version};

        let dir = std::env::temp_dir().join(format!("kv-psb-preview-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("tall.psb");
        let (w, h) = (1440u32, 36540u32);
        let mut b = PsdBuilder::new(w, h)
            .version(Version::Psb)
            .compression(Compression::Rle);
        b.composite(PixelData::Rgba8(vec![200; (w * h * 4) as usize]));
        std::fs::write(&path, b.to_bytes().unwrap()).unwrap();
        crate::psd_layer_cache::clear_cache();

        let full = decode_any_cancellable(&path, 0, true, None, || true).unwrap();
        assert_eq!((full.meta.width, full.meta.height), (w, h));
        assert!(u64::from(full.rgba.width()) * u64::from(full.rgba.height()) <= 3200 * 3200);
        assert!(!crate::psd_layer_cache::is_cached(&path));

        let thumb = decode_any_cancellable(&path, 0, false, None, || true).unwrap();
        assert_eq!((thumb.meta.width, thumb.meta.height), (w, h));
        assert_eq!(thumb.rgba.width().max(thumb.rgba.height()), THUMB_EDGE);
        assert!(!crate::psd_layer_cache::is_cached(&path));
        let _ = std::fs::remove_file(&path);

        let layer_path = dir.join("layer.psb");
        let (lw, lh) = (900u32, 1200u32);
        let mut lb = PsdBuilder::new(lw, lh)
            .version(Version::Psb)
            .compression(Compression::Rle);
        lb.push_layer(LayerSpec::new(
            "bg",
            0,
            0,
            lw,
            lh,
            PixelData::Rgba8(vec![180; (lw * lh * 4) as usize]),
        ));
        std::fs::write(&layer_path, lb.to_bytes().unwrap()).unwrap();

        let layer = decode_any_cancellable(&layer_path, 0, true, Some(0), || true).unwrap();
        assert_eq!((layer.meta.width, layer.meta.height), (lw, lh));
        assert!(u64::from(layer.rgba.width()) * u64::from(layer.rgba.height()) <= 3200 * 3200);

        let overlay = decode_psd_layers_composite_bounded(&layer_path, &[0], Some(600), &|| true).unwrap();
        assert_eq!((overlay.meta.width, overlay.meta.height), (lw, lh));
        assert!(u64::from(overlay.rgba.width()) * u64::from(overlay.rgba.height()) <= 600 * 600);

        crate::psd_layer_cache::clear_cache();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn detect_kind_matches_extensions_case_insensitively() {
        assert_eq!(detect_kind(Path::new("a.PSD")), FileKind::Psd);
        assert_eq!(detect_kind(Path::new("a.psb")), FileKind::Psd);
        assert_eq!(detect_kind(Path::new("a.PDF")), FileKind::Pdf);
        assert_eq!(detect_kind(Path::new("a.EPS")), FileKind::Eps);
        assert_eq!(detect_kind(Path::new("a.Svg")), FileKind::Svg);
        assert_eq!(detect_kind(Path::new("a.GIF")), FileKind::Gif);
        assert_eq!(detect_kind(Path::new("a.JPG")), FileKind::Raster);
        assert_eq!(detect_kind(Path::new("a.webp")), FileKind::Raster);
        assert_eq!(detect_kind(Path::new("noext")), FileKind::Raster);
    }

    #[test]
    fn supported_extensions_filter_and_normalise_case() {
        assert!(is_supported_ext("PNG"));
        assert!(is_supported_ext("Tiff"));
        assert!(is_supported_ext("exr"));
        assert!(!is_supported_ext("exe"));
        assert!(!is_supported_ext(""));
    }

    #[test]
    fn raster_and_wic_paths_apply_exif_orientation() {
        let mut img = RgbaImage::new(4000, 3000);
        for (x, _y, px) in img.enumerate_pixels_mut() {
            *px = if x < 2000 {
                image::Rgba([230, 20, 20, 255])
            } else {
                image::Rgba([20, 20, 230, 255])
            };
        }
        let mut jpeg_bytes = Vec::new();
        image::DynamicImage::ImageRgba8(img)
            .write_to(
                &mut std::io::Cursor::new(&mut jpeg_bytes),
                image::ImageFormat::Jpeg,
            )
            .unwrap();
        // APP1 Exif segment with little-endian TIFF orientation = 6.
        let exif_app1: [u8; 36] = [
            0xFF, 0xE1, 0x00, 0x22, b'E', b'x', b'i', b'f', 0x00, 0x00, b'I', b'I', 0x2A, 0x00,
            0x08, 0x00, 0x00, 0x00, 0x01, 0x00, 0x12, 0x01, 0x03, 0x00, 0x01, 0x00, 0x00, 0x00,
            0x06, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        ];
        let mut with_exif = jpeg_bytes[..2].to_vec();
        with_exif.extend_from_slice(&exif_app1);
        with_exif.extend_from_slice(&jpeg_bytes[2..]);

        let dir = std::env::temp_dir().join(format!("kakaview-exif-test-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let jpg = dir.join("rot6.jpg");
        fs::write(&jpg, &with_exif).unwrap();

        let decoded = decode_raster(&jpg, false).unwrap();
        assert_eq!((decoded.meta.width, decoded.meta.height), (3000, 4000));
        assert_eq!((decoded.rgba.width(), decoded.rgba.height()), (216, 288));
        assert!(decoded.rgba.get_pixel(108, 72)[0] > 180);
        assert!(decoded.rgba.get_pixel(108, 216)[2] > 180);

        let wic_thumb = crate::fast_preview::jpeg_thumbnail(&jpg).expect("WIC jpeg_thumbnail");
        assert_eq!((wic_thumb.meta.width, wic_thumb.meta.height), (3000, 4000));
        let (tw, th) = (wic_thumb.rgba.width(), wic_thumb.rgba.height());
        assert!(wic_thumb.rgba.get_pixel(tw / 2, th / 4)[0] > 180);
        assert!(wic_thumb.rgba.get_pixel(tw / 2, th * 3 / 4)[2] > 180);

        let wic_full = crate::fast_preview::jpeg_full(&jpg).expect("WIC jpeg_full");
        assert_eq!((wic_full.meta.width, wic_full.meta.height), (3000, 4000));
        let (w, h) = (wic_full.rgba.width(), wic_full.rgba.height());
        assert_eq!(w.max(h) <= 3200, true);
        assert!(wic_full.rgba.get_pixel(w / 2, h / 4)[0] > 180);
        assert!(wic_full.rgba.get_pixel(w / 2, h * 3 / 4)[2] > 180);
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn display_thumbnail_downscales_oriented_dimensions() {
        let buf = RgbaImage::new(3, 2);
        let oriented = apply_exif_orientation(
            image::DynamicImage::ImageRgba8(buf),
            6,
        );
        let thumb = oriented.thumbnail(2, 2);
        assert_eq!((oriented.width(), oriented.height()), (2, 3));
        assert_eq!((thumb.width(), thumb.height()), (1, 2));
    }

    #[test]
    fn tiff_kind_and_pages_metadata() {
        assert_eq!(detect_kind(Path::new("photo.TIFF")), FileKind::Tiff);
        assert_eq!(detect_kind(Path::new("photo.tif")), FileKind::Tiff);
        assert_eq!(FileKind::Tiff.badge(), "TIF");
        assert!(FileKind::Tiff.supports_pages());
        assert!(FileKind::Pdf.supports_pages());
    }

    #[test]
    fn svg_vector_zoom_renders_high_resolution_pixels() {
        let dir = std::env::temp_dir().join(format!("kakaview-svg-zoom-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let svg_path = dir.join("shape.svg");
        fs::write(
            &svg_path,
            r##"<svg xmlns="http://www.w3.org/2000/svg" width="200" height="100"><rect width="200" height="100" fill="#3366cc"/></svg>"##,
        )
        .unwrap();
        let normal = decode_any(&svg_path, 0, true, None).unwrap();
        assert_eq!((normal.meta.width, normal.meta.height), (200, 100));
        assert_eq!(
            (normal.rgba.width(), normal.rgba.height()),
            (3200, 1600)
        );

        let zoomed = decode_vector_for_zoom(&svg_path, 0, 6000).unwrap();
        assert_eq!((zoomed.meta.width, zoomed.meta.height), (200, 100));
        assert!(zoomed.rgba.width() >= normal.rgba.width());
        assert!(zoomed.rgba.width() >= 6000);
        assert_eq!(zoomed.rgba.width() / zoomed.rgba.height(), 2);
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn encrypted_pdf_password_lifecycle() {
        let hex = concat!(
            "255044462d312e330a25e2e3cfd30a312030206f626a0a3c3c0a2f50726f6475",
            "636572203c346136623437643131333e0a3e3e0a656e646f626a0a322030206f",
            "626a0a3c3c0a2f54797065202f50616765730a2f436f756e7420310a2f4b6964",
            "73205b203420302052205d0a3e3e0a656e646f626a0a332030206f626a0a3c3c",
            "0a2f54797065202f436174616c6f670a2f50616765732032203020520a3e3e0a",
            "656e646f626a0a342030206f626a0a3c3c0a2f54797065202f506167650a2f52",
            "65736f7572636573203c3c0a3e3e0a2f4d65646961426f78205b20302e302030",
            "2e302032303020313030205d0a2f506172656e742032203020520a3e3e0a656e",
            "646f626a0a352030206f626a0a3c3c0a2f5620310a2f5220320a2f4c656e6774",
            "682034300a2f5020343239343936373239320a2f46696c746572202f5374616e",
            "646172640a2f4f203c6366646666373835313432643761393432666239653739",
            "6331393634653630633638366464313632623165323063353037323061343964",
            "6434616462346364643e0a2f55203c6637373435633165346465303263666166",
            "6338353862633932303239303636343264666339656636623263336436633636",
            "3132366661333464376634313739343e0a3e3e0a656e646f626a0a787265660a",
            "3020360a303030303030303030302036353533352066200a3030303030303030",
            "3135203030303030206e200a30303030303030303539203030303030206e200a",
            "30303030303030313138203030303030206e200a303030303030303136372030",
            "30303030206e200a30303030303030323631203030303030206e200a74726169",
            "6c65720a3c3c0a2f53697a6520360a2f526f6f742033203020520a2f496e666f",
            "2031203020520a2f4944205b203c363436313631333633353636333733363636",
            "3635333933373634363533383335333236313331333036363634333333313332",
            "33313635363233363336333333333e203c363436313631333633353636333733",
            "3636363635333933373634363533383335333236313331333036363634333333",
            "31333233313635363233363336333333333e205d0a2f456e6372797074203520",
            "3020520a3e3e0a7374617274787265660a3437350a2525454f460a"
        );
        let bytes: Vec<u8> = hex
            .as_bytes()
            .chunks_exact(2)
            .map(|pair| {
                let s = std::str::from_utf8(pair).unwrap();
                u8::from_str_radix(s, 16).unwrap()
            })
            .collect();
        let dir = std::env::temp_dir().join(format!("kakaview-pdf-pw-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let pdf_path = dir.join("encrypted.pdf");
        fs::write(&pdf_path, &bytes).unwrap();

        let err = decode_any(&pdf_path, 0, true, None)
            .err()
            .expect("encrypted PDF without password must fail");
        assert!(is_pdf_password_required_err(&err), "unexpected err: {err}");

        let err_wrong = decode_pdf_with_password(&pdf_path, 0, 800, Some("wrong-pass"))
            .err()
            .expect("wrong password must fail");
        assert!(is_pdf_password_required_err(&err_wrong));

        set_pdf_password(&pdf_path, "secret123");
        assert_eq!(get_pdf_password(&pdf_path).as_deref(), Some("secret123"));
        let decoded = decode_any(&pdf_path, 0, true, None).unwrap();
        assert_eq!(decoded.meta.page_count, 1);
        assert!(decoded.rgba.width() >= 800);
        let zoomed = decode_vector_for_zoom(&pdf_path, 0, 2000).unwrap();
        assert!(zoomed.rgba.width().max(zoomed.rgba.height()) >= 1800);

        clear_pdf_password(&pdf_path);
        assert_eq!(get_pdf_password(&pdf_path), None);
        fs::remove_dir_all(&dir).ok();
    }
}

#[cfg(test)]
mod cancellable_reader_tests {
    use super::*;

    #[test]
    fn cancellable_reader_aborts_mid_stream_and_maps_error() {
        let dir = std::env::temp_dir().join(format!("kv-decode-cancel-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let png_path = dir.join("big.png");
        // Large enough compressed input to span multiple BufReader reads.
        let img = RgbaImage::from_fn(1024, 1024, |x, y| {
            image::Rgba([((x * 7 + y * 13) % 256) as u8, ((x * 3) % 251) as u8, (y % 255) as u8, 255])
        });
        img.save(&png_path).unwrap();

        let counter = std::cell::Cell::new(0u32);
        let res = decode_raster_cancellable(&png_path, false, || {
            counter.set(counter.get() + 1);
            counter.get() < 4
        });
        assert!(res.is_err());
        assert!(res.err().map_or(false, |e| e.contains("已取消")));
        assert!(counter.get() >= 4, "reader must be polled repeatedly");

        let ok_res = decode_raster_cancellable(&png_path, false, || true).unwrap();
        assert_eq!(ok_res.meta.width, 1024);
        std::fs::remove_dir_all(&dir).ok();
    }
}

const MAX_UNCAPPED_PIXELS: u64 = 400_000_000;
const MAX_CLIPBOARD_PIXELS: u64 = 150_000_000;
const MAX_CLIPBOARD_EDGE: u32 = 8192;
const OVERSIZE_EXPORT_ERR: &str = "原图过大无法直接导出/复制，请使用缩放导出";

fn check_uncapped_pixels(w: u32, h: u32) -> Result<(), String> {
    if w == 0 || h == 0 || u64::from(w).saturating_mul(u64::from(h)) > MAX_UNCAPPED_PIXELS {
        return Err(OVERSIZE_EXPORT_ERR.into());
    }
    Ok(())
}

fn resize_rgba_longest_exact(src: RgbaImage, max_edge: u32) -> RgbaImage {
    if max_edge == 0 || src.width().max(src.height()) <= max_edge {
        return src;
    }
    let longest = src.width().max(src.height());
    let fit = |d: u32| ((u64::from(d) * u64::from(max_edge)) / u64::from(longest)).max(1) as u32;
    image::imageops::resize(
        &src,
        fit(src.width()),
        fit(src.height()),
        image::imageops::FilterType::Lanczos3,
    )
}

fn pdf_uncapped_max_px(pw: f32, ph: f32) -> u32 {
    (pw.max(ph) * 2.0).ceil().max(1.0) as u32
}

fn pdf_target_dims(pw: f32, ph: f32, max_px: u32) -> (u32, u32) {
    let scale = (max_px as f32 / pw.max(ph)).min(24.0);
    (
        (pw * scale).round().max(1.0) as u32,
        (ph * scale).round().max(1.0) as u32,
    )
}

fn svg_intrinsic_dims(path: &Path) -> Option<(f32, f32)> {
    let bytes = fs::read(path).ok()?;
    let opt = usvg::Options::default();
    let tree = usvg::Tree::from_data(&bytes, &opt).ok()?;
    let size = tree.size();
    Some((size.width().max(1.0), size.height().max(1.0)))
}

fn apply_wic_icc(path: &Path, rgba: &mut RgbaImage, icc: Option<&[u8]>) {
    match icc {
        Some(profile) if profile.get(16..20) == Some(b"RGB ") => {
            if crate::color_mgmt::is_srgb_profile(profile) {
                return;
            }
            if crate::color_mgmt::rgb_profile_to_srgba(rgba.as_mut(), profile) {
                return;
            }
            crate::icc::convert_icc_in_place(path, rgba);
        }
        _ => {
            crate::icc::convert_icc_in_place(path, rgba);
        }
    }
}

fn decode_wic_raster(
    path: &Path,
    max_edge: u32,
    is_wanted: &dyn Fn() -> bool,
) -> Result<DecodedImage, String> {
    if !is_wanted() {
        return Err("已取消当前图片的解码".into());
    }
    let mut dec = crate::region_decoder::RegionDecoder::open(path, 0, None, 1.0, None)
        .map_err(|e| format!("WIC 无法打开图片：{e}"))?;
    let (lw, lh) = dec.logical_size();
    if lw == 0 || lh == 0 {
        return Err("WIC 图片尺寸为空".into());
    }
    let target_edge = if max_edge == 0 || max_edge >= lw.max(lh) {
        None
    } else {
        Some(max_edge)
    };
    let mut rgba = match target_edge {
        Some(edge) => {
            let (img, _) = dec
                .decode_fit_cancellable(edge, &|| !is_wanted())
                .map_err(|e| if e == "cancelled" { "已取消当前图片的解码".into() } else { e })?;
            img
        }
        None => {
            check_uncapped_pixels(lw, lh)?;
            let img = dec
                .decode_region_cancellable([0, 0, lw, lh], 1.0, &|| !is_wanted())
                .map_err(|e| if e == "cancelled" { "已取消当前图片的解码".into() } else { e })?;
            img
        }
    };
    let icc = dec.icc_profile.clone();
    drop(dec);
    if !is_wanted() {
        return Err("已取消当前图片的解码".into());
    }
    let icc_present = icc.as_ref().is_some_and(|p| p.get(16..20) == Some(b"RGB "));
    if icc_present {
        apply_wic_icc(path, &mut rgba, icc.as_deref());
    }
    Ok(DecodedImage {
        rgba: Arc::new(rgba),
        meta: FileMeta {
            width: lw,
            height: lh,
            page_count: 1,
            color_mode: "RGB 颜色".into(),
            bit_depth: "8 位/通道".into(),
            dpi: String::new(),
            layer_count: 0,
            channels: 4,
            icc_present,
            extra: "WIC 解码".into(),
        },
        kind: FileKind::Raster,
        layers: Vec::new(),
        gif_frames: Vec::new(),
    })
}

fn decode_raster_uncapped(
    path: &Path,
    max_edge: u32,
    is_wanted: &dyn Fn() -> bool,
) -> Result<DecodedImage, String> {
    let image_result = (|| -> Result<DecodedImage, String> {
        let mut limits = image::Limits::default();
        limits.max_alloc = Some(2 * 1024 * 1024 * 1024u64);
        let file = fs::File::open(path).map_err(|e| format!("无法打开图片：{e}"))?;
        let wrapped = CancellableReader {
            inner: file,
            is_wanted,
        };
        let mut reader = image::ImageReader::new(std::io::BufReader::new(wrapped))
            .with_guessed_format()
            .map_err(|e| format!("无法识别图片格式：{e}"))?;
        reader.limits(limits);
        let mut decoder = reader
            .into_decoder()
            .map_err(|e| format!("无法创建图片解码器：{e}"))?;
        let (dw, dh) = image::ImageDecoder::dimensions(&decoder);
        let oriented_dims = if matches!(crate::exif_meta::exif_orientation(path), 5..=8) {
            (dh, dw)
        } else {
            (dw, dh)
        };
        if u64::from(oriented_dims.0).saturating_mul(u64::from(oriented_dims.1))
            > MAX_UNCAPPED_PIXELS
            || decoder.total_bytes() > 2 * 1024 * 1024 * 1024u64
        {
            return Err(OVERSIZE_EXPORT_ERR.into());
        }
        let original_type = decoder.original_color_type();
        let icc_present = decoder.icc_profile().ok().flatten().is_some();
        let channel_count = original_type.channel_count().max(1) as u16;
        let bits_per_channel = (original_type.bits_per_pixel() / channel_count).max(1);
        let img = image::DynamicImage::from_decoder(decoder)
            .map_err(|e| match e {
                image::ImageError::IoError(ref ioe)
                    if ioe.kind() == std::io::ErrorKind::Interrupted =>
                {
                    "已取消当前图片的解码".to_string()
                }
                other => format!("图片解码失败：{other}"),
            })?;
        if !is_wanted() {
            return Err("已取消当前图片的解码".into());
        }
        let img = apply_exif_orientation(img, crate::exif_meta::exif_orientation(path));
        let mut rgba = img.into_rgba8();
        if icc_present {
            crate::icc::convert_icc_in_place(path, &mut rgba);
        }
        if max_edge > 0 && rgba.width().max(rgba.height()) > max_edge {
            rgba = resize_rgba_longest_exact(rgba, max_edge);
        }
        Ok(DecodedImage {
            meta: FileMeta {
                width: rgba.width(),
                height: rgba.height(),
                page_count: 1,
                color_mode: raster_color_mode(original_type).into(),
                bit_depth: format!("{} 位/通道", bits_per_channel),
                channels: channel_count,
                icc_present,
                ..Default::default()
            },
            rgba: Arc::new(rgba),
            kind: FileKind::Raster,
            layers: Vec::new(),
            gif_frames: Vec::new(),
        })
    })();

    match image_result {
        Ok(decoded) => Ok(decoded),
        Err(err) if err == OVERSIZE_EXPORT_ERR || err.contains("已取消") || !is_wanted() => Err(err),
        Err(image_err) => decode_wic_raster(path, max_edge, is_wanted)
            .map_err(|wic_err| format!("{image_err}；WIC 解码也失败：{wic_err}")),
    }
}

pub fn decode_uncapped(
    path: &Path,
    page: usize,
    kind: FileKind,
    max_edge: u32,
    is_wanted: &dyn Fn() -> bool,
) -> Result<DecodedImage, String> {
    if !is_wanted() {
        return Err("已取消当前图片的解码".into());
    }
    match kind {
        FileKind::Raster => decode_raster_uncapped(path, max_edge, is_wanted),
        FileKind::Tiff => {
            if let Some((w, h)) = native_source_dimensions(path, page, FileKind::Tiff) {
                check_uncapped_pixels(w, h)?;
            }
            let edge = if max_edge == 0 { u32::MAX } else { max_edge };
            let mut decoded = crate::tiff_pages::decode_tiff_frame(path, page, edge)?;
            if !is_wanted() {
                return Err("已取消当前图片的解码".into());
            }
            if max_edge > 0 && decoded.rgba.width().max(decoded.rgba.height()) > max_edge {
                let scaled = resize_rgba_longest_exact(Arc::unwrap_or_clone(decoded.rgba), max_edge);
                decoded.meta.width = scaled.width();
                decoded.meta.height = scaled.height();
                decoded.rgba = Arc::new(scaled);
            } else {
                decoded.meta.width = decoded.rgba.width();
                decoded.meta.height = decoded.rgba.height();
            }
            Ok(decoded)
        }
        FileKind::Psd => {
            if let Some((w, h)) = crate::psd_preview::dimensions(path) {
                check_uncapped_pixels(w, h)?;
            }
            let limit = if max_edge == 0 { None } else { Some(max_edge) };
            if let Ok(mut reader) = crate::psd_rows::PsdRowReader::open(path)
                && reader.has_real_merged_data()
            {
                let (w, h) = (reader.width, reader.height);
                let rgba = if let Some(edge) = limit {
                    reader.decode_fit_rgba(edge, || is_wanted())?
                } else {
                    reader
                        .decode_region_rgba_cancellable(0, 0, w, h, &|| !is_wanted())
                        .map_err(|e| format!("PSD 合并图解码失败：{e}"))?
                };
                return Ok(DecodedImage {
                    rgba: Arc::new(rgba),
                    meta: FileMeta {
                        width: w,
                        height: h,
                        page_count: 1,
                        channels: reader.channels,
                        icc_present: reader.icc_profile.is_some(),
                        ..FileMeta::default()
                    },
                    kind: FileKind::Psd,
                    layers: Vec::new(),
                    gif_frames: Vec::new(),
                });
            }
            decode_psd_cancellable_with_limit(path, true, limit, || is_wanted())
        }
        FileKind::Pdf | FileKind::AiPdf => {
            let _guard = lock_pdfium();
            let pdfium = pdfium_instance()?;
            let pw_opt = get_pdf_password(path);
            let doc = load_pdf_doc(pdfium, path, pw_opt.as_deref())?;
            let target_px = if max_edge == 0 {
                let pages = doc.pages();
                let count = pages.len() as usize;
                if count == 0 {
                    return Err("PDF 文档没有页面".into());
                }
                let idx = page.min(count - 1) as pdfium_render::prelude::PdfPageIndex;
                let p = pages
                    .get(idx)
                    .map_err(|e| format!("读取第 {} 页失败：{e}", idx + 1))?;
                let pw = p.width().value.max(1.0);
                let ph = p.height().value.max(1.0);
                let (tw, th) = pdf_target_dims(pw, ph, pdf_uncapped_max_px(pw, ph));
                check_uncapped_pixels(tw, th)?;
                pdf_uncapped_max_px(pw, ph)
            } else {
                max_edge
            };
            let mut out = render_pdf_document(&doc, page, target_px, kind)?;
            if max_edge > 0 && out.rgba.width().max(out.rgba.height()) > max_edge {
                let scaled = resize_rgba_longest_exact(Arc::unwrap_or_clone(out.rgba), max_edge);
                out.rgba = Arc::new(scaled);
            }
            out.meta.width = out.rgba.width();
            out.meta.height = out.rgba.height();
            Ok(out)
        }
        FileKind::Svg => {
            if max_edge == 0 {
                let (w, h) = svg_intrinsic_dims(path).unwrap_or((1920.0, 1080.0));
                let target = w.ceil().max(h.ceil()).max(1.0) as u32;
                let mut out = decode_svg(path, target)?;
                let pw = w.round().max(1.0) as u32;
                let ph = h.round().max(1.0) as u32;
                if (out.rgba.width(), out.rgba.height()) != (pw, ph) {
                    out.rgba = Arc::new(image::imageops::resize(
                        out.rgba.as_ref(),
                        pw,
                        ph,
                        image::imageops::FilterType::Triangle,
                    ));
                }
                out.meta.width = out.rgba.width();
                out.meta.height = out.rgba.height();
                return Ok(out);
            }
            let mut out = decode_svg(path, max_edge)?;
            if out.rgba.width().max(out.rgba.height()) > max_edge {
                let scaled = resize_rgba_longest_exact(Arc::unwrap_or_clone(out.rgba), max_edge);
                out.rgba = Arc::new(scaled);
            }
            out.meta.width = out.rgba.width();
            out.meta.height = out.rgba.height();
            Ok(out)
        }
        FileKind::Gif => {
            let mut out = decode_gif(path)?;
            if max_edge > 0 && out.rgba.width().max(out.rgba.height()) > max_edge {
                let scaled = resize_rgba_longest_exact(Arc::unwrap_or_clone(out.rgba), max_edge);
                out.rgba = Arc::new(scaled);
            }
            out.meta.width = out.rgba.width();
            out.meta.height = out.rgba.height();
            Ok(out)
        }
        FileKind::AiEps | FileKind::Eps => {
            let target = if max_edge == 0 { 8000 } else { max_edge };
            let gs_exe = find_ghostscript()
                .ok_or_else(|| "未找到内置 Ghostscript（assets/gs/bin/gswin64c.exe）".to_string())?;
            let (run_dir, ascii_copy, search_paths) = prepare_gs_workspace(path)?;
            let result = run_gs_inner(
                path,
                &gs_exe,
                &run_dir,
                &ascii_copy,
                &search_paths,
                true,
                &|| !is_wanted(),
                Some(target),
            );
            let _ = fs::remove_dir_all(&run_dir);
            if let Some(base) = run_dir.parent() {
                let _ = fs::remove_dir(base);
            }
            let mut out = result?;
            if max_edge > 0 && out.rgba.width().max(out.rgba.height()) > max_edge {
                let scaled = resize_rgba_longest_exact(Arc::unwrap_or_clone(out.rgba), max_edge);
                out.rgba = Arc::new(scaled);
                out.meta.width = out.rgba.width();
                out.meta.height = out.rgba.height();
            }
            Ok(out)
        }
    }
}

pub fn decode_for_clipboard(
    path: &Path,
    page: usize,
    layer: Option<usize>,
) -> Result<DecodedImage, String> {
    let mut decoded = if let Some(li) = layer.filter(|_| detect_kind(path) == FileKind::Psd) {
        decode_psd_single_layer_cancellable(path, li, || true)?
    } else {
        decode_uncapped(path, page, detect_kind(path), 0, &|| true)?
    };
    let pixels = u64::from(decoded.rgba.width()).saturating_mul(u64::from(decoded.rgba.height()));
    if pixels > MAX_CLIPBOARD_PIXELS {
        let scaled = resize_rgba_longest_exact(Arc::unwrap_or_clone(decoded.rgba), MAX_CLIPBOARD_EDGE);
        decoded.rgba = Arc::new(scaled);
    }
    decoded.meta.width = decoded.rgba.width();
    decoded.meta.height = decoded.rgba.height();
    Ok(decoded)
}

pub fn native_source_dimensions(path: &Path, page: usize, kind: FileKind) -> Option<(u32, u32)> {
    match kind {
        FileKind::Raster => {
            let from_image = image::ImageReader::open(path)
                .and_then(|r| r.with_guessed_format())
                .ok()
                .and_then(|r| r.into_dimensions().ok());
            if let Some((w, h)) = from_image {
                if matches!(crate::exif_meta::exif_orientation(path), 5..=8) {
                    return Some((h, w));
                }
                return Some((w, h));
            }
            crate::region_decoder::RegionDecoder::open(path, 0, None, 1.0, None)
                .ok()
                .map(|dec| dec.logical_size())
        }
        FileKind::Psd => crate::psd_preview::dimensions(path),
        FileKind::Tiff => {
            let count = crate::tiff_pages::tiff_frame_count(path).max(1);
            crate::region_decoder::RegionDecoder::open(path, page.min(count - 1), None, 1.0, None)
                .ok()
                .map(|dec| dec.logical_size())
        }
        FileKind::Pdf | FileKind::AiPdf => {
            let _guard = lock_pdfium();
            let pdfium = pdfium_instance().ok()?;
            let pw_opt = get_pdf_password(path);
            let doc = load_pdf_doc(pdfium, path, pw_opt.as_deref()).ok()?;
            let pages = doc.pages();
            let count = pages.len() as usize;
            if count == 0 {
                return None;
            }
            let p = pages.get(page.min(count - 1) as pdfium_render::prelude::PdfPageIndex).ok()?;
            let pw = p.width().value.max(1.0);
            let ph = p.height().value.max(1.0);
            Some(pdf_target_dims(pw, ph, pdf_uncapped_max_px(pw, ph)))
        }
        FileKind::Svg => {
            let (w, h) = svg_intrinsic_dims(path)?;
            Some((w.round().max(1.0) as u32, h.round().max(1.0) as u32))
        }
        _ => None,
    }
}

pub fn decode_psd_layers_composite(
    path: &Path,
    layer_indices: &[usize],
    is_wanted: &dyn Fn() -> bool,
) -> Result<DecodedImage, String> {
    decode_psd_layers_composite_bounded(path, layer_indices, None, is_wanted)
}

pub fn decode_psd_layers_composite_bounded(
    path: &Path,
    layer_indices: &[usize],
    max_edge: Option<u32>,
    is_wanted: &dyn Fn() -> bool,
) -> Result<DecodedImage, String> {
    if !is_wanted() {
        return Err("已取消当前图片的解码".into());
    }
    if layer_indices.is_empty() {
        return Err("请至少勾选一个图层进行叠加预览".into());
    }
    let file = read_psd(path)?;
    let doc_w = u32::from(file.header.width);
    let doc_h = u32::from(file.header.height);
    let limit = max_edge.map(|edge| edge.max(1));
    if limit.is_none() {
        check_uncapped_pixels(doc_w, doc_h)?;
    }

    let (meta_base, layers) = crate::psd_rows::read_psd_meta_and_layers(path)
        .unwrap_or_else(|_| (FileMeta::default(), Vec::new()));
    let group_opa = group_opacity_factors(&layers);
    let (canvas, painted) = crate::psd_compose::compose_selected_layers(
        &file,
        layer_indices,
        limit,
        &group_opa,
        is_wanted,
    )?;
    if painted == 0 {
        return Err("所选图层均没有可显示的像素内容".into());
    }
    if !is_wanted() {
        return Err("已取消当前图片的解码".into());
    }
    drop(file);
    let meta = FileMeta {
        width: doc_w,
        height: doc_h,
        color_mode: format!("图层叠加（{} 层）", painted),
        layer_count: layers.iter().filter(|l| !l.is_group).count(),
        extra: "按勾选图层实时合成预览".into(),
        ..meta_base
    };
    Ok(DecodedImage {
        rgba: Arc::new(canvas),
        meta,
        kind: FileKind::Psd,
        layers,
        gif_frames: Vec::new(),
    })
}

#[cfg(test)]
mod psd_group_decode_tests {
    use super::*;
    use crate::psd_rows::psd_group_fixture;

    fn assert_close(actual: u8, expected: u8) {
        assert!(
            actual.abs_diff(expected) <= 2,
            "actual={actual} expected={expected}"
        );
    }

    #[test]
    fn both_layer_list_sources_agree_on_groups() {
        let path = psd_group_fixture::write_group_psd("agree");
        let (_, light) = crate::psd_rows::read_psd_meta_and_layers(&path).unwrap();
        let full = decode_psd(&path, true).unwrap();
        assert_eq!(full.meta.layer_count, 6);
        assert_eq!(light.len(), full.layers.len());
        assert_eq!(light.len(), 9);
        for (a, b) in light.iter().zip(full.layers.iter()) {
            assert_eq!(
                (
                    a.index,
                    a.name.as_str(),
                    a.depth,
                    a.is_group,
                    a.visible,
                    a.opacity,
                    a.collapsed_by_default
                ),
                (
                    b.index,
                    b.name.as_str(),
                    b.depth,
                    b.is_group,
                    b.visible,
                    b.opacity,
                    b.collapsed_by_default
                )
            );
        }
        crate::psd_layer_cache::clear_cache();
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn group_single_preview_and_composite_respect_children_and_group_opacity() {
        let path = psd_group_fixture::write_group_psd("preview");
        // 单独预览 GroupA（index 10）
        let ga = decode_psd_single_layer_cancellable(&path, 10, || true).unwrap();
        let p_atop = ga.rgba.get_pixel(8, 24).0;
        assert_eq!(p_atop[0], 255);
        assert_eq!(p_atop[1], 0);
        assert_eq!(p_atop[2], 0);
        assert_close(p_atop[3], 200);

        let p_b = ga.rgba.get_pixel(24, 8).0;
        assert_eq!(p_b[2], 255);
        assert_close(p_b[3], 100);

        // A_hidden 自身隐藏，在组预览里不显示
        assert_eq!(ga.rgba.get_pixel(40, 40).0[3], 0);
        // TopLayer 不属于 GroupA，不出现在组预览里
        assert_eq!(ga.rgba.get_pixel(4, 4).0[3], 0);

        // 单独预览隐藏组 HiddenGroup（index 3）仍能看到它内部自身可见的子层
        let hg = decode_psd_single_layer_cancellable(&path, 3, || true).unwrap();
        let inside = hg.rgba.get_pixel(24, 24).0;
        assert_eq!(inside[0], 255);
        assert_eq!(inside[1], 255);
        assert_close(inside[3], 255);

        // 勾选 A_top 与 B_only 叠加：应用祖先组不透明度（200/255 与 200/255*128/255）
        let comp = decode_psd_layers_composite(&path, &[9, 7], &|| true).unwrap();
        assert_close(comp.rgba.get_pixel(8, 24).0[3], 200);
        assert_close(comp.rgba.get_pixel(24, 8).0[3], 100);
        assert_eq!(comp.meta.layer_count, 6);
        assert_eq!(comp.layers.len(), 9);

        let desc_a = psd_group_pixel_descendants(&comp.layers, 10);
        assert_eq!(desc_a, vec![9, 7, 5]);
        assert_eq!(psd_group_pixel_descendants(&comp.layers, 8), vec![7]);
        assert!(psd_group_pixel_descendants(&comp.layers, 11).is_empty());

        crate::psd_layer_cache::clear_cache();
        let _ = std::fs::remove_file(&path);
    }
}
