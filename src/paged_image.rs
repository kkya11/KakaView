//! Pagefile-backed shared-memory pixel backing store with streaming fill.
//! Anonymous pagefile-backed pixel store with a single permanent mapping (no temp disk files, no view unmapping).

use std::os::windows::ffi::OsStrExt;
use std::path::Path;
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

use image::ImageReader;
use windows::Win32::Foundation::{CloseHandle, GENERIC_READ, HANDLE};
use windows::Win32::Graphics::Imaging::{
    CLSID_WICImagingFactory, GUID_WICPixelFormat32bppBGRA, GUID_WICPixelFormat32bppCMYK,
    GUID_WICPixelFormat32bppRGBA, IWICBitmapSource, IWICImagingFactory, WICBitmapDitherTypeNone,
    WICBitmapPaletteTypeCustom, WICDecodeMetadataCacheOnDemand, WICRect,
};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize,
};
use windows::Win32::System::Memory::{
    CreateFileMappingW, FILE_MAP_ALL_ACCESS, MapViewOfFile, PAGE_READWRITE, UnmapViewOfFile,
    MEMORY_MAPPED_VIEW_ADDRESS,
};
use windows::core::{Interface, PCWSTR};

const MAX_ALLOC_BYTES: usize = 2_000_000_000;
const WIC_STRIP_ROWS: u32 = 128;
const FALLBACK_BAND_ROWS: u32 = 128;

struct Inner {
    mapping: HANDLE,
    base: usize,
    width: u32,
    height: u32,
    decoded_rows: AtomicU64,
    cancelled: AtomicBool,
    failed: AtomicBool,
    error: Mutex<Option<String>>,
}

unsafe impl Send for Inner {}
unsafe impl Sync for Inner {}

impl Inner {
    fn set_error(&self, msg: String) {
        self.failed.store(true, Ordering::Release);
        if let Ok(mut slot) = self.error.lock() {
            *slot = Some(msg);
        }
    }

    fn write_band(&self, y0: u32, rows: u32, src: &[u8]) {
        if y0 >= self.height || rows == 0 || self.base == 0 {
            return;
        }
        let stride = self.width as usize * 4;
        let rows = rows.min(self.height - y0);
        let byte_offset = y0 as usize * stride;
        let total = rows as usize * stride;
        if total == 0 || src.len() < total {
            return;
        }
        unsafe {
            ptr::copy_nonoverlapping(src.as_ptr(), (self.base + byte_offset) as *mut u8, total);
        }
        self.decoded_rows.fetch_max(u64::from(y0) + u64::from(rows), Ordering::Release);
    }

    fn trim_working_set(&self) {}
}

impl Drop for Inner {
    fn drop(&mut self) {
        unsafe {
            if self.base != 0 {
                let _ = UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS {
                    Value: self.base as *mut _,
                });
            }
            let _ = CloseHandle(self.mapping);
        }
    }
}

pub struct PagedRgba {
    inner: Arc<Inner>,
    worker: Option<JoinHandle<()>>,
}

unsafe impl Send for PagedRgba {}
unsafe impl Sync for PagedRgba {}

impl PagedRgba {
    /// Allocates a width*height*4 pagefile-backed mapping. Rejects > 2_000_000_000 bytes.
    pub fn allocate(width: u32, height: u32) -> Result<Self, String> {
        if width == 0 || height == 0 {
            return Err("width and height must be non-zero".into());
        }
        let len_bytes = (width as usize)
            .checked_mul(height as usize)
            .and_then(|v| v.checked_mul(4))
            .ok_or_else(|| "pixel buffer size overflow".to_string())?;
        if len_bytes > MAX_ALLOC_BYTES {
            return Err(format!(
                "pixel buffer {len_bytes} bytes exceeds limit {MAX_ALLOC_BYTES}"
            ));
        }
        unsafe {
            let mapping = CreateFileMappingW(
                HANDLE::default(),
                None,
                PAGE_READWRITE,
                (len_bytes >> 32) as u32,
                (len_bytes & 0xffff_ffff) as u32,
                PCWSTR::null(),
            )
            .map_err(|e| format!("CreateFileMappingW pagefile failed: {e}"))?;
            let view = MapViewOfFile(mapping, FILE_MAP_ALL_ACCESS, 0, 0, len_bytes);
            if view.Value.is_null() {
                let err = format!("MapViewOfFile failed: {}", std::io::Error::last_os_error());
                let _ = CloseHandle(mapping);
                return Err(err);
            }
            let inner = Arc::new(Inner {
                mapping,
                base: view.Value as usize,
                width,
                height,
                decoded_rows: AtomicU64::new(0),
                cancelled: AtomicBool::new(false),
                failed: AtomicBool::new(false),
                error: Mutex::new(None),
            });
            Ok(Self { inner, worker: None })
        }
    }

    pub fn width(&self) -> u32 {
        self.inner.width
    }

    pub fn height(&self) -> u32 {
        self.inner.height
    }

    pub fn decoded_rows(&self) -> u64 {
        self.inner.decoded_rows.load(Ordering::Acquire)
    }

    pub fn write_band(&self, y0: u32, rows: u32, src: &[u8]) {
        self.inner.write_band(y0, rows, src);
    }

    pub fn is_complete(&self) -> bool {
        self.decoded_rows() >= self.inner.height as u64
    }

    /// Copies (w, h) RGBA pixels into `out` (row stride w*4). Returns false if out of image bounds,
    /// beyond decoded_rows, or if `out` is smaller than w*h*4. Copies row-by-row with memcpy.
    pub fn copy_region(&self, x: u32, y: u32, w: u32, h: u32, out: &mut [u8]) -> bool {
        if w == 0 || h == 0 || self.inner.base == 0 {
            return false;
        }
        if x as u64 + w as u64 > self.inner.width as u64 || y as u64 + h as u64 > self.inner.height as u64 {
            return false;
        }
        if y as u64 + h as u64 > self.decoded_rows() {
            return false;
        }
        let row_bytes = w as usize * 4;
        let Some(needed) = row_bytes.checked_mul(h as usize) else { return false };
        if out.len() < needed {
            return false;
        }
        let stride = self.inner.width as usize * 4;
        for r in 0..h as usize {
            let src_byte = (y as usize + r) * stride + x as usize * 4;
            unsafe {
                ptr::copy_nonoverlapping(
                    (self.inner.base + src_byte) as *const u8,
                    out.as_mut_ptr().add(r * row_bytes),
                    row_bytes,
                );
            }
        }
        true
    }

    pub fn is_cancelled(&self) -> bool {
        self.inner.cancelled.load(Ordering::Acquire)
    }

    pub fn mark_failed(&self, msg: String) {
        self.inner.set_error(msg);
    }

    /// 顺序填充像素映射（不自行创建工作线程，可由调用方指定的唯一后台线程调用）。
    /// 每写完一批行通过 `on_progress` 通知，读取方可通过 `copy_region` 立即读取已完成行。
    pub fn fill_into(
        &self,
        path: &Path,
        exif_orientation: u16,
        cancelled: &dyn Fn() -> bool,
        on_progress: &dyn Fn(),
    ) -> Result<(), String> {
        let res = fill_worker_inner_ex(
            &self.inner,
            path,
            exif_orientation,
            cancelled,
            on_progress,
        );
        if let Err(ref e) = res {
            if !cancelled() && !self.inner.cancelled.load(Ordering::Acquire) {
                self.inner.set_error(e.clone());
            }
        }
        res
    }

    pub fn trim_working_set(&self) {
        self.inner.trim_working_set();
    }

    pub fn trim_virtual_unlock(&self) {}

    /// Comparison helper: process-wide EmptyWorkingSet (also evicts UI/font caches).
    pub fn trim_process_working_set_all(&self) {}

    pub fn request_cancel(&self) {
        self.inner.cancelled.store(true, Ordering::Release);
    }

    pub fn cancel_and_join(&mut self) {
        self.inner.cancelled.store(true, Ordering::Release);
        if let Some(h) = self.worker.take() {
            let _ = h.join();
        }
    }

    pub fn is_failed(&self) -> bool {
        self.inner.failed.load(Ordering::Acquire)
    }

    pub fn error_message(&self) -> Option<String> {
        self.inner.error.lock().ok().and_then(|g| g.clone())
    }

    /// Starts background fill. Non-interlaced PNG uses WIC 512-row strips straight into the mapping;
    /// interlaced PNG, WebP and EXIF-oriented images use the image crate fallback.
    pub fn start_fill_from_file(
        &mut self,
        path: &Path,
        exif_orientation: u16,
        on_progress: impl Fn() + Send + 'static,
    ) {
        self.cancel_and_join();
        self.inner.cancelled.store(false, Ordering::Release);
        self.inner.failed.store(false, Ordering::Release);
        self.inner.decoded_rows.store(0, Ordering::Release);
        if let Ok(mut slot) = self.inner.error.lock() {
            *slot = None;
        }

        let inner = Arc::clone(&self.inner);
        let path = path.to_path_buf();
        self.worker = Some(thread::spawn(move || {
            if inner.cancelled.load(Ordering::Acquire) {
                return;
            }
            if let Err(e) = fill_worker(&inner, &path, exif_orientation, &on_progress) {
                if !inner.cancelled.load(Ordering::Acquire) {
                    inner.set_error(e);
                }
            }
        }));
    }
}

impl Drop for PagedRgba {
    fn drop(&mut self) {
        self.cancel_and_join();
    }
}

fn png_is_interlaced(path: &Path) -> bool {
    use std::io::Read;
    let mut buf = [0u8; 33];
    match std::fs::File::open(path).and_then(|mut f| f.read_exact(&mut buf).map(|_| ())) {
        Ok(()) => {
            &buf[0..8] == b"\x89PNG\r\n\x1a\n" && buf[25] == b'I' && buf[26] == b'H' && buf[28] != 0
        }
        Err(_) => false,
    }
}

fn fill_worker(
    inner: &Arc<Inner>,
    path: &Path,
    exif_orientation: u16,
    on_progress: &dyn Fn(),
) -> Result<(), String> {
    fill_worker_inner(inner, path, exif_orientation, on_progress)
}

fn fill_worker_inner(
    inner: &Arc<Inner>,
    path: &Path,
    exif_orientation: u16,
    on_progress: &dyn Fn(),
) -> Result<(), String> {
    let cancelled = || inner.cancelled.load(Ordering::Acquire);
    fill_worker_inner_ex(inner, path, exif_orientation, &cancelled, on_progress)
}

fn fill_worker_inner_ex(
    inner: &Arc<Inner>,
    path: &Path,
    exif_orientation: u16,
    cancelled: &dyn Fn() -> bool,
    on_progress: &dyn Fn(),
) -> Result<(), String> {
    let is_cancelled = || cancelled() || inner.cancelled.load(Ordering::Acquire);
    let ext = path
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();

    if exif_orientation == 1 || exif_orientation == 0 {
        if ext == "png" && !png_is_interlaced(path) {
            if crate::png_stream::supports_streaming(path) {
                let inner_cb = Arc::clone(inner);
                let res = crate::png_stream::stream_png_bands(
                    path,
                    move |y0, data| {
                        if is_cancelled() {
                            return false;
                        }
                        let rows = (data.len() / (inner_cb.width as usize * 4).max(1)) as u32;
                        inner_cb.write_band(y0, rows, data);
                        on_progress();
                        true
                    },
                    &is_cancelled,
                );
                if res.is_ok() {
                    return Ok(());
                }
                if is_cancelled() {
                    return Ok(());
                }
            }
            if let Err(_wic_err) = fill_png_wic(inner, path, on_progress) {
                if is_cancelled() {
                    return Ok(());
                }
                return fill_image_crate(inner, path, exif_orientation, on_progress);
            }
            return Ok(());
        }
        if ext == "jpg" || ext == "jpeg" || ext == "tif" || ext == "tiff" || ext == "bmp" {
            match fill_wic_bands(inner, path, on_progress) {
                Ok(()) => return Ok(()),
                Err(_) => {
                    if is_cancelled() {
                        return Ok(());
                    }
                }
            }
        }
    }

    fill_image_crate(inner, path, exif_orientation, on_progress)
}

fn fill_wic_bands(
    inner: &Arc<Inner>,
    path: &Path,
    on_progress: &dyn Fn(),
) -> Result<(), String> {
    let _com = ComGuard::init();
    unsafe {
        let factory: IWICImagingFactory =
            CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)
                .map_err(|e| format!("WIC CoCreateInstance failed: {e}"))?;
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
        let decoder = factory
            .CreateDecoderFromFilename(
                PCWSTR(wide.as_ptr()),
                None,
                GENERIC_READ,
                WICDecodeMetadataCacheOnDemand,
            )
            .map_err(|e| format!("WIC CreateDecoderFromFilename failed: {e}"))?;
        let frame = decoder
            .GetFrame(0)
            .map_err(|e| format!("WIC GetFrame failed: {e}"))?;
        let (mut w, mut h) = (0u32, 0u32);
        frame.GetSize(&mut w, &mut h).map_err(|e| format!("WIC GetSize failed: {e}"))?;
        if w != inner.width || h != inner.height {
            return Err("WIC size mismatch".into());
        }
        let pf = frame.GetPixelFormat().unwrap_or_default();
        let cmyk = pf == GUID_WICPixelFormat32bppCMYK || pf == windows::Win32::Graphics::Imaging::GUID_WICPixelFormat64bppCMYK;
        let conv = factory
            .CreateFormatConverter()
            .map_err(|e| format!("WIC converter failed: {e}"))?;
        let src: IWICBitmapSource = frame.cast().map_err(|e| format!("{e}"))?;
        conv.Initialize(
            &src,
            if cmyk {
                &GUID_WICPixelFormat32bppBGRA
            } else {
                &GUID_WICPixelFormat32bppRGBA
            },
            WICBitmapDitherTypeNone,
            None,
            0.0,
            WICBitmapPaletteTypeCustom,
        )
        .map_err(|e| format!("WIC converter Initialize failed: {e}"))?;
        let stride = w as usize * 4;
        let mut y = 0u32;
        while y < h {
            if inner.cancelled.load(Ordering::Acquire) {
                return Ok(());
            }
            let rows = WIC_STRIP_ROWS.min(h - y);
            let len = rows as usize * stride;
            let mut buf = vec![0u8; len];
            conv.CopyPixels(
                &WICRect { X: 0, Y: y as i32, Width: w as i32, Height: rows as i32 },
                stride as u32,
                &mut buf,
            )
            .map_err(|e| format!("WIC CopyPixels failed: {e}"))?;
            if cmyk {
                for px in buf.chunks_exact_mut(4) {
                    px.swap(0, 2);
                }
            }
            inner.write_band(y, rows, &buf);
            on_progress();
            y += rows;
        }
        Ok(())
    }
}

struct ComGuard {
    uninit: bool,
}

impl ComGuard {
    fn init() -> Self {
        unsafe {
            let hr = CoInitializeEx(None, COINIT_MULTITHREADED);
            // S_OK (0) or S_FALSE (1) increment the apartment reference count.
            ComGuard { uninit: hr.0 == 0 || hr.0 == 1 }
        }
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.uninit {
            unsafe { CoUninitialize() };
        }
    }
}

fn fill_png_wic(
    inner: &Arc<Inner>,
    path: &Path,
    on_progress: &dyn Fn(),
) -> Result<(), String> {
    let _com = ComGuard::init();
    unsafe {
        let factory: IWICImagingFactory =
            CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)
                .map_err(|e| format!("WIC CoCreateInstance failed: {e}"))?;
        let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
        wide.push(0);
        let decoder = factory
            .CreateDecoderFromFilename(
                PCWSTR(wide.as_ptr()),
                None,
                GENERIC_READ,
                WICDecodeMetadataCacheOnDemand,
            )
            .map_err(|e| format!("WIC CreateDecoderFromFilename failed: {e}"))?;
        let frame = decoder
            .GetFrame(0)
            .map_err(|e| format!("WIC GetFrame failed: {e}"))?;
        let (mut w, mut h) = (0u32, 0u32);
        frame
            .GetSize(&mut w, &mut h)
            .map_err(|e| format!("WIC GetSize failed: {e}"))?;
        if w != inner.width || h != inner.height {
            return Err(format!(
                "WIC size mismatch: file {w}x{h}, mapping {}x{}",
                inner.width, inner.height
            ));
        }

        let converter = factory
            .CreateFormatConverter()
            .map_err(|e| format!("WIC CreateFormatConverter failed: {e}"))?;
        let src: IWICBitmapSource = frame
            .cast()
            .map_err(|e| format!("WIC frame cast failed: {e}"))?;
        converter
            .Initialize(
                &src,
                &GUID_WICPixelFormat32bppRGBA,
                WICBitmapDitherTypeNone,
                None,
                0.0,
                WICBitmapPaletteTypeCustom,
            )
            .map_err(|e| format!("WIC converter Initialize failed: {e}"))?;

        let out_fmt = converter
            .GetPixelFormat()
            .map_err(|e| format!("WIC GetPixelFormat failed: {e}"))?;
        if out_fmt != GUID_WICPixelFormat32bppRGBA {
            return Err("WIC converter pixel format is not 32bppRGBA".into());
        }

        let stride_u32 = w.checked_mul(4).ok_or_else(|| "row stride overflow".to_string())?;
        let stride = stride_u32 as usize;
        let mut tmp = vec![0u8; stride * WIC_STRIP_ROWS as usize];
        let mut y = 0u32;
        while y < h {
            if inner.cancelled.load(Ordering::Acquire) {
                return Ok(());
            }
            let rows = WIC_STRIP_ROWS.min(h - y);
            let byte_len = rows as usize * stride;
            let rect = WICRect {
                X: 0,
                Y: y as i32,
                Width: w as i32,
                Height: rows as i32,
            };
            converter
                .CopyPixels(&rect, stride_u32, &mut tmp[..byte_len])
                .map_err(|e| format!("WIC CopyPixels at y={y} failed: {e}"))?;
            inner.write_band(y, rows, &tmp[..byte_len]);
            on_progress();
            y += rows;
        }
        Ok(())
    }
}

fn fill_image_crate(
    inner: &Arc<Inner>,
    path: &Path,
    exif_orientation: u16,
    on_progress: &dyn Fn(),
) -> Result<(), String> {
    let orientation = if exif_orientation == 0 {
        1
    } else {
        exif_orientation
    };
    let expected_bytes = u64::from(inner.width) * u64::from(inner.height) * 4;
    if expected_bytes > MAX_ALLOC_BYTES as u64 {
        return Err(format!(
            "expected pixel bytes {expected_bytes} exceed store limit {MAX_ALLOC_BYTES}"
        ));
    }

    let mut reader = ImageReader::open(path)
        .map_err(|e| format!("open {} failed: {e}", path.display()))?
        .with_guessed_format()
        .map_err(|e| format!("guess format failed: {e}"))?;
    let mut limits = image::Limits::default();
    limits.max_alloc = Some(MAX_ALLOC_BYTES as u64 + 512 * 1024 * 1024);
    reader.limits(limits);

    let decoder = reader
        .into_decoder()
        .map_err(|e| format!("decoder init failed: {e}"))?;
    let (raw_w, raw_h) = image::ImageDecoder::dimensions(&decoder);
    let raw_bytes = u64::from(raw_w) * u64::from(raw_h) * 4;
    if raw_bytes > MAX_ALLOC_BYTES as u64 + 512 * 1024 * 1024 {
        return Err(format!(
            "source pixel bytes {raw_bytes} exceed decode limit before allocation"
        ));
    }
    let decoded = image::DynamicImage::from_decoder(decoder)
        .map_err(|e| format!("decode failed: {e}"))?;
    if inner.cancelled.load(Ordering::Acquire) {
        return Ok(());
    }

    let mut rgba = decoded.into_rgba8();
    if orientation != 1 {
        if let Some(o) = image::metadata::Orientation::from_exif(orientation as u8) {
            if o != image::metadata::Orientation::NoTransforms {
                let mut dynimg = image::DynamicImage::ImageRgba8(rgba);
                dynimg.apply_orientation(o);
                rgba = dynimg.into_rgba8();
            }
        }
    }
    if rgba.width() != inner.width || rgba.height() != inner.height {
        return Err(format!(
            "decoded size mismatch after orientation: got {}x{}, expected {}x{}",
            rgba.width(),
            rgba.height(),
            inner.width,
            inner.height
        ));
    }

    let raw: &[u8] = rgba.as_raw();
    let stride = inner.width as usize * 4;
    let mut y = 0u32;
    while y < inner.height {
        if inner.cancelled.load(Ordering::Acquire) {
            return Ok(());
        }
        let rows = FALLBACK_BAND_ROWS.min(inner.height - y);
        let start = y as usize * stride;
        let end = start + rows as usize * stride;
        inner.write_band(y, rows, &raw[start..end]);
        on_progress();
        y += rows;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use std::time::{Duration, Instant};

    fn make_card_file(ext: &str) -> std::path::PathBuf {
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("paged_card_{}_{seq}.{}", std::process::id(), ext));
        let mut img = image::RgbaImage::from_pixel(1024, 768, image::Rgba([20, 50, 230, 255]));
        for y in 0..768 {
            for x in 0..512 {
                img.put_pixel(x, y, image::Rgba([230, 40, 30, 255]));
            }
        }
        for y in 0..768 {
            for x in 510..514 {
                img.put_pixel(x, y, image::Rgba([255, 255, 255, 255]));
            }
        }
        img.save(&path).unwrap();
        path
    }

    fn fill_sync(p: &mut PagedRgba, path: &Path, exif: u16) {
        let count = Arc::new(AtomicUsize::new(0));
        let c2 = Arc::clone(&count);
        p.start_fill_from_file(path, exif, move || {
            c2.fetch_add(1, Ordering::Relaxed);
        });
        let deadline = Instant::now() + Duration::from_secs(60);
        while !p.is_complete() {
            assert!(!p.is_failed(), "fill failed: {:?}", p.error_message());
            assert!(Instant::now() < deadline, "fill timed out");
            thread::sleep(Duration::from_millis(2));
        }
        p.cancel_and_join();
        assert!(!p.is_failed(), "fill failed: {:?}", p.error_message());
    }

    #[test]
    fn allocate_limits_and_empty_reads() {
        assert!(PagedRgba::allocate(0, 10).is_err());
        assert!(PagedRgba::allocate(10, 0).is_err());
        assert!(PagedRgba::allocate(1_000_000, 1_000_000).is_err()); // 4e12 bytes > 2e9
        assert!(PagedRgba::allocate(50_000, 10_001).is_err()); // 2_000_020_000 bytes > 2e9

        let p = PagedRgba::allocate(100, 200).unwrap();
        assert_eq!(p.width(), 100);
        assert_eq!(p.height(), 200);
        assert_eq!(p.decoded_rows(), 0);
        assert!(!p.is_complete());
        let mut out = vec![0u8; 10 * 10 * 4];
        assert!(!p.copy_region(0, 0, 10, 10, &mut out)); // not decoded yet
        assert!(!p.copy_region(95, 0, 10, 1, &mut out)); // x out of bounds
        assert!(!p.copy_region(0, 195, 10, 10, &mut out)); // y out of bounds
        assert!(!p.copy_region(0, 0, 10, 10, &mut out[..10])); // small buffer
    }

    #[test]
    fn card_png_colors_and_regions() {
        let mut p = PagedRgba::allocate(1024, 768).unwrap();
        let cf = make_card_file("png"); fill_sync(&mut p, &cf, 1); let _ = std::fs::remove_file(&cf);
        assert_eq!(p.decoded_rows(), 768);

        let mut out = vec![0u8; 64 * 64 * 4];
        assert!(p.copy_region(10, 10, 64, 64, &mut out));
        assert_eq!(&out[0..4], &[230, 40, 30, 255]);
        assert!(p.copy_region(900, 10, 64, 64, &mut out));
        assert_eq!(&out[0..4], &[20, 50, 230, 255]);
        assert!(p.copy_region(510, 100, 4, 4, &mut out));
        assert_eq!(&out[0..4], &[255, 255, 255, 255]);

        // Last pixel and cross-row stride verification.
        let mut last = vec![0u8; 4];
        assert!(p.copy_region(1023, 767, 1, 1, &mut last));
        assert_eq!(last, [20, 50, 230, 255]);
        assert!(!p.copy_region(1023, 767, 2, 1, &mut last));
    }

    #[test]
    fn exif_rotations_apply_to_final_coordinates() {
        let mut src = image::RgbaImage::new(3, 2);
        for y in 0..2 {
            for x in 0..3 {
                let v = (y * 3 + x) as u8 + 10;
                src.put_pixel(x, y, image::Rgba([v, 255 - v, x as u8, 255]));
            }
        }
        let p_path = make_card_file("exif.png").with_extension("png");
        src.save(&p_path).unwrap();
        // EXIF 6: rotate 90 CW -> width 2, height 3.
        // Expected top row is source (0,1), source (0,0).
        let mut p = PagedRgba::allocate(2, 3).unwrap();
        fill_sync(&mut p, &p_path, 6);
        let mut out = vec![0u8; 2 * 3 * 4];
        assert!(p.copy_region(0, 0, 2, 3, &mut out));
        assert_eq!(&out[0..4], &[13, 242, 0, 255]);
        assert_eq!(&out[4..8], &[10, 245, 0, 255]);
        let _ = std::fs::remove_file(&p_path);
    }

    #[test]
    fn exif_flip_and_270_on_card() {
        // EXIF 2 = horizontal flip: left becomes blue.
        let mut p = PagedRgba::allocate(1024, 768).unwrap();
        let cf = make_card_file("png"); fill_sync(&mut p, &cf, 2); let _ = std::fs::remove_file(&cf);
        let mut px = [0u8; 4];
        assert!(p.copy_region(10, 10, 1, 1, &mut px));
        assert_eq!(px, [20, 50, 230, 255]);
        assert!(p.copy_region(1010, 10, 1, 1, &mut px));
        assert_eq!(px, [230, 40, 30, 255]);

        // EXIF 6 = rotate 90 CW: 1024x768 -> 768x1024, red stays on top half.
        let mut p2 = PagedRgba::allocate(768, 1024).unwrap();
        let cf2 = make_card_file("png"); fill_sync(&mut p2, &cf2, 6); let _ = std::fs::remove_file(&cf2);
        assert!(p2.copy_region(10, 10, 1, 1, &mut px));
        assert_eq!(px, [230, 40, 30, 255]);
        assert!(p2.copy_region(10, 1010, 1, 1, &mut px));
        assert_eq!(px, [20, 50, 230, 255]);
    }

    #[test]
    fn webp_fallback_and_cancel_drop_safety() {
        let mut p = PagedRgba::allocate(1024, 768).unwrap();
        let cw = make_card_file("webp"); fill_sync(&mut p, &cw, 1); let _ = std::fs::remove_file(&cw);
        let mut px = [0u8; 4];
        assert!(p.copy_region(10, 10, 1, 1, &mut px));
        assert_eq!(px, [230, 40, 30, 255]);
        assert!(p.copy_region(900, 10, 1, 1, &mut px));
        assert_eq!(px, [20, 50, 230, 255]);

        // Start a fill and immediately drop: Drop must cancel+join before unmapping.
        let cw = make_card_file("png");
        let mut mid = PagedRgba::allocate(1024, 768).unwrap();
        mid.start_fill_from_file(&cw, 1, || {});
        drop(mid);
        let _ = std::fs::remove_file(&cw);
    }

    #[test]
    fn trim_preserves_bytes_and_rows() {
        let mut p = PagedRgba::allocate(1024, 768).unwrap();
        let cf = make_card_file("png"); fill_sync(&mut p, &cf, 1); let _ = std::fs::remove_file(&cf);
        let mut before = vec![0u8; 1024 * 768 * 4];
        assert!(p.copy_region(0, 0, 1024, 768, &mut before));
        p.trim_working_set();
        p.trim_working_set(); // idempotent
        assert_eq!(p.decoded_rows(), 768);
        let mut after = vec![0u8; 1024 * 768 * 4];
        assert!(p.copy_region(0, 0, 1024, 768, &mut after));
        assert!(before == after);
    }
}

#[cfg(test)]
mod mem_reset_probe {
    use windows::Win32::System::Memory::{VirtualAlloc, MEM_RESET, PAGE_READWRITE};

    fn working_set_bytes() -> usize {
        unsafe {
            let mut pmc = windows::Win32::System::ProcessStatus::PROCESS_MEMORY_COUNTERS {
                cb: std::mem::size_of::<windows::Win32::System::ProcessStatus::PROCESS_MEMORY_COUNTERS>() as u32,
                ..Default::default()
            };
            windows::Win32::System::ProcessStatus::GetProcessMemoryInfo(
                windows::Win32::System::Threading::GetCurrentProcess(),
                &mut pmc,
                pmc.cb,
            )
            .unwrap();
            pmc.WorkingSetSize
        }
    }

    #[test]
    fn virtual_alloc_mem_reset_behavior_on_pagefile_mapping() {
        let p = super::PagedRgba::allocate(128, 128).unwrap(); // 64 KiB
        // Write non-zero pattern directly through copy_region source after a synthetic band write.
        p.inner.write_band(0, 128, &vec![0xAB; 128 * 128 * 4]);
        let base = p.inner.base;
        unsafe {
            let ws_before = working_set_bytes();
            let r = VirtualAlloc(
                Some(base as *const _),
                64 * 1024,
                MEM_RESET,
                PAGE_READWRITE,
            );
            let ws_after = working_set_bytes();
            println!("MEM_RESET working set before={ws_before} after={ws_after}");
            let err = std::io::Error::last_os_error();
            let after = std::slice::from_raw_parts(base as *const u8, 64 * 1024);
            let non_ab = after.iter().filter(|&&b| b != 0xAB).count();
            println!(
                "MEM_RESET probe on pagefile-backed mapping: returned_ptr={:?}, os_error={:?}, changed_bytes={non_ab}/65536",
                r, err
            );
            // Restore contents in case MEM_RESET touched them.
            p.inner.write_band(0, 128, &vec![0xAB; 128 * 128 * 4]);
        }
    }
}

#[cfg(test)]
mod concurrency_trim_tests {
    use super::*;

    #[test]
    fn concurrent_copy_and_trim_never_read_stale_pointers() {
        let p = PagedRgba::allocate(2048, 2048).unwrap(); // 16 MiB, spans multiple pages
        let band: Vec<u8> = (0..(2048 * 128 * 4)).map(|i| (i % 251) as u8).collect();
        for y0 in (0..2048).step_by(128) {
            p.inner.write_band(y0, 128, &band);
        }
        let arc = Arc::new(p);
        let stop = Arc::new(AtomicBool::new(false));
        let mut handles = Vec::new();
        for _ in 0..4 {
            let a = Arc::clone(&arc);
            let s = Arc::clone(&stop);
            handles.push(thread::spawn(move || {
                let mut out = vec![0u8; 512 * 512 * 4];
                while !s.load(Ordering::Relaxed) {
                    assert!(a.copy_region(100, 300, 512, 512, &mut out));
                    
                }
            }));
        }
        // Verify expected byte value at (100,300): index = 100*4 + (300%128)*2048*4
        let expected0 = band[100 * 4 + (300 % 128) * 2048 * 4];
        for _ in 0..40 {
            arc.trim_working_set();
            arc.trim_virtual_unlock();
        }
        stop.store(true, Ordering::Relaxed);
        for h in handles {
            h.join().unwrap();
        }
        let mut out = vec![0u8; 4];
        assert!(arc.copy_region(100, 300, 1, 1, &mut out));
        assert_eq!(out[0], expected0);
        assert_eq!(arc.decoded_rows(), 2048);
    }
}
