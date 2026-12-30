//! 多页 TIFF 解码（基于 Windows WIC 多帧解码器）。
use std::os::windows::ffi::OsStrExt;
use std::path::Path;
use std::sync::Arc;

use image::{GenericImageView, RgbaImage};
use windows::Win32::Foundation::{GENERIC_READ, RPC_E_CHANGED_MODE};
use windows::Win32::Graphics::Imaging::{
    CLSID_WICImagingFactory, CLSID_WICTiffDecoder, GUID_WICPixelFormat32bppRGBA, IWICBitmapDecoder,
    IWICBitmapSource, IWICImagingFactory, WICBitmapDitherTypeNone, WICBitmapInterpolationModeFant,
    WICBitmapPaletteTypeCustom, WICDecodeMetadataCacheOnDemand,
};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize,
};
use windows::core::{Interface, PCWSTR};

use crate::decode::{DecodedImage, FileKind, FileMeta, apply_exif_orientation};

struct ComGuard(bool);

impl ComGuard {
    fn enter() -> Option<Self> {
        // SAFETY: 守卫仅在当前线程析构，并与成功的 CoInitializeEx 配对。
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        if hr.is_ok() || hr == RPC_E_CHANGED_MODE {
            Some(Self(hr.is_ok()))
        } else {
            None
        }
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.0 {
            // SAFETY: 与上面成功的 CoInitializeEx 配对。
            unsafe { CoUninitialize() };
        }
    }
}

fn wide_path(path: &Path) -> Option<Vec<u16>> {
    let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
    if wide.contains(&0) {
        return None;
    }
    wide.push(0);
    Some(wide)
}

unsafe fn open_tiff_decoder(
    factory: &IWICImagingFactory,
    path: &Path,
) -> Option<IWICBitmapDecoder> {
    let wide = wide_path(path)?;
    unsafe {
        let stream = factory.CreateStream().ok()?;
        stream
            .InitializeFromFilename(PCWSTR(wide.as_ptr()), GENERIC_READ.0)
            .ok()?;
        let decoder: IWICBitmapDecoder =
            CoCreateInstance(&CLSID_WICTiffDecoder, None, CLSCTX_INPROC_SERVER).ok()?;
        decoder
            .Initialize(&stream, WICDecodeMetadataCacheOnDemand)
            .ok()?;
        Some(decoder)
    }
}

/// 返回 TIFF 帧（页）数；非 TIFF、无法打开或读取失败时回退为 1。
pub fn tiff_frame_count(path: &Path) -> usize {
    let _com = ComGuard::enter();
    unsafe {
        let Ok(factory) = CoCreateInstance::<_, IWICImagingFactory>(
            &CLSID_WICImagingFactory,
            None,
            CLSCTX_INPROC_SERVER,
        ) else {
            return 1;
        };
        let Some(decoder) = open_tiff_decoder(&factory, path) else {
            return 1;
        };
        match decoder.GetFrameCount() {
            Ok(count) if count > 0 => count as usize,
            _ => 1,
        }
    }
}

/// 解码 TIFF 第 `page` 页（超界时钳制到最后一页），最长边限制为 `max_edge`。
/// `meta.width/height` 为应用 EXIF 转正后的显示原始帧尺寸（缩放前），真实像素尺寸见 `rgba`。
pub fn decode_tiff_frame(path: &Path, page: usize, max_edge: u32) -> Result<DecodedImage, String> {
    let max_edge = max_edge.max(1);
    let orientation = crate::exif_meta::exif_orientation(path);
    match decode_tiff_frame_wic(path, page, max_edge, orientation) {
        Ok(img) => Ok(img),
        Err(wic_err) => {
            let count = tiff_frame_count(path).max(1);
            let clamped = page.min(count - 1);
            if let Ok(img) = decode_tiff_fallback(path, clamped, count, max_edge, orientation) {
                return Ok(img);
            }
            Err(wic_err)
        }
    }
}

fn decode_tiff_fallback(
    path: &Path,
    page: usize,
    page_count: usize,
    max_edge: u32,
    orientation: u16,
) -> Result<DecodedImage, String> {
    let img = image::open(path).map_err(|e| format!("TIFF 解码失败：{e}"))?;
    let img = apply_exif_orientation(img, orientation);
    let (orig_w, orig_h) = img.dimensions();
    let mut rgba = if orig_w.max(orig_h) > max_edge {
        img.thumbnail(max_edge, max_edge).into_rgba8()
    } else {
        img.into_rgba8()
    };
    crate::icc::convert_icc_in_place(path, &mut rgba);
    let (width, height) = (orig_w, orig_h);
    let page_count = page_count.max(1);
    let extra = if page_count > 1 {
        let note = if page == 0 {
            ""
        } else {
            "（回退首帧像素）"
        };
        format!("第 {} / {} 页 · TIFF 多页{}", page + 1, page_count, note)
    } else {
        "TIFF".into()
    };
    Ok(DecodedImage {
        rgba: Arc::new(rgba),
        meta: FileMeta {
            width,
            height,
            page_count,
            color_mode: "TIFF 颜色".into(),
            bit_depth: "8 位/通道".into(),
            channels: 4,
            icc_present: false,
            extra,
            ..Default::default()
        },
        kind: FileKind::Tiff,
        layers: Vec::new(),
        gif_frames: Vec::new(),
    })
}

fn oriented_dims(w: u32, h: u32, orientation: u16) -> (u32, u32) {
    if matches!(orientation, 5..=8) {
        (h, w)
    } else {
        (w, h)
    }
}

fn scaled_dims(w: u32, h: u32, max_edge: u32) -> (u32, u32) {
    let longest = w.max(h);
    if longest <= max_edge || longest == 0 {
        return (w, h);
    }
    let fit = |d: u32| (u64::from(d) * u64::from(max_edge) / u64::from(longest)).max(1) as u32;
    (fit(w), fit(h))
}

fn decode_tiff_frame_wic(
    path: &Path,
    page: usize,
    max_edge: u32,
    orientation: u16,
) -> Result<DecodedImage, String> {
    let _com = ComGuard::enter().ok_or_else(|| "COM 初始化失败".to_string())?;
    // SAFETY: filename 已补 NUL 终止符；像素缓冲按目标 stride * height 分配。
    let (raw_rgba, out_w, out_h, source_w, source_h, count, icc_present) = unsafe {
        let factory: IWICImagingFactory =
            CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)
                .map_err(|e| format!("WIC 工厂创建失败：{e}"))?;
        let decoder = open_tiff_decoder(&factory, path)
            .ok_or_else(|| "WIC 无法打开 TIFF 文件".to_string())?;
        let count = decoder
            .GetFrameCount()
            .map_err(|e| format!("读取 TIFF 页数失败：{e}"))?
            .max(1) as usize;
        let index = page.min(count - 1) as u32;
        let frame = decoder
            .GetFrame(index)
            .map_err(|e| format!("读取 TIFF 第 {} 页失败：{e}", index + 1))?;
        let (mut w, mut h) = (0u32, 0u32);
        frame
            .GetSize(&mut w, &mut h)
            .map_err(|e| format!("读取 TIFF 尺寸失败：{e}"))?;
        if w == 0 || h == 0 {
            return Err("TIFF 页面尺寸为空".into());
        }
        let mut color_count = 0u32;
        let icc_present =
            frame.GetColorContexts(&mut [], &mut color_count).is_ok() && color_count > 0;

        let (out_w, out_h) = scaled_dims(w, h, max_edge);
        let need_scale = (out_w, out_h) != (w, h);
        let source_for_read: IWICBitmapSource = if need_scale {
            let scaler = factory
                .CreateBitmapScaler()
                .map_err(|e| format!("WIC 缩放器创建失败：{e}"))?;
            scaler
                .Initialize(&frame, out_w, out_h, WICBitmapInterpolationModeFant)
                .map_err(|e| format!("TIFF 缩放失败：{e}"))?;
            let converter = factory
                .CreateFormatConverter()
                .map_err(|e| format!("WIC 格式转换器创建失败：{e}"))?;
            converter
                .Initialize(
                    &scaler,
                    &GUID_WICPixelFormat32bppRGBA,
                    WICBitmapDitherTypeNone,
                    None,
                    0.0,
                    WICBitmapPaletteTypeCustom,
                )
                .map_err(|e| format!("TIFF 像素格式转换失败：{e}"))?;
            Interface::cast(&converter).map_err(|e| format!("WIC 接口转换失败：{e}"))?
        } else {
            let converter = factory
                .CreateFormatConverter()
                .map_err(|e| format!("WIC 格式转换器创建失败：{e}"))?;
            converter
                .Initialize(
                    &frame,
                    &GUID_WICPixelFormat32bppRGBA,
                    WICBitmapDitherTypeNone,
                    None,
                    0.0,
                    WICBitmapPaletteTypeCustom,
                )
                .map_err(|e| format!("TIFF 像素格式转换失败：{e}"))?;
            Interface::cast(&converter).map_err(|e| format!("WIC 接口转换失败：{e}"))?
        };

        let stride = out_w
            .checked_mul(4)
            .ok_or_else(|| "TIFF 行字节数溢出".to_string())?;
        let mut pixels = vec![0u8; (stride as usize).saturating_mul(out_h as usize)];
        source_for_read
            .CopyPixels(std::ptr::null(), stride, &mut pixels)
            .map_err(|e| format!("TIFF 像素读取失败：{e}"))?;
        (pixels, out_w, out_h, w, h, count, icc_present)
    };

    let mut rgba = apply_exif_orientation(
        image::DynamicImage::ImageRgba8(
            RgbaImage::from_raw(out_w, out_h, raw_rgba)
                .ok_or_else(|| "TIFF 像素缓冲长度不匹配".to_string())?,
        ),
        orientation,
    )
    .into_rgba8();
    crate::icc::convert_icc_in_place(path, &mut rgba);

    let (width, height) = oriented_dims(source_w, source_h, orientation);
    let selected_page = page.min(count - 1) + 1;
    let extra = if count > 1 {
        format!("第 {} / {} 页 · TIFF 多页", selected_page, count)
    } else {
        "TIFF".into()
    };
    Ok(DecodedImage {
        rgba: Arc::new(rgba),
        meta: FileMeta {
            width,
            height,
            page_count: count,
            color_mode: "TIFF 颜色".into(),
            bit_depth: "8 位/通道".into(),
            channels: 4,
            icc_present,
            extra,
            ..Default::default()
        },
        kind: FileKind::Tiff,
        layers: Vec::new(),
        gif_frames: Vec::new(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    // 手写无压缩 little-endian RGBA 多页 TIFF，避免测试依赖 image 之外的编码 crate。
    fn write_uncompressed_tiff(path: &Path, pages: &[(u32, u32, Vec<u8>)]) {
        let mut buf = Vec::new();
        buf.extend_from_slice(b"II*\0\x08\0\0\0");
        let mut ifd_offsets = Vec::new();
        let mut pixel_offsets = Vec::new();
        let mut cur = 8usize;
        for (_, _, data) in pages {
            // 12 tags * 12 + 2 (count + next IFD) + 4*2 (bits per sample array)
            ifd_offsets.push(cur as u32);
            cur += 2 + 12 * 12 + 4 + 8;
            pixel_offsets.push(cur as u32);
            cur += data.len();
        }
        buf.resize(cur, 0);
        for (i, (w, h, data)) in pages.iter().enumerate() {
            let ifd_off = ifd_offsets[i] as usize;
            let next_ifd = ifd_offsets.get(i + 1).copied().unwrap_or(0);
            let extra_off = ifd_off + 2 + 12 * 12 + 4;
            let entries: [(u16, u16, u32, u32); 11] = [
                (256, 4, 1, *w),
                (257, 4, 1, *h),
                (258, 3, 4, extra_off as u32),
                (259, 3, 1, 1),
                (262, 3, 1, 2),
                (273, 4, 1, pixel_offsets[i]),
                (277, 3, 1, 4),
                (278, 4, 1, *h),
                (279, 4, 1, data.len() as u32),
                (284, 3, 1, 1),
                (338, 3, 1, 2),
            ];
            let mut entry_bytes = Vec::new();
            entry_bytes.extend_from_slice(&(entries.len() as u16).to_le_bytes());
            for (tag, ty, cnt, val) in entries {
                entry_bytes.extend_from_slice(&tag.to_le_bytes());
                entry_bytes.extend_from_slice(&ty.to_le_bytes());
                entry_bytes.extend_from_slice(&cnt.to_le_bytes());
                if ty == 3 && cnt == 1 {
                    entry_bytes.extend_from_slice(&(val as u16).to_le_bytes());
                    entry_bytes.extend_from_slice(&0u16.to_le_bytes());
                } else {
                    entry_bytes.extend_from_slice(&val.to_le_bytes());
                }
            }
            entry_bytes.extend_from_slice(&next_ifd.to_le_bytes());
            buf[ifd_off..ifd_off + entry_bytes.len()].copy_from_slice(&entry_bytes);
            let bps_off = extra_off;
            if buf.len() < bps_off + 8 {
                buf.resize(bps_off + 8, 0);
            }
            for k in 0..4u32 {
                buf[bps_off + k as usize * 2..bps_off + k as usize * 2 + 2]
                    .copy_from_slice(&8u16.to_le_bytes());
            }
            if buf.len() < pixel_offsets[i] as usize + data.len() {
                buf.resize(pixel_offsets[i] as usize + data.len(), 0);
            }
            let poff = pixel_offsets[i] as usize;
            buf[poff..poff + data.len()].copy_from_slice(data);
        }
        std::fs::write(path, buf).unwrap();
    }

    #[test]
    fn multi_page_tiff_frame_count_and_pages() {
        let guard = crate::state::TempDir::create("kakaview-tiff-test");
        let dir = guard.0.clone();
        let path = dir.join("multi.tiff");
        let p1 = RgbaImage::from_fn(120, 60, |x, _| {
            if x < 60 {
                image::Rgba([255, 0, 0, 255])
            } else {
                image::Rgba([0, 0, 255, 255])
            }
        });
        let p2 = RgbaImage::from_pixel(80, 100, image::Rgba([0, 220, 0, 255]));
        write_uncompressed_tiff(
            &path,
            &[
                (120, 60, p1.as_raw().clone()),
                (80, 100, p2.as_raw().clone()),
            ],
        );

        assert_eq!(tiff_frame_count(&path), 2);
        let f0 = decode_tiff_frame(&path, 0, 50).unwrap();
        assert_eq!(f0.meta.page_count, 2);
        assert_eq!((f0.meta.width, f0.meta.height), (120, 60));
        assert_eq!(f0.meta.extra, "第 1 / 2 页 · TIFF 多页");
        assert_eq!(f0.rgba.width().max(f0.rgba.height()), 50);
        assert!(
            f0.rgba.get_pixel(5, 12)[0] > 200,
            "left should be red: {:?}",
            f0.rgba.get_pixel(5, 12)
        );
        assert!(
            f0.rgba.get_pixel(f0.rgba.width() - 5, 12)[2] > 200,
            "right should be blue"
        );

        let f1 = decode_tiff_frame(&path, 1, 1000).unwrap();
        assert_eq!((f1.rgba.width(), f1.rgba.height()), (80, 100));
        assert_eq!(f1.meta.extra, "第 2 / 2 页 · TIFF 多页");
        assert!(f1.rgba.get_pixel(10, 10)[1] > 200);

        let f9 = decode_tiff_frame(&path, 9, 1000).unwrap();
        assert_eq!((f9.rgba.width(), f9.rgba.height()), (80, 100));

        #[cfg(windows)]
        assert_viewer_pages(&path);
    }

    #[cfg(windows)]
    fn assert_viewer_pages(path: &Path) {
        use crate::state::ViewerState;
        use std::time::{Duration, Instant};

        let ctx = eframe::egui::Context::default();
        let mut state = ViewerState::new(crate::config::AppConfig::default());
        state.set_files(vec![path.to_path_buf()], 0);
        let ready = |state: &mut ViewerState, page, dims| {
            let deadline = Instant::now() + Duration::from_secs(8);
            while Instant::now() < deadline {
                state.tick_hi_res_rerender(&ctx);
                state.drain_results(&ctx);
                if state.engine.is_ready() && state.engine.is_key_active(path, page, None) {
                    let view = state.view.as_ref().expect("已就绪的 TIFF 应采用底图");
                    assert_eq!(view.key.page, page);
                    assert_eq!(state.page, page);
                    assert_eq!(state.page_count, 2);
                    assert_eq!(state.meta.page_count, 2);
                    assert_eq!(view.meta.page_count, 2);
                    assert_eq!((view.meta.width, view.meta.height), dims);
                    return;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            panic!("TIFF 第 {} 页未就绪：{:?}", page + 1, state.error);
        };
        ready(&mut state, 0, (120, 60));
        state.next_page();
        ready(&mut state, 1, (80, 100));
        state.prev_page();
        ready(&mut state, 0, (120, 60));
    }

    #[test]
    fn tiff_fallback_orientation_6_dims_not_double_swapped() {
        let dir = std::env::temp_dir().join(format!("kv-tiff-exif-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // Create a 40x80 uncompressed TIFF with EXIF orientation 6 via image TiffEncoder + tag injection.
        let tiff_path = dir.join("orient6.tiff");
        {
            let img = image::RgbImage::from_fn(40, 80, |x, y| {
                image::Rgb([(x % 256) as u8, (y % 256) as u8, 0])
            });
            image::DynamicImage::ImageRgb8(img)
                .save(&tiff_path)
                .unwrap();
        }
        // Inject orientation tag into IFD0 (rebuild IFD with 12 tags + Orientation=6).
        let raw = std::fs::read(&tiff_path).unwrap();
        assert_eq!(&raw[..2], b"II");
        let ifd_off = u32::from_le_bytes([raw[4], raw[5], raw[6], raw[7]]) as usize;
        let n = u16::from_le_bytes([raw[ifd_off], raw[ifd_off + 1]]) as usize;
        let entry_end = ifd_off + 2 + n * 12;
        // Append Orientation tag and patch count; entries are sorted or unsorted (TIFF readers accept unsorted, sort to be safe).
        let mut entries: Vec<[u8; 12]> = (0..n)
            .map(|i| {
                let mut e = [0u8; 12];
                e.copy_from_slice(&raw[ifd_off + 2 + i * 12..ifd_off + 2 + (i + 1) * 12]);
                e
            })
            .collect();
        let mut orient_entry = [0u8; 12];
        orient_entry[0] = 0x12;
        orient_entry[1] = 0x01; // tag 0x0112
        orient_entry[2] = 3; // SHORT
        orient_entry[4] = 1; // count=1
        orient_entry[8] = 6; // value=6
        entries.push(orient_entry);
        entries.sort_by_key(|e| u16::from_le_bytes([e[0], e[1]]));
        // Shift trailing data after entry_end by 12 bytes.
        let shift = 12usize;
        let mut out = Vec::with_capacity(raw.len() + shift);
        out.extend_from_slice(&raw[..ifd_off + 2]);
        for e in &entries {
            out.extend_from_slice(e);
        }
        out.extend_from_slice(&raw[entry_end..]);
        let delta = shift as u32;
        // Fix offsets of all pointer values > entry_end in IFD tags (count=4/8 tags with LONG/offset types)
        for i in 0..entries.len() {
            let base = ifd_off + 2 + i * 12;
            let ty = u16::from_le_bytes([out[base + 2], out[base + 3]]);
            let cnt =
                u32::from_le_bytes([out[base + 4], out[base + 5], out[base + 6], out[base + 7]]);
            if ty != 3 || cnt != 1 {
                let val = u32::from_le_bytes([
                    out[base + 8],
                    out[base + 9],
                    out[base + 10],
                    out[base + 11],
                ]) as usize;
                if val >= entry_end && val + shift <= out.len() {
                    let nv = val as u32 + delta;
                    out[base + 8..base + 12].copy_from_slice(&nv.to_le_bytes());
                }
            }
        }
        out[ifd_off..ifd_off + 2].copy_from_slice(&(n as u16 + 1).to_le_bytes());
        std::fs::write(&tiff_path, out).unwrap();

        assert_eq!(crate::exif_meta::exif_orientation(&tiff_path), 6);
        let fb = decode_tiff_fallback(&tiff_path, 0, 1, 1000, 6).unwrap();
        assert_eq!(
            (fb.meta.width, fb.meta.height),
            (80, 40),
            "fallback meta must be oriented once"
        );
        assert_eq!((fb.rgba.width(), fb.rgba.height()), (80, 40));
        std::fs::remove_dir_all(&dir).ok();
    }
}
