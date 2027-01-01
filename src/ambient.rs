//! Current-image ambient backdrop: the viewed image itself, upscaled and blurred,
//! fills the entire window (including beneath sidebars and header). Every panel is a
//! translucent layer stacked on top of it, so blurred shapes softly show through.
//!
//! Light mode veils the blurred photo with a cool-white translucent wash; dark mode
//! veils it with a deep blue-black wash. No Magnification / desktop capture is used.
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{Receiver, Sender};
use std::time::{Duration, Instant};

use eframe::egui::{self, Color32, Rect, TextureHandle, TextureOptions, Ui, pos2, vec2};

use crate::config::UiTheme;
use crate::theme;

// Keep the ambient backdrop transition close to the sharp image transition.
// A long backdrop fade leaves the previous image visible behind a newly loaded
// foreground during rapid navigation, which reads as a split or ghosted frame.
const FADE_SECS: f32 = 0.14;
const BLUR_EDGE: u32 = 140;
const BLUR_SIGMA: f32 = 9.0;
/// recents 存在性探测的缓存时长（首页每帧都会探测，2s 足够新鲜）
const RECENTS_PROBE_TTL: Duration = Duration::from_secs(2);

struct BgFrame {
    key: String,
    tex: TextureHandle,
    tex_light: TextureHandle,
    born: Instant,
}

pub struct AmbientBg {
    tx: Sender<BgRequest>,
    rx: Receiver<BgResult>,
    current: Option<BgFrame>,
    outgoing: Option<BgFrame>,
    requested_key: Option<String>,
    /// 无图（首页）时从 recents 里挑一张仍然存在的文件做色晕：按 recents 内容缓存探测结果，
    /// 避免每帧最多 8 次 `Path::is_file()` 系统调用。
    recents_probe: Option<(Vec<String>, Option<PathBuf>, Instant)>,
}

enum BgRequest {
    File(PathBuf),
    Memory {
        key: String,
        rgba: Arc<image::RgbaImage>,
    },
}

struct BgResult {
    key: String,
    rgba: image::RgbaImage,
    light: image::RgbaImage,
}

impl AmbientBg {
    pub fn new() -> Self {
        let (req_tx, req_rx) = std::sync::mpsc::channel::<BgRequest>();
        let (res_tx, res_rx) = std::sync::mpsc::channel::<BgResult>();
        std::thread::Builder::new()
            .name("kk-ambient-blur".into())
            .spawn(move || {
                while let Ok(req) = req_rx.recv() {
                    let mut latest = req;
                    loop {
                        while let Ok(next) = req_rx.try_recv() {
                            latest = next;
                        }
                        let computed = match &latest {
                            BgRequest::File(path) => {
                                let key = format!("file:{}", path.to_string_lossy());
                                load_small_rgba(path).map(|img| (key, img))
                            }
                            BgRequest::Memory { key, rgba } => {
                                Some((key.clone(), make_small_from_view(rgba)))
                            }
                        };
                        let Some((key, rgba)) = computed else {
                            break;
                        };
                        // Premultiply alpha over opaque base so transparent PNGs do not halo
                        let flat = flatten_on_base(&rgba);
                        let small = image::DynamicImage::ImageRgba8(flat)
                            .thumbnail(BLUR_EDGE, BLUR_EDGE)
                            .to_rgba8();
                        let blurred = image::imageops::blur(&small, BLUR_SIGMA);
                        let light = cool_duotone(&blurred);
                        let mut has_newer = false;
                        while let Ok(next) = req_rx.try_recv() {
                            latest = next;
                            has_newer = true;
                        }
                        if has_newer {
                            continue;
                        }
                        if res_tx
                            .send(BgResult {
                                key,
                                rgba: blurred,
                                light,
                            })
                            .is_err()
                        {
                            break;
                        }
                        break;
                    }
                }
            })
            .ok();

        Self {
            tx: req_tx,
            rx: res_rx,
            current: None,
            outgoing: None,
            requested_key: None,
            recents_probe: None,
        }
    }

    pub fn sync_with_view(
        &mut self,
        enabled: bool,
        view: Option<&Arc<image::RgbaImage>>,
        current_path: Option<&Path>,
        recents: &[String],
    ) {
        if !enabled {
            self.stop_activity();
            return;
        }
        // 切图期间 view 可能短暂为 None 或只是 provisional 缩略图。
        // 若当前图的小预览已在内存中，直接用它生成模糊背景，避免重复解码磁盘大图；
        // 否则后台优先读缩略图缓存，在新背景就绪前继续保留上一张模糊背景。
        if let Some(path) = current_path {
            let key = format!("file:{}", path.to_string_lossy());
            if self.requested_key.as_deref() != Some(key.as_str()) {
                self.requested_key = Some(key.clone());
                if let Some(view) = view {
                    let _ = self.tx.send(BgRequest::Memory {
                        key,
                        rgba: Arc::clone(view),
                    });
                } else {
                    let _ = self.tx.send(BgRequest::File(path.to_path_buf()));
                }
            }
            return;
        }

        // 首页每帧都会走到这里：recents 探测结果按内容缓存（`RECENTS_PROBE_TTL` 过期），不再每帧 is_file()
        let stale = self
            .recents_probe
            .as_ref()
            .map(|(snapshot, _, at)| {
                snapshot.as_slice() != recents || at.elapsed() > RECENTS_PROBE_TTL
            })
            .unwrap_or(true);
        if stale {
            let mut found: Option<PathBuf> = None;
            for r in recents.iter().take(8) {
                let p = PathBuf::from(r);
                if p.is_file() {
                    found = Some(p);
                    break;
                }
            }
            self.recents_probe = Some((recents.to_vec(), found, Instant::now()));
        }
        let chosen = self.recents_probe.as_ref().and_then(|(_, c, _)| c.clone());
        let key = chosen
            .as_ref()
            .map(|p| format!("file:{}", p.to_string_lossy()));
        if self.requested_key != key {
            self.requested_key = key;
            if let Some(p) = chosen {
                let _ = self.tx.send(BgRequest::File(p));
            }
        }
    }

    /// 背景未启用时停止轮询重绘与淡入淡出，并丢弃尚未上屏的后台结果；
    /// 已生成且键匹配的纹理保留在缓存中，重新开启时无需再次解码。
    pub fn stop_activity(&mut self) {
        while self.rx.try_recv().is_ok() {}
        self.outgoing = None;
        self.requested_key = self.current.as_ref().map(|f| f.key.clone());
    }

    fn poll(&mut self, ctx: &egui::Context) {
        while let Ok(res) = self.rx.try_recv() {
            if self.requested_key.as_deref() != Some(res.key.as_str()) {
                continue;
            }
            if self.current.as_ref().map(|f| f.key.as_str()) == Some(res.key.as_str()) {
                continue;
            }
            let ci = egui::ColorImage::from_rgba_unmultiplied(
                [res.rgba.width() as usize, res.rgba.height() as usize],
                res.rgba.as_raw(),
            );
            let tex = ctx.load_texture("kk-ambient-blur", ci, TextureOptions::LINEAR);
            let ci_l = egui::ColorImage::from_rgba_unmultiplied(
                [res.light.width() as usize, res.light.height() as usize],
                res.light.as_raw(),
            );
            let tex_light = ctx.load_texture("kk-ambient-blur-cool", ci_l, TextureOptions::LINEAR);
            self.outgoing = self.current.take();
            self.current = Some(BgFrame {
                key: res.key,
                tex,
                tex_light,
                born: Instant::now(),
            });
        }
        let pending =
            self.current.as_ref().map(|f| f.key.as_str()) != self.requested_key.as_deref();
        let animating = self.outgoing.is_some()
            || self
                .current
                .as_ref()
                .map(|f| f.born.elapsed().as_secs_f32() < FADE_SECS)
                .unwrap_or(false);
        if pending {
            ctx.request_repaint_after(Duration::from_millis(40));
        } else if animating {
            ctx.request_repaint_after(Duration::from_millis(16));
        }
    }

    /// Paint blurred image full-bleed, then overlay a theme veil (translucent gradient)
    /// so blurred colors show through while UI stays crisp and legible.
    pub fn paint(&mut self, ui: &Ui, rect: Rect, theme_kind: UiTheme) -> bool {
        self.poll(ui.ctx());
        let p = theme::palette(theme_kind);
        let painter = ui.painter();
        painter.rect_filled(rect, 0.0, p.canvas);

        let fade_t = self
            .current
            .as_ref()
            .map(|f| (f.born.elapsed().as_secs_f32() / FADE_SECS).clamp(0.0, 1.0))
            .unwrap_or(1.0);
        if fade_t >= 1.0 {
            self.outgoing = None;
        }

        let is_light = matches!(theme_kind, UiTheme::Light);
        if let Some(out) = &self.outgoing {
            let t = if is_light { &out.tex_light } else { &out.tex };
            paint_cover(painter, rect, t, 1.0 - theme::ease_out_cubic(fade_t));
        }
        if let Some(cur) = &self.current {
            let t = if is_light { &cur.tex_light } else { &cur.tex };
            paint_cover(painter, rect, t, theme::ease_out_cubic(fade_t));
        }

        // Theme veil: cold-white or deep navy translucent gradient overlay.
        // In light mode: higher opacity in center (where the sharp main image sits),
        // slightly lower opacity at outer edges so soft color flows into the sidebars.
        if matches!(theme_kind, UiTheme::Light) {
            // 浅色：中性灰白薄纱，与 #F3F3F3 顶栏同色系（不再偏冰蓝）
            paint_veil(painter, rect, [243, 243, 244], [246, 246, 247], 78, 118);
        } else {
            paint_veil(painter, rect, [13, 18, 26], [12, 16, 24], 122, 136);
        }
        self.current.is_some()
    }
}

fn paint_cover(painter: &egui::Painter, rect: Rect, tex: &TextureHandle, alpha: f32) {
    if alpha <= 0.002 {
        return;
    }
    let tw = tex.size()[0].max(1) as f32;
    let th = tex.size()[1].max(1) as f32;
    let scale = (rect.width() / tw).max(rect.height() / th) * 1.16;
    let dw = tw * scale;
    let dh = th * scale;
    let draw_rect = Rect::from_center_size(rect.center(), vec2(dw, dh));
    painter.image(
        tex.id(),
        draw_rect,
        Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)),
        Color32::WHITE.gamma_multiply(alpha),
    );
}

fn paint_veil(
    painter: &egui::Painter,
    rect: Rect,
    edge: [u8; 3],
    center: [u8; 3],
    edge_a: u8,
    center_a: u8,
) {
    let mut mesh = egui::Mesh::default();
    let (xl, xr) = (rect.min.x, rect.max.x);
    let (yt, yb) = (rect.min.y, rect.max.y);
    // 3x3 grid for a smooth radial-like veil (edges clearer, center softer)
    let xs = [xl, xl + rect.width() * 0.3, xr - rect.width() * 0.3, xr];
    let ys = [yt, yt + rect.height() * 0.32, yb - rect.height() * 0.25, yb];
    let alphas = [
        [edge_a, edge_a, edge_a, edge_a],
        [edge_a, center_a, center_a, edge_a],
        [edge_a, center_a, center_a, edge_a],
        [edge_a, edge_a, edge_a, edge_a],
    ];
    for r in 0..4 {
        for c in 0..4 {
            let a = alphas[r][c];
            let rgb = if r == 0 || r == 3 || c == 0 || c == 3 {
                edge
            } else {
                center
            };
            mesh.vertices.push(egui::epaint::Vertex {
                pos: pos2(xs[c], ys[r]),
                uv: pos2(0.0, 0.0),
                color: Color32::from_rgba_unmultiplied(rgb[0], rgb[1], rgb[2], a),
            });
        }
    }
    for r in 0..3 {
        for c in 0..3 {
            let i = (r * 4 + c) as u32;
            mesh.indices
                .extend_from_slice(&[i, i + 1, i + 5, i, i + 5, i + 4]);
        }
    }
    painter.add(egui::Shape::mesh(mesh));
}

/// Map blurred photo luminance onto a neutral gray duotone (soft gray to near-white),
/// so the ambient backdrop stays in the same neutral family as the #F3F3F3 title bar
/// while still showing soft blurred light-and-shadow shapes beneath translucent panels.
/// （浅色不再用冰蓝双色调——那会和 #F3F3F3 的顶栏撞成"一个浅色一个冷白"。）
fn cool_duotone(src: &image::RgbaImage) -> image::RgbaImage {
    let mut out = image::RgbaImage::new(src.width(), src.height());
    // 中性灰暗部 #CDCDD0 -> 中性白 #F7F7F8（亮度范围与原冰蓝版一致，只去掉蓝色调）
    let lo = [205.0f32, 206.0, 209.0];
    let hi = [247.0f32, 247.0, 248.0];
    for (x, y, px) in src.enumerate_pixels() {
        let luma = (0.299 * px[0] as f32 + 0.587 * px[1] as f32 + 0.114 * px[2] as f32) / 255.0;
        // S-curve gentle contrast so blurred patches are clearly readable
        let t = (luma * 1.15 - 0.06).clamp(0.0, 1.0);
        let dst = out.get_pixel_mut(x, y);
        for c in 0..3 {
            dst[c] = (lo[c] + (hi[c] - lo[c]) * t).round().clamp(0.0, 255.0) as u8;
        }
        dst[3] = 255;
    }
    out
}

fn flatten_on_base(src: &image::RgbaImage) -> image::RgbaImage {
    let mut out = src.clone();
    for px in out.pixels_mut() {
        let a = px[3] as f32 / 255.0;
        for c in 0..3 {
            px[c] = (px[c] as f32 * a + 235.0 * (1.0 - a)).round() as u8;
        }
        px[3] = 255;
    }
    out
}

fn make_small_from_view(view: &image::RgbaImage) -> image::RgbaImage {
    let flat = flatten_on_base(view);
    image::DynamicImage::ImageRgba8(flat)
        .thumbnail(BLUR_EDGE, BLUR_EDGE)
        .to_rgba8()
}

fn load_small_rgba(path: &Path) -> Option<image::RgbaImage> {
    if let Some(c) = crate::thumb_cache::load(path, 0, 288) {
        return Some(c);
    }
    let ext = path
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if matches!(ext.as_str(), "psd" | "psb") {
        if let Some(d) = crate::psd_preview::embedded_preview(path) {
            return Some(image::imageops::thumbnail(
                d.rgba.as_ref(),
                BLUR_EDGE,
                BLUR_EDGE,
            ));
        }
        if let Some(img) = crate::psd_rows::PsdRowReader::open(path)
            .ok()
            .filter(|r| r.has_real_merged_data())
            .and_then(|mut r| r.decode_fit_rgba(320, || true).ok())
        {
            return Some(image::imageops::thumbnail(&img, BLUR_EDGE, BLUR_EDGE));
        }
        return None;
    }
    if matches!(ext.as_str(), "jpg" | "jpeg" | "png") {
        if let Some(d) = crate::fast_preview::jpeg_thumbnail(path)
            .or_else(|| crate::fast_preview::png_thumbnail(path))
        {
            return Some(image::imageops::thumbnail(
                d.rgba.as_ref(),
                BLUR_EDGE,
                BLUR_EDGE,
            ));
        }
    }
    if !matches!(
        ext.as_str(),
        "jpg" | "jpeg" | "bmp" | "gif" | "webp" | "ico" | "tga"
    ) {
        return None;
    }
    let mut limits = image::Limits::default();
    limits.max_alloc = Some(128 * 1024 * 1024);
    let mut reader = image::ImageReader::open(path)
        .ok()?
        .with_guessed_format()
        .ok()?;
    reader.limits(limits);
    let decoder = reader.into_decoder().ok()?;
    let (w, h) = image::ImageDecoder::dimensions(&decoder);
    if u64::from(w) * u64::from(h) > 16_000_000 {
        return None;
    }
    if image::ImageDecoder::total_bytes(&decoder) > 128 * 1024 * 1024 {
        return None;
    }
    let img = image::DynamicImage::from_decoder(decoder).ok()?;
    let img = crate::decode::apply_exif_orientation(img, crate::exif_meta::exif_orientation(path));
    Some(img.thumbnail(BLUR_EDGE, BLUR_EDGE).to_rgba8())
}
