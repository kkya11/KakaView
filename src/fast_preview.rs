//! Windows JPEG 首帧。仅接受系统解码器原生支持的低分辨率输出。
use std::cell::RefCell;
use std::os::windows::ffi::OsStrExt;
use std::path::Path;
use std::ptr;
use std::sync::Arc;

use image::RgbaImage;
use windows::Win32::Foundation::{GENERIC_READ, RPC_E_CHANGED_MODE};
use windows::Win32::Graphics::Imaging::{
    CLSID_WICImagingFactory, CLSID_WICJpegDecoder, CLSID_WICPngDecoder,
    GUID_WICPixelFormat24bppBGR, GUID_WICPixelFormat24bppRGB, GUID_WICPixelFormat32bppBGR,
    GUID_WICPixelFormat32bppBGRA, GUID_WICPixelFormat32bppRGBA, IWICBitmapDecoder,
    IWICBitmapSourceTransform, IWICImagingFactory, IWICJpegFrameDecode, WICBitmapDitherTypeNone,
    WICBitmapInterpolationModeFant, WICBitmapPaletteTypeCustom, WICBitmapTransformRotate0,
    WICDecodeMetadataCacheOnDemand, WICJpegFrameHeader, WICJpegScanTypeInterleaved, WICRect,
    WICJpegTransferMatrixBT601,
};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
    STGM_READ, STGM_SHARE_DENY_NONE,
};
use windows::Win32::UI::Shell::SHCreateStreamOnFileEx;
use windows::core::{Interface, PCWSTR};

use crate::decode::{DecodedImage, FileKind, FileMeta, apply_exif_orientation};

// 缩略图/预览用较低像素门槛覆盖普通相机与 4K 照片；3200 全尺寸预览仍要求较大原图。
const MIN_SMALL_SOURCE_PIXELS: u64 = 600_000;
const MIN_FULL_SOURCE_PIXELS: u64 = 12_000_000;
const TARGET_EDGE: u32 = 1200;
const DISPLAY_EDGE: u32 = 3200;
const MAX_PREVIEW_EDGE: u32 = 4096;
const MAX_FULL_PIXELS: u64 = 64_000_000;

thread_local! {
    static WIC_FACTORY: RefCell<Option<IWICImagingFactory>> = const { RefCell::new(None) };
}

pub(crate) fn wic_factory() -> Option<IWICImagingFactory> {
    WIC_FACTORY.with(|slot| {
        if let Some(factory) = slot.borrow().as_ref() {
            return Some(factory.clone());
        }
        // SAFETY: 工厂在线程局部生命周期内持有，本线程 COM apartment 保持初始化直到线程退出。
        let result = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        if !(result.is_ok() || result == RPC_E_CHANGED_MODE) {
            return None;
        }
        let factory: IWICImagingFactory =
            unsafe { CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER) }
                .ok()?;
        *slot.borrow_mut() = Some(factory.clone());
        Some(factory)
    })
}

/// 以共享读写/删除方式（STGM_SHARE_DENY_NONE）打开图片文件并交给 WIC 流式解码，
/// 避免缓存的解码器持有独占文件锁，导致外部软件（PS / 画图）覆盖保存该图片时报“文件被占用”。
pub(crate) unsafe fn open_wic_decoder_shared(
    factory: &IWICImagingFactory,
    path: &Path,
) -> windows::core::Result<IWICBitmapDecoder> {
    let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
    wide.push(0);
    unsafe {
        let stream = SHCreateStreamOnFileEx(
            PCWSTR(wide.as_ptr()),
            STGM_READ.0 | STGM_SHARE_DENY_NONE.0,
            0x80, // FILE_ATTRIBUTE_NORMAL
            false,
            None,
        )?;
        factory.CreateDecoderFromStream(&stream, std::ptr::null(), WICDecodeMetadataCacheOnDemand)
    }
}

fn min_source_pixels_for_target(target_edge: u32) -> u64 {
    if target_edge >= DISPLAY_EDGE {
        MIN_FULL_SOURCE_PIXELS
    } else {
        MIN_SMALL_SOURCE_PIXELS
    }
}

fn apply_rgb_icc(path: &Path, rgba: &mut RgbaImage) {
    crate::icc::convert_icc_in_place(path, rgba);
}

pub(crate) fn jpeg_preview(path: &Path) -> Option<DecodedImage> {
    let mut decoded = decode_jpeg(path, Some(TARGET_EDGE))?;
    if let Some(rgba) = Arc::get_mut(&mut decoded.rgba) {
        apply_rgb_icc(path, rgba);
    }
    Some(decoded)
}

pub(crate) fn jpeg_thumbnail(path: &Path) -> Option<DecodedImage> {
    let mut decoded = decode_jpeg(path, Some(crate::decode::THUMB_EDGE))?;
    if let Some(rgba) = Arc::get_mut(&mut decoded.rgba) {
        apply_rgb_icc(path, rgba);
    }
    Some(decoded)
}

pub(crate) fn jpeg_full(path: &Path) -> Option<DecodedImage> {
    decode_jpeg(path, Some(DISPLAY_EDGE))
}



pub(crate) fn png_preview(path: &Path) -> Option<DecodedImage> {
    let mut decoded = decode_png_inner(path, TARGET_EDGE, None)?;
    if let Some(rgba) = Arc::get_mut(&mut decoded.rgba) {
        apply_rgb_icc(path, rgba);
    }
    Some(decoded)
}

pub(crate) fn png_thumbnail(path: &Path) -> Option<DecodedImage> {
    let mut decoded = decode_png_inner(path, crate::decode::THUMB_EDGE, None)?;
    if let Some(rgba) = Arc::get_mut(&mut decoded.rgba) {
        apply_rgb_icc(path, rgba);
    }
    Some(decoded)
}

pub(crate) fn png_full(path: &Path) -> Option<DecodedImage> {
    decode_png_inner(path, DISPLAY_EDGE, None)
}

pub(crate) fn png_full_cancellable(path: &Path, is_wanted: &dyn Fn() -> bool) -> Option<DecodedImage> {
    decode_png_inner(path, DISPLAY_EDGE, Some(is_wanted))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RasterRegion {
    pub x: u32,
    pub y: u32,
    pub rgba: RgbaImage,
}

/// 解码原图的一个可见区域，返回的坐标按 EXIF 方向校正后的图像坐标计算。
/// WIC 只把请求区域转换为 RGBA，避免为超大图建立完整尺寸的 CPU 缓冲。
pub(crate) fn decode_raster_region(
    path: &Path,
    page: usize,
    requested: [u32; 4],
) -> Result<RasterRegion, String> {
    if path.as_os_str().encode_wide().any(|u| u == 0) {
        return Err("图片路径无效".into());
    }

    let orientation = crate::exif_meta::exif_orientation(path);
    let decoded: Result<RasterRegion, String> = unsafe {
        let factory = wic_factory().ok_or_else(|| "无法初始化 Windows 图片解码器".to_string())?;
        let decoder = open_wic_decoder_shared(&factory, path)
            .map_err(|error| format!("图片格式暂不支持高清区域解码：{error}"))?;
        let frame = decoder
            .GetFrame(page as u32)
            .map_err(|error| format!("无法读取图片帧：{error}"))?;
        let (mut source_width, mut source_height) = (0, 0);
        frame
            .GetSize(&mut source_width, &mut source_height)
            .map_err(|error| format!("无法读取图片尺寸：{error}"))?;
        if source_width == 0 || source_height == 0 {
            return Err("图片尺寸无效".into());
        }
        let (width, height) = if matches!(orientation, 5..=8) {
            (source_height, source_width)
        } else {
            (source_width, source_height)
        };
        let (x, y, region_width, region_height) = clamp_region(requested, width, height);
        if region_width == 0 || region_height == 0 {
            return Err("高清区域超出图片范围".into());
        }
        if u64::from(region_width) * u64::from(region_height) > 16_000_000 {
            return Err("高清区域超过安全解码尺寸".into());
        }
        let (raw_x, raw_y, raw_width, raw_height) = oriented_region_to_raw(
            [x, y, region_width, region_height],
            source_width,
            source_height,
            orientation,
        );
        let rect = WICRect {
            X: i32::try_from(raw_x).map_err(|_| "区域坐标超出解码范围")?,
            Y: i32::try_from(raw_y).map_err(|_| "区域坐标超出解码范围")?,
            Width: i32::try_from(raw_width).map_err(|_| "区域宽度超出解码范围")?,
            Height: i32::try_from(raw_height).map_err(|_| "区域高度超出解码范围")?,
        };
        let converter = factory
            .CreateFormatConverter()
            .map_err(|error| format!("无法准备高清区域：{error}"))?;
        converter
            .Initialize(
                &frame,
                &GUID_WICPixelFormat32bppRGBA,
                WICBitmapDitherTypeNone,
                None,
                0.0,
                WICBitmapPaletteTypeCustom,
            )
            .map_err(|error| format!("无法转换高清区域格式：{error}"))?;
        let stride = raw_width
            .checked_mul(4)
            .ok_or_else(|| "高清区域行宽溢出".to_string())?;
        let byte_count = usize::try_from(stride)
            .ok()
            .and_then(|stride| usize::try_from(raw_height).ok().and_then(|h| stride.checked_mul(h)))
            .ok_or_else(|| "高清区域内存尺寸溢出".to_string())?;
        let mut pixels = vec![0; byte_count];
        converter
            .CopyPixels(&rect, stride, &mut pixels)
            .map_err(|error| format!("无法解码高清区域：{error}"))?;
        let raw = RgbaImage::from_raw(raw_width, raw_height, pixels)
            .ok_or_else(|| "高清区域像素尺寸不匹配".to_string())?;
        let rgba = apply_exif_orientation(raw.into(), orientation).into_rgba8();
        if rgba.dimensions() != (region_width, region_height) {
            return Err("高清区域方向校正失败".into());
        }
        Ok(RasterRegion { x, y, rgba })
    };
    let mut decoded = decoded?;
    crate::icc::convert_icc_in_place(path, &mut decoded.rgba);
    Ok(decoded)
}

fn clamp_region(region: [u32; 4], width: u32, height: u32) -> (u32, u32, u32, u32) {
    let x = region[0].min(width);
    let y = region[1].min(height);
    let right = region[0].saturating_add(region[2]).min(width);
    let bottom = region[1].saturating_add(region[3]).min(height);
    (x, y, right.saturating_sub(x), bottom.saturating_sub(y))
}

fn oriented_region_to_raw(
    region: [u32; 4],
    raw_width: u32,
    raw_height: u32,
    orientation: u16,
) -> (u32, u32, u32, u32) {
    let [x, y, width, height] = region;
    match orientation {
        2 => (raw_width - x - width, y, width, height),
        3 => (raw_width - x - width, raw_height - y - height, width, height),
        4 => (x, raw_height - y - height, width, height),
        5 => (y, x, height, width),
        6 => (y, raw_height - x - width, height, width),
        7 => (raw_width - y - height, raw_height - x - width, height, width),
        8 => (raw_width - y - height, x, height, width),
        _ => (x, y, width, height),
    }
}

#[cfg(test)]
mod region_tests {
    use super::oriented_region_to_raw;
    use crate::decode::apply_exif_orientation;
    use image::RgbaImage;

    #[test]
    fn exif_oriented_regions_match_full_image_crops() {
        let raw = RgbaImage::from_fn(4, 3, |x, y| {
            image::Rgba([(y * 4 + x) as u8, 0, 0, 255])
        });

        for orientation in 1..=8 {
            let full = apply_exif_orientation(
                image::DynamicImage::ImageRgba8(raw.clone()),
                orientation,
            )
            .into_rgba8();
            let region = [1, 1, (full.width() - 1).min(2), (full.height() - 1).min(2)];
            let (raw_x, raw_y, raw_width, raw_height) =
                oriented_region_to_raw(region, raw.width(), raw.height(), orientation);
            let raw_crop = image::imageops::crop_imm(
                &raw, raw_x, raw_y, raw_width, raw_height,
            )
            .to_image();
            let oriented_crop = apply_exif_orientation(
                image::DynamicImage::ImageRgba8(raw_crop),
                orientation,
            )
            .into_rgba8();
            let expected = image::imageops::crop_imm(
                &full, region[0], region[1], region[2], region[3],
            )
            .to_image();

            assert_eq!(oriented_crop, expected, "orientation {orientation}");
        }
    }

    #[test]
    fn wic_region_decode_returns_requested_png_pixels() {
        let color = image::Rgba([180, 70, 25, 255]);
        let raw = RgbaImage::from_pixel(1200, 1200, color);
        let path = std::env::temp_dir().join(format!(
            "kakaview-region-test-{}-{}.png",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        raw.save(&path).expect("write test PNG");

        let preview = super::png_preview(&path).expect("decode PNG preview");
        assert_eq!(*preview.rgba.get_pixel(600, 600), color);

        let decoded = super::decode_raster_region(&path, 0, [200, 300, 4, 3])
            .expect("decode requested PNG region");
        assert_eq!((decoded.x, decoded.y), (200, 300));
        assert_eq!(decoded.rgba.dimensions(), (4, 3));
        assert_eq!(decoded.rgba, image::imageops::crop_imm(&raw, 200, 300, 4, 3).to_image());

        std::fs::remove_file(path).ok();
    }
}

/// Decode a large PNG through WIC's scaler so the worker never materializes the
/// full source-sized RGBA buffer. PNG files do not have JPEG-style native DCT
/// thumbnails, but WIC can stream the decoded source through its scaler and only
/// return the pixels needed by the viewer.
fn decode_png_inner(
    path: &Path,
    target_edge: u32,
    cancel: Option<&dyn Fn() -> bool>,
) -> Option<DecodedImage> {
    if cancel.is_some_and(|c| !c()) {
        return None;
    }
    let extension = path.extension()?.to_str()?;
    if !extension.eq_ignore_ascii_case("png") {
        return None;
    }
    let mut filename: Vec<u16> = path.as_os_str().encode_wide().collect();
    if filename.contains(&0) {
        return None;
    }
    filename.push(0);

    let orientation = crate::exif_meta::exif_orientation(path);
    let (rgba, source_width, source_height, channels, icc_present) = unsafe {
        let factory = wic_factory()?;
        let stream = factory.CreateStream().ok()?;
        stream
            .InitializeFromFilename(PCWSTR(filename.as_ptr()), GENERIC_READ.0)
            .ok()?;
        let decoder: IWICBitmapDecoder =
            CoCreateInstance(&CLSID_WICPngDecoder, None, CLSCTX_INPROC_SERVER).ok()?;
        decoder
            .Initialize(&stream, WICDecodeMetadataCacheOnDemand)
            .ok()?;
        let frame = decoder.GetFrame(0).ok()?;
        let (mut source_width, mut source_height) = (0, 0);
        frame.GetSize(&mut source_width, &mut source_height).ok()?;
        let source_pixels = u64::from(source_width) * u64::from(source_height);
        let min_source = if target_edge <= TARGET_EDGE {
            MIN_SMALL_SOURCE_PIXELS
        } else {
            MIN_FULL_SOURCE_PIXELS
        };
        let longest = u64::from(source_width.max(source_height));
        if source_pixels < min_source && longest < u64::from(target_edge) * 2 {
            return None;
        }
        let source_format = frame.GetPixelFormat().ok()?;
        let channels = if source_format == GUID_WICPixelFormat32bppBGR
            || source_format == GUID_WICPixelFormat32bppBGRA
            || source_format == GUID_WICPixelFormat32bppRGBA
        {
            4
        } else {
            3
        };
        let mut color_contexts = 0;
        frame.GetColorContexts(&mut [], &mut color_contexts).ok()?;

        let fit = |dim| {
            (u64::from(dim) * u64::from(target_edge))
                .div_ceil(longest)
                .max(1) as u32
        };
        let width = fit(source_width);
        let height = fit(source_height);
        let converter = factory.CreateFormatConverter().ok()?;
        converter
            .Initialize(
                &frame,
                &GUID_WICPixelFormat32bppRGBA,
                WICBitmapDitherTypeNone,
                None,
                0.0,
                WICBitmapPaletteTypeCustom,
            )
            .ok()?;
        let scaler = factory.CreateBitmapScaler().ok()?;
        scaler
            .Initialize(&converter, width, height, WICBitmapInterpolationModeFant)
            .ok()?;
        let stride = width.checked_mul(4)?;
        let bytes = usize::try_from(stride)
            .ok()?
            .checked_mul(usize::try_from(height).ok()?)?;
        let mut pixels = vec![0u8; bytes];
        if cancel.is_some() {
            copy_scaler_strips(&scaler, width, height, stride, &mut pixels, cancel)?;
        } else {
            scaler
                .CopyPixels(std::ptr::null(), stride, &mut pixels)
                .ok()?;
        }
        normalize_wic_rgba_channels(&mut pixels);
        (
            RgbaImage::from_raw(width, height, pixels)?,
            source_width,
            source_height,
            channels,
            color_contexts != 0,
        )
    };
    let rgba = apply_exif_orientation(rgba.into(), orientation).into_rgba8();
    let (source_width, source_height) = if matches!(orientation, 5..=8) {
        (source_height, source_width)
    } else {
        (source_width, source_height)
    };

    Some(DecodedImage {
        rgba: Arc::new(rgba),
        meta: FileMeta {
            width: source_width,
            height: source_height,
            page_count: 1,
            color_mode: "RGB 颜色".into(),
            bit_depth: "8 位/通道".into(),
            channels,
            icc_present,
            ..Default::default()
        },
        kind: FileKind::Raster,
        gif_frames: Vec::new(),
    })
}

fn normalize_wic_rgba_channels(pixels: &mut [u8]) {
    // This Windows WIC conversion path copies BGRA bytes despite reporting RGBA.
    for pixel in pixels.chunks_exact_mut(4) {
        pixel.swap(0, 2);
    }
}

unsafe fn copy_scaler_strips(
    scaler: &windows::Win32::Graphics::Imaging::IWICBitmapScaler,
    width: u32,
    height: u32,
    stride: u32,
    pixels: &mut [u8],
    cancel: Option<&dyn Fn() -> bool>,
) -> Option<()> {
    const STRIP_ROWS: u32 = 64;
    let stride_usize = usize::try_from(stride).ok()?;
    let strip_buf_len = stride_usize.checked_mul(STRIP_ROWS as usize)?;
    let mut strip_buf = vec![0u8; strip_buf_len];
    let mut y = 0u32;
    while y < height {
        if cancel.is_some_and(|c| !c()) {
            return None;
        }
        let rows = (height - y).min(STRIP_ROWS);
        let rect = WICRect {
            X: 0,
            Y: i32::try_from(y).ok()?,
            Width: i32::try_from(width).ok()?,
            Height: i32::try_from(rows).ok()?,
        };
        let len = stride_usize * rows as usize;
        unsafe {
            scaler
                .CopyPixels(&rect, stride, &mut strip_buf[..len])
                .ok()?;
        }
        let dst_offset = (y as usize).checked_mul(stride_usize)?;
        pixels.get_mut(dst_offset..dst_offset + len)?.copy_from_slice(&strip_buf[..len]);
        y += rows;
    }
    Some(())
}

fn decode_jpeg(path: &Path, target_edge: Option<u32>) -> Option<DecodedImage> {
    let extension = path.extension()?.to_str()?;
    if !extension.eq_ignore_ascii_case("jpg") && !extension.eq_ignore_ascii_case("jpeg") {
        return None;
    }
    let mut filename: Vec<u16> = path.as_os_str().encode_wide().collect();
    if filename.contains(&0) {
        return None;
    }
    filename.push(0);

    let orientation = crate::exif_meta::exif_orientation(path);
    // SAFETY: All COM objects are released on the thread's apartment before thread exit.
    // The filename is NUL terminated, and the final buffer is checked against the requested stride.
    let (rgba, source_width, source_height, icc_present) = unsafe {
        let factory = wic_factory()?;
        let stream = factory.CreateStream().ok()?;
        stream
            .InitializeFromFilename(PCWSTR(filename.as_ptr()), GENERIC_READ.0)
            .ok()?;
        let decoder: IWICBitmapDecoder =
            CoCreateInstance(&CLSID_WICJpegDecoder, None, CLSCTX_INPROC_SERVER).ok()?;
        decoder
            .Initialize(&stream, WICDecodeMetadataCacheOnDemand)
            .ok()?;
        let frame = decoder.GetFrame(0).ok()?;
        let (mut source_width, mut source_height) = (0, 0);
        frame.GetSize(&mut source_width, &mut source_height).ok()?;
        let source_pixels = u64::from(source_width) * u64::from(source_height);
        let source_edge = u64::from(source_width.max(source_height));
        let passes_size = match target_edge {
            Some(edge) => {
                source_pixels >= min_source_pixels_for_target(edge)
                    || source_edge >= u64::from(edge) * 2
            }
            None => source_pixels >= MIN_FULL_SOURCE_PIXELS,
        };
        if !passes_size || (target_edge.is_none() && source_pixels > MAX_FULL_PIXELS) {
            return None;
        }

        // 仅处理普通三通道交错 JPEG。WIC 输出保留源 RGB 字节和 ICC 标记，
        // 色彩管理仍由显示链路负责。
        let jpeg = frame.cast::<IWICJpegFrameDecode>().ok()?;
        let mut header = WICJpegFrameHeader::default();
        jpeg.GetFrameHeader(&mut header).ok()?;
        if header.cComponents != 3
            || header.ScanType != WICJpegScanTypeInterleaved
            || header.TransferMatrix != WICJpegTransferMatrixBT601
        {
            return None;
        }
        let mut color_contexts = 0;
        frame.GetColorContexts(&mut [], &mut color_contexts).ok()?;
        let icc_present = color_contexts != 0;

        let transform = frame.cast::<IWICBitmapSourceTransform>().ok()?;
        let mut requested_edges = Vec::with_capacity(4);
        if let Some(target_edge) = target_edge {
            requested_edges.push(target_edge);
            // JPEG WIC exposes a small set of native downsample ratios. Try smaller
            // requests when the first one rounds up to the full source dimensions.
            if target_edge >= DISPLAY_EDGE {
                requested_edges.extend([2048, 1600, 1200]);
            }
        } else {
            requested_edges.push(source_width.max(source_height));
        }
        let mut selected = None;
        for requested_edge in requested_edges {
            let fit = |dim| {
                (u64::from(dim) * u64::from(requested_edge))
                    .div_ceil(source_edge)
                    .max(1) as u32
            };
            let (mut width, mut height) = (fit(source_width), fit(source_height));
            transform.GetClosestSize(&mut width, &mut height).ok()?;
            let valid = width > 0
                && height > 0
                && (target_edge.is_none()
                    || (width.max(height) <= MAX_PREVIEW_EDGE
                        && u64::from(width) * u64::from(height) * 4 <= source_pixels));
            if valid
                && selected.is_none_or(|(best_width, best_height)| {
                    u64::from(width) * u64::from(height)
                        > u64::from(best_width) * u64::from(best_height)
                })
            {
                selected = Some((width, height));
            }
        }
        let (width, height) = selected?;
        if target_edge.is_none() && (width != source_width || height != source_height) {
            return None;
        }
        if !transform
            .DoesSupportTransform(WICBitmapTransformRotate0)
            .ok()?
            .as_bool()
        {
            return None;
        }
        let mut format = GUID_WICPixelFormat24bppBGR;
        transform.GetClosestPixelFormat(&mut format).ok()?;
        let (channels, swap_rgb) = if format == GUID_WICPixelFormat24bppBGR {
            (3, true)
        } else if format == GUID_WICPixelFormat24bppRGB {
            (3, false)
        } else if format == GUID_WICPixelFormat32bppBGR || format == GUID_WICPixelFormat32bppBGRA {
            (4, true)
        } else if format == GUID_WICPixelFormat32bppRGBA {
            (4, false)
        } else {
            return None;
        };
        let stride = width.checked_mul(channels)?;
        let pixel_count = width.checked_mul(height)? as usize;
        let mut pixels = vec![0; pixel_count.checked_mul(4)?];
        transform
            .CopyPixels(
                ptr::null(),
                width,
                height,
                &format,
                WICBitmapTransformRotate0,
                stride,
                &mut pixels[..pixel_count * channels as usize],
            )
            .ok()?;

        // 从尾部原地扩展 BGR/RGB，避免再分配一份预览缓冲。
        for i in (0..pixel_count).rev() {
            let src = i * channels as usize;
            let (a, g, b) = (pixels[src], pixels[src + 1], pixels[src + 2]);
            let (r, b) = if swap_rgb { (b, a) } else { (a, b) };
            pixels[i * 4..i * 4 + 4].copy_from_slice(&[r, g, b, 255]);
        }
        (
            RgbaImage::from_raw(width, height, pixels)?,
            source_width,
            source_height,
            icc_present,
        )
    };
    let rgba = apply_exif_orientation(rgba.into(), orientation).into_rgba8();
    let (source_width, source_height) = if matches!(orientation, 5..=8) {
        (source_height, source_width)
    } else {
        (source_width, source_height)
    };

    Some(DecodedImage {
        rgba: Arc::new(rgba),
        meta: FileMeta {
            width: source_width,
            height: source_height,
            page_count: 1,
            color_mode: "RGB 颜色".into(),
            bit_depth: "8 位/通道".into(),
            channels: 3,
            icc_present,
            ..Default::default()
        },
        kind: FileKind::Raster,
        gif_frames: Vec::new(),
    })
}

#[cfg(test)]
mod shared_lock_tests {
    use super::*;

    #[test]
    fn cached_wic_decoder_does_not_block_external_overwrite() {
        let dir = std::env::temp_dir().join(format!(
            "kv_wic_shared_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("shared.png");
        image::RgbaImage::from_pixel(32, 24, image::Rgba([10, 20, 30, 255]))
            .save(&path)
            .unwrap();

        let factory = wic_factory().expect("wic factory");
        let dec1 = unsafe { open_wic_decoder_shared(&factory, &path) }.expect("first decoder");
        let _frame1 = unsafe { dec1.GetFrame(0) }.unwrap();

        let dec2 = unsafe { open_wic_decoder_shared(&factory, &path) }.expect("second decoder");

        for attempt in 0..20 {
            match image::RgbaImage::from_pixel(40, 30, image::Rgba([200, 10, 40, 255])).save(&path) {
                Ok(()) => break,
                Err(e) if attempt == 19 => panic!("external overwrite blocked after 20 tries: {e}"),
                Err(_) => std::thread::sleep(std::time::Duration::from_millis(10)),
            }
        }
        drop(_frame1);
        drop(dec1);
        drop(dec2);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
