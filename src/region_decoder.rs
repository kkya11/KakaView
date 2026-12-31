//! 统一的原分辨率局部/视口解码器 + fit 底图快速解码。
//!
//! 句柄可跨线程转移；PDFium 非线程安全构建的所有 FPDF_* / FPDFBitmap_* 调用均受
//! `crate::decode::lock_pdfium()` 全局可重入锁串行保护。

use std::io::{Read, Seek, SeekFrom};
use std::marker::PhantomData;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use image::{DynamicImage, RgbaImage, imageops};
use pdfium_render::prelude::{FPDF_BITMAP, FPDF_DOCUMENT, FPDF_FILEACCESS, FPDF_PAGE, Pdfium};
use windows::Win32::Foundation::{GENERIC_READ, RPC_E_CHANGED_MODE};
use windows::Win32::Graphics::Imaging::{
    CLSID_WICImagingFactory, GUID_WICPixelFormat32bppBGRA, GUID_WICPixelFormat32bppCMYK,
    GUID_WICPixelFormat32bppRGBA, GUID_WICPixelFormat64bppCMYK, IWICBitmapDecoder,
    IWICBitmapFrameDecode, IWICFormatConverter, IWICImagingFactory, WICBitmapDitherTypeNone,
    WICBitmapInterpolationModeFant, WICBitmapPaletteTypeCustom, WICColorContextProfile,
    WICDecodeMetadataCacheOnDemand, WICRect,
};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
};
use windows::core::PCWSTR;

const FPDF_ERR_PASSWORD: u32 = 4;

const FALLBACK_GLOBAL_BUDGET_BYTES: usize = 384 * 1024 * 1024;
const FALLBACK_LOCAL_MAX_BYTES: usize = 48 * 1024 * 1024;
const FALLBACK_SINGLE_MAX_BYTES: usize = 256 * 1024 * 1024;
const FALLBACK_MAX_PIXELS: u64 = 64_000_000;

static FALLBACK_TOTAL_BYTES: AtomicUsize = AtomicUsize::new(0);

type LargeFallbackSlot = Option<(PathBuf, usize, std::sync::Arc<RgbaImage>)>;

fn large_fallback_slot() -> &'static Mutex<LargeFallbackSlot> {
    static SLOT: OnceLock<Mutex<LargeFallbackSlot>> = OnceLock::new();
    SLOT.get_or_init(|| Mutex::new(None))
}

enum Session {
    Raster(RasterSession),
    Pdf(PdfSession),
    Psd { path: PathBuf, pages: usize },
}

struct RasterSession {
    factory: IWICImagingFactory,
    decoder: IWICBitmapDecoder,
    frame: IWICBitmapFrameDecode,
    converter: IWICFormatConverter,
    path: PathBuf,
    page: usize,
    raw_width: u32,
    raw_height: u32,
    orientation: u16,
    cmyk_bgra: bool,
    use_fallback: bool,
    fallback_full: Option<RgbaImage>,
    fallback_cached_bytes: usize,
}

impl Drop for RasterSession {
    fn drop(&mut self) {
        self.clear_local_fallback();
    }
}

impl RasterSession {
    fn clear_local_fallback(&mut self) {
        self.fallback_full = None;
        if self.fallback_cached_bytes > 0 {
            let bytes = self.fallback_cached_bytes;
            let _ =
                FALLBACK_TOTAL_BYTES.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |cur| {
                    Some(cur.saturating_sub(bytes))
                });
            self.fallback_cached_bytes = 0;
        }
    }

    fn with_fallback<T>(
        &mut self,
        f: impl FnOnce(&RgbaImage) -> Result<T, String>,
    ) -> Result<T, String> {
        if let Some(cached) = self.fallback_full.as_ref() {
            return f(cached);
        }
        {
            let guard = large_fallback_slot()
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some((p, pg, img)) = guard.as_ref()
                && p == &self.path
                && *pg == self.page
            {
                let shared = std::sync::Arc::clone(img);
                drop(guard);
                return f(&shared);
            }
        }

        let decoded = decode_fallback_image(&self.path, self.orientation)?;
        let bytes = decoded.as_raw().len();
        if bytes > FALLBACK_SINGLE_MAX_BYTES {
            return f(&decoded);
        }
        if bytes <= FALLBACK_LOCAL_MAX_BYTES {
            let prev = FALLBACK_TOTAL_BYTES.fetch_add(bytes, Ordering::Relaxed);
            if prev.saturating_add(bytes) <= FALLBACK_GLOBAL_BUDGET_BYTES {
                self.clear_local_fallback();
                self.fallback_cached_bytes = bytes;
                self.fallback_full = Some(decoded);
                return f(self.fallback_full.as_ref().unwrap());
            }
            FALLBACK_TOTAL_BYTES.fetch_sub(bytes, Ordering::Relaxed);
        }
        let shared = std::sync::Arc::new(decoded);
        if bytes <= FALLBACK_GLOBAL_BUDGET_BYTES {
            let mut guard = large_fallback_slot()
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            *guard = None;
            *guard = Some((self.path.clone(), self.page, Arc::clone(&shared)));
        }
        f(&shared)
    }
}

pub fn clear_fallback_cache() {
    let mut guard = large_fallback_slot()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    *guard = None;
}

fn decode_fallback_image(path: &Path, orientation: u16) -> Result<RgbaImage, String> {
    let file = std::fs::File::open(path).map_err(|e| format!("无法打开图片回退解码: {e}"))?;
    let mut limits = image::Limits::default();
    limits.max_alloc = Some(FALLBACK_SINGLE_MAX_BYTES as u64);
    let mut reader = image::ImageReader::new(std::io::BufReader::new(file))
        .with_guessed_format()
        .map_err(|e| format!("识别回退格式失败: {e}"))?;
    reader.limits(limits);
    let decoder = reader
        .into_decoder()
        .map_err(|e| format!("创建回退解码器失败: {e}"))?;
    let (w, h) = image::ImageDecoder::dimensions(&decoder);
    if u64::from(w) * u64::from(h) > FALLBACK_MAX_PIXELS
        || image::ImageDecoder::total_bytes(&decoder) > FALLBACK_SINGLE_MAX_BYTES as u64
    {
        return Err(format!("图片尺寸过大，跳过回退整图解码: {w}x{h}"));
    }
    let mut img = DynamicImage::from_decoder(decoder)
        .map_err(|e| format!("image 回退解码失败: {e}"))?
        .into_rgba8();
    if img.as_raw().len() > FALLBACK_SINGLE_MAX_BYTES {
        return Err("回退解码结果超过单图内存上限".into());
    }
    let oriented = apply_exif_orientation(DynamicImage::ImageRgba8(img), orientation);
    img = oriented.into_rgba8();
    Ok(img)
}

struct PdfFileAccess {
    file: std::fs::File,
    len: u64,
}

impl PdfFileAccess {
    fn read_block(&mut self, position: u64, buf: &mut [u8]) -> bool {
        if position
            .checked_add(buf.len() as u64)
            .is_none_or(|end| end > self.len)
        {
            return false;
        }
        if self.file.seek(SeekFrom::Start(position)).is_err() {
            return false;
        }
        self.file.read_exact(buf).is_ok()
    }
}

unsafe extern "C" fn pdf_file_get_block(
    param: *mut std::ffi::c_void,
    position: std::os::raw::c_ulong,
    p_buf: *mut u8,
    size: std::os::raw::c_ulong,
) -> std::os::raw::c_int {
    if param.is_null() || p_buf.is_null() || size == 0 {
        return 0;
    }
    let access = unsafe { &mut *(param as *mut PdfFileAccess) };
    let buf = unsafe { std::slice::from_raw_parts_mut(p_buf, size as usize) };
    if access.read_block(u64::from(position), buf) {
        1
    } else {
        0
    }
}

struct PdfSession {
    doc_handle: FPDF_DOCUMENT,
    page_handle: FPDF_PAGE,
    _file_access: Box<FPDF_FILEACCESS>,
    _file_state: Box<PdfFileAccess>,
    pdfium: &'static Pdfium,
    page_count: usize,
    page_width_pt: f32,
    page_height_pt: f32,
    base_scale: f32,
    scratch: Vec<u8>,
}

impl Drop for PdfSession {
    fn drop(&mut self) {
        let _pdfium_guard = crate::decode::lock_pdfium();
        let b = self.pdfium.bindings();
        b.FPDF_ClosePage(self.page_handle);
        b.FPDF_CloseDocument(self.doc_handle);
    }
}

// SAFETY: 句柄可跨线程转移；PdfSession 的所有 pdfium 调用（含 Drop）均在全局可重入锁内执行。
unsafe impl Send for PdfSession {}

/// ```compile_fail
/// fn require_send<T: Send>() {}
/// require_send::<region_decoder::RegionDecoder>();
/// ```
pub struct RegionDecoder {
    not_send: PhantomData<Rc<()>>,
    session: Session,
    logical_width: u32,
    logical_height: u32,
    pub icc_profile: Option<Vec<u8>>,
    pub cmyk_handled_by_wic: bool,
}

unsafe impl Send for RegionDecoder {}

pub fn frame_icc_bytes(frame: &IWICBitmapFrameDecode) -> Option<Vec<u8>> {
    unsafe {
        let mut count: u32 = 0;
        frame.GetColorContexts(&mut [], &mut count).ok()?;
        if count == 0 || count > 64 {
            return None;
        }
        let mut contexts: Vec<Option<windows::Win32::Graphics::Imaging::IWICColorContext>> =
            vec![None; count as usize];
        frame.GetColorContexts(&mut contexts, &mut count).ok()?;
        for ctx in contexts.into_iter().take(count as usize).flatten() {
            if ctx.GetType().ok()? != WICColorContextProfile {
                continue;
            }
            let mut size: u32 = 0;
            if ctx.GetProfileBytes(&mut [], &mut size).is_err()
                || size == 0
                || size > 16 * 1024 * 1024
            {
                continue;
            }
            let mut buf = vec![0u8; size as usize];
            if ctx.GetProfileBytes(&mut buf, &mut size).is_err() {
                continue;
            }
            buf.truncate(size as usize);
            if !buf.is_empty() {
                return Some(buf);
            }
        }
    }
    None
}

fn wic_factory() -> Result<IWICImagingFactory, String> {
    unsafe {
        let hr = CoInitializeEx(None, COINIT_MULTITHREADED);
        if !(hr.is_ok() || hr == RPC_E_CHANGED_MODE) {
            return Err(format!("COM 初始化失败: {hr:?}"));
        }
        CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)
            .map_err(|e| format!("WIC ImagingFactory 创建失败: {e}"))
    }
}

fn pdfium_instance() -> Result<&'static Pdfium, String> {
    crate::decode::pdfium_instance()
}

fn is_psd_path(path: &Path) -> bool {
    path.extension()
        .and_then(|s| s.to_str())
        .is_some_and(|s| s.eq_ignore_ascii_case("psd") || s.eq_ignore_ascii_case("psb"))
}

fn is_pdf_like(path: &Path) -> Result<bool, String> {
    let ext_pdf = path
        .extension()
        .and_then(|s| s.to_str())
        .is_some_and(|s| s.eq_ignore_ascii_case("pdf"));
    if ext_pdf {
        return Ok(true);
    }
    let mut head = [0u8; 5];
    let n = std::fs::File::open(path)
        .map_err(|e| format!("无法读取文件头: {e}"))?
        .read(&mut head)
        .map_err(|e| format!("无法读取文件头: {e}"))?;
    if n >= 4 && &head[..4] == b"%PDF" {
        return Ok(true);
    }
    if path
        .extension()
        .and_then(|s| s.to_str())
        .is_some_and(|s| s.eq_ignore_ascii_case("ai"))
    {
        return Err("非 PDF 内核的 AI 文件请走外层 GS 解码路径".into());
    }
    Ok(false)
}

impl RegionDecoder {
    pub fn open(
        path: &Path,
        page: usize,
        base_scale: f32,
        pdf_password: Option<&str>,
    ) -> Result<Self, String> {
        if is_psd_path(path) {
            let (w, h) = psd_canvas_size(path).unwrap_or((1, 1));
            let psd_icc = crate::psd_rows::PsdRowReader::open(path)
                .ok()
                .and_then(|r| {
                    if r.color_mode == 3 {
                        r.icc_profile
                    } else {
                        None
                    }
                });
            return Ok(Self {
                not_send: PhantomData,
                session: Session::Psd {
                    path: path.to_path_buf(),
                    pages: 1,
                },
                logical_width: w,
                logical_height: h,
                icc_profile: psd_icc,
                cmyk_handled_by_wic: false,
            });
        }

        if is_pdf_like(path)? {
            let _pdfium_guard = crate::decode::lock_pdfium();
            let pdfium = pdfium_instance()?;
            let file = std::fs::File::open(path).map_err(|e| format!("无法打开 PDF 文件: {e}"))?;
            let len = file
                .metadata()
                .map_err(|e| format!("无法读取 PDF 文件大小: {e}"))?
                .len();
            let mut file_state = Box::new(PdfFileAccess { file, len });
            let mut file_access = Box::new(FPDF_FILEACCESS {
                m_FileLen: len.min(u64::from(std::os::raw::c_ulong::MAX)) as std::os::raw::c_ulong,
                m_GetBlock: Some(pdf_file_get_block),
                m_Param: (&mut *file_state) as *mut PdfFileAccess as *mut std::ffi::c_void,
            });
            let b = pdfium.bindings();
            let doc_handle = b
                .FPDF_LoadCustomDocument((&mut *file_access) as *mut FPDF_FILEACCESS, pdf_password);
            if doc_handle.is_null() {
                let code = b.FPDF_GetLastError() as u32;
                if code == FPDF_ERR_PASSWORD {
                    return Err(format!(
                        "PDF_PASSWORD_REQUIRED{}",
                        if pdf_password.is_some() {
                            ": 密码不正确"
                        } else {
                            ": 此 PDF 已加密，需要输入密码"
                        }
                    ));
                }
                return Err(format!("PDF 文档打开失败 (code {code})"));
            }
            let page_count = b.FPDF_GetPageCount(doc_handle).max(0) as usize;
            if page_count == 0 || page >= page_count {
                b.FPDF_CloseDocument(doc_handle);
                return Err(format!(
                    "PDF 页码无效或没有页面: page={page}, count={page_count}"
                ));
            }
            let page_handle = b.FPDF_LoadPage(doc_handle, page as i32);
            if page_handle.is_null() {
                b.FPDF_CloseDocument(doc_handle);
                return Err("PDF 页面加载失败".into());
            }
            let pw = b.FPDF_GetPageWidthF(page_handle);
            let ph = b.FPDF_GetPageHeightF(page_handle);
            if pw <= 0.0 || ph <= 0.0 {
                b.FPDF_ClosePage(page_handle);
                b.FPDF_CloseDocument(doc_handle);
                return Err(format!("PDF 页面尺寸无效: {pw}x{ph}"));
            }
            let bs = if base_scale.is_finite() && base_scale > 0.0 {
                base_scale
            } else {
                1920.0 / pw.max(ph)
            };
            let lw = (pw * bs).round().max(1.0) as u32;
            let lh = (ph * bs).round().max(1.0) as u32;
            return Ok(Self {
                not_send: PhantomData,
                session: Session::Pdf(PdfSession {
                    doc_handle,
                    page_handle,
                    _file_access: file_access,
                    _file_state: file_state,
                    pdfium,
                    page_count,
                    page_width_pt: pw,
                    page_height_pt: ph,
                    base_scale: bs,
                    scratch: Vec::new(),
                }),
                logical_width: lw,
                logical_height: lh,
                icc_profile: None,
                cmyk_handled_by_wic: false,
            });
        }

        let factory = wic_factory()?;
        let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
        if wide.contains(&0) {
            return Err("文件路径包含 NUL".into());
        }
        wide.push(0);
        unsafe {
            let decoder = factory
                .CreateDecoderFromFilename(
                    PCWSTR(wide.as_ptr()),
                    None,
                    GENERIC_READ,
                    WICDecodeMetadataCacheOnDemand,
                )
                .map_err(|e| format!("WIC 打开图片失败: {e}"))?;
            let frame_count = decoder.GetFrameCount().unwrap_or(1);
            if frame_count == 0 {
                return Err("WIC 图片没有帧".into());
            }
            if page >= frame_count as usize {
                return Err(format!("页码超出范围: page={page}, count={frame_count}"));
            }
            let frame = decoder
                .GetFrame(page as u32)
                .map_err(|e| format!("WIC 获取帧失败: {e}"))?;
            let (mut rw, mut rh) = (0u32, 0u32);
            frame
                .GetSize(&mut rw, &mut rh)
                .map_err(|e| format!("WIC 获取尺寸失败: {e}"))?;
            if rw == 0 || rh == 0 {
                return Err("WIC 图片尺寸为 0".into());
            }
            let ext = path
                .extension()
                .and_then(|s| s.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            let orientation = crate::exif_meta::exif_orientation(path);
            let pixel_format = frame.GetPixelFormat().unwrap_or_default();
            let cmyk = pixel_format == GUID_WICPixelFormat32bppCMYK
                || pixel_format == GUID_WICPixelFormat64bppCMYK;
            let use_fallback = ext == "webp";

            let target_fmt = if cmyk {
                GUID_WICPixelFormat32bppBGRA
            } else {
                GUID_WICPixelFormat32bppRGBA
            };
            let converter = factory
                .CreateFormatConverter()
                .map_err(|e| format!("WIC 创建格式转换器失败: {e}"))?;
            let init_res = converter.Initialize(
                &frame,
                &target_fmt,
                WICBitmapDitherTypeNone,
                None,
                0.0,
                WICBitmapPaletteTypeCustom,
            );
            if init_res.is_err() {
                return Err(format!(
                    "WIC 初始化像素转换失败: {:?}",
                    init_res.err().unwrap()
                ));
            }

            let icc = if cmyk {
                None
            } else {
                crate::color_mgmt::path_icc_profile(path).or_else(|| frame_icc_bytes(&frame))
            };
            let (lw, lh) = if matches!(orientation, 5..=8) {
                (rh, rw)
            } else {
                (rw, rh)
            };
            Ok(Self {
                not_send: PhantomData,
                session: Session::Raster(RasterSession {
                    factory,
                    decoder,
                    frame,
                    converter,
                    path: path.to_path_buf(),
                    page,
                    raw_width: rw,
                    raw_height: rh,
                    orientation,
                    cmyk_bgra: cmyk,
                    use_fallback,
                    fallback_full: None,
                    fallback_cached_bytes: 0,
                }),
                logical_width: lw,
                logical_height: lh,
                icc_profile: icc,
                cmyk_handled_by_wic: cmyk,
            })
        }
    }

    pub fn logical_size(&self) -> (u32, u32) {
        (self.logical_width, self.logical_height)
    }

    pub fn switch_page(&mut self, new_page: usize) -> Result<(), String> {
        match &mut self.session {
            Session::Pdf(p) => {
                let _pdfium_guard = crate::decode::lock_pdfium();
                if new_page >= p.page_count {
                    return Err(format!("页码超出范围: {new_page} >= {}", p.page_count));
                }
                let b = p.pdfium.bindings();
                let old_page = p.page_handle;
                let new_handle = b.FPDF_LoadPage(p.doc_handle, new_page as i32);
                if new_handle.is_null() {
                    return Err(format!("无法加载第 {} 页", new_page + 1));
                }
                let pw = b.FPDF_GetPageWidthF(new_handle);
                let ph = b.FPDF_GetPageHeightF(new_handle);
                p.page_handle = new_handle;
                p.page_width_pt = pw;
                p.page_height_pt = ph;
                b.FPDF_ClosePage(old_page);
                let bs = p.base_scale;
                self.logical_width = (pw * bs).round().max(1.0) as u32;
                self.logical_height = (ph * bs).round().max(1.0) as u32;
                Ok(())
            }
            Session::Raster(r) => {
                let count = unsafe { r.decoder.GetFrameCount().unwrap_or(1) as usize };
                if new_page >= count {
                    return Err(format!("页码超出范围: {new_page} >= {count}"));
                }
                unsafe {
                    let frame = r
                        .decoder
                        .GetFrame(new_page as u32)
                        .map_err(|e| format!("WIC 获取帧失败: {e}"))?;
                    let (mut rw, mut rh) = (0u32, 0u32);
                    frame
                        .GetSize(&mut rw, &mut rh)
                        .map_err(|e| format!("WIC 获取尺寸失败: {e}"))?;
                    if rw == 0 || rh == 0 {
                        return Err("WIC 图片尺寸为 0".into());
                    }
                    let target_fmt = if r.cmyk_bgra {
                        GUID_WICPixelFormat32bppBGRA
                    } else {
                        GUID_WICPixelFormat32bppRGBA
                    };
                    let converter = r
                        .factory
                        .CreateFormatConverter()
                        .map_err(|e| format!("WIC 创建格式转换器失败: {e}"))?;
                    converter
                        .Initialize(
                            &frame,
                            &target_fmt,
                            WICBitmapDitherTypeNone,
                            None,
                            0.0,
                            WICBitmapPaletteTypeCustom,
                        )
                        .map_err(|e| format!("WIC 初始化像素转换失败: {e}"))?;
                    r.frame = frame;
                    r.converter = converter;
                    r.raw_width = rw;
                    r.raw_height = rh;
                    r.page = new_page;
                    r.clear_local_fallback();
                    {
                        let mut guard = large_fallback_slot()
                            .lock()
                            .unwrap_or_else(|e| e.into_inner());
                        if guard
                            .as_ref()
                            .is_some_and(|(p, pg, _)| p == &r.path && *pg != new_page)
                        {
                            *guard = None;
                        }
                    }
                    self.logical_width = if matches!(r.orientation, 5..=8) {
                        rh
                    } else {
                        rw
                    };
                    self.logical_height = if matches!(r.orientation, 5..=8) {
                        rw
                    } else {
                        rh
                    };
                    Ok(())
                }
            }
            Session::Psd { .. } => Err("PSD 仅单页，不支持换页".into()),
        }
    }

    pub fn page_count(&self) -> usize {
        match &self.session {
            Session::Raster(s) => unsafe { s.decoder.GetFrameCount().unwrap_or(1) as usize },
            Session::Pdf(s) => s.page_count,
            Session::Psd { pages, .. } => *pages,
        }
    }

    /// 按像素网格精确解码逻辑区域，返回图像及其对应的真实逻辑矩形（消除 round 造成的瓦片间半像素误差）。
    pub fn decode_region_exact(
        &mut self,
        logical_rect: [f32; 4],
        scale: f32,
    ) -> Result<(RgbaImage, [f32; 4]), String> {
        self.decode_region_exact_cancellable(logical_rect, scale, &|| false)
    }

    pub fn decode_region_exact_cancellable(
        &mut self,
        logical_rect: [f32; 4],
        scale: f32,
        cancel: &dyn Fn() -> bool,
    ) -> Result<(RgbaImage, [f32; 4]), String> {
        if cancel() {
            return Err("已取消".into());
        }
        if !matches!(self.session, Session::Pdf(_)) {
            let r = [
                logical_rect[0].floor().max(0.0) as u32,
                logical_rect[1].floor().max(0.0) as u32,
                logical_rect[2].round().max(1.0) as u32,
                logical_rect[3].round().max(1.0) as u32,
            ];
            let img = self.decode_region_cancellable(r, scale, cancel)?;
            let lr = [r[0] as f32, r[1] as f32, r[2] as f32, r[3] as f32];
            return Ok((img, lr));
        }
        let Session::Pdf(p) = &mut self.session else {
            unreachable!()
        };
        let Some(_pdfium_guard) = crate::decode::lock_pdfium_cancellable(cancel) else {
            return Err("已取消".into());
        };
        if cancel() {
            return Err("已取消".into());
        }
        let px0 = (logical_rect[0] * scale).round() as i32;
        let py0 = (logical_rect[1] * scale).round() as i32;
        let px1 = ((logical_rect[0] + logical_rect[2]) * scale).round() as i32;
        let py1 = ((logical_rect[1] + logical_rect[3]) * scale).round() as i32;
        let out_w = (px1 - px0).max(1);
        let out_h = (py1 - py0).max(1);
        let s_pdf = p.base_scale * scale;
        let full_w = (p.page_width_pt * s_pdf).round().max(1.0) as i32;
        let full_h = (p.page_height_pt * s_pdf).round().max(1.0) as i32;
        let img = p.render_window(px0, py0, out_w, out_h, full_w, full_h)?;
        if cancel() {
            return Err("已取消".into());
        }
        let exact_lr = [
            px0 as f32 / scale,
            py0 as f32 / scale,
            out_w as f32 / scale,
            out_h as f32 / scale,
        ];
        Ok((img, exact_lr))
    }

    pub fn decode_region(&mut self, rect: [u32; 4], scale: f32) -> Result<RgbaImage, String> {
        self.decode_region_inner(rect, scale, None)
    }

    /// 带取消回调的区域解码。WIC 光栅路径按 96 行条带解码并逐条带检查 `cancel`；
    /// 取消时返回 `Err("cancelled")`，调用方可据此避免将取消计入瓦片失败。
    pub fn decode_region_cancellable(
        &mut self,
        rect: [u32; 4],
        scale: f32,
        cancel: &dyn Fn() -> bool,
    ) -> Result<RgbaImage, String> {
        self.decode_region_inner(rect, scale, Some(cancel))
    }

    fn decode_region_inner(
        &mut self,
        rect: [u32; 4],
        scale: f32,
        cancel_opt: Option<&dyn Fn() -> bool>,
    ) -> Result<RgbaImage, String> {
        let cancel: &dyn Fn() -> bool = match cancel_opt {
            Some(c) => c,
            None => &|| false,
        };
        let [x, y, w, h] = rect;
        if cancel() {
            return Err("cancelled".into());
        }
        if w == 0 || h == 0 {
            return Err("区域宽高必须大于 0".into());
        }
        let x2 = x.checked_add(w).ok_or("区域坐标溢出")?;
        let y2 = y.checked_add(h).ok_or("区域坐标溢出")?;
        if x2 > self.logical_width || y2 > self.logical_height {
            return Err(format!(
                "区域 {:?} 超出逻辑源尺寸 {}x{}",
                rect, self.logical_width, self.logical_height
            ));
        }
        if !scale.is_finite() || scale <= 0.0 {
            return Err(format!("scale 无效: {scale}"));
        }
        let out_w = ((w as f32) * scale).round().max(1.0) as u32;
        let out_h = ((h as f32) * scale).round().max(1.0) as u32;

        match &mut self.session {
            Session::Psd { path, .. } => {
                let mut r = crate::psd_rows::PsdRowReader::open(path)?;
                if r.color_mode == 4 {
                    let img = r.decode_region_cmyk_rgba_cancellable(x, y, w, h, cancel)?;
                    self.cmyk_handled_by_wic = true;
                    if img.width() != out_w || img.height() != out_h {
                        return Ok(imageops::resize(
                            &img,
                            out_w,
                            out_h,
                            imageops::FilterType::Triangle,
                        ));
                    }
                    Ok(img)
                } else {
                    self.cmyk_handled_by_wic = false;
                    let img = r.decode_region_rgba_cancellable(x, y, w, h, cancel)?;
                    if img.width() != out_w || img.height() != out_h {
                        Ok(imageops::resize(
                            &img,
                            out_w,
                            out_h,
                            imageops::FilterType::Triangle,
                        ))
                    } else {
                        Ok(img)
                    }
                }
            }
            Session::Pdf(p) => {
                let Some(_pdfium_guard) = crate::decode::lock_pdfium_cancellable(cancel) else {
                    return Err("cancelled".into());
                };
                if cancel() {
                    return Err("cancelled".into());
                }
                let out = p.decode_region([x, y, w, h], scale)?;
                if cancel() {
                    return Err("cancelled".into());
                }
                Ok(out)
            }
            Session::Raster(r) => {
                if cancel() {
                    return Err("cancelled".into());
                }
                if cancel_opt.is_some()
                    && !r.use_fallback
                    && (h >= 256 || scale < 1.0)
                    && u64::from(w) * u64::from(h) <= 32_000_000
                {
                    match r.decode_region_strip(rect, out_w, out_h, cancel) {
                        Ok(img) => return Ok(img),
                        Err(e) => {
                            if e == "cancelled" || cancel() {
                                return Err("cancelled".into());
                            }
                        }
                    }
                }
                let img = r.decode_region(rect, out_w, out_h)?;
                if cancel() {
                    return Err("cancelled".into());
                }
                Ok(img)
            }
        }
    }

    pub fn decode_fit(&mut self, max_edge: u32) -> Result<(RgbaImage, f32), String> {
        self.decode_fit_cancellable(max_edge, &|| false)
    }

    /// 带取消回调的 fit 底图解码；`fit_scale` 恒等于返回图像宽度除以朝向转正后的逻辑宽度。
    pub fn decode_fit_cancellable(
        &mut self,
        max_edge: u32,
        cancel: &dyn Fn() -> bool,
    ) -> Result<(RgbaImage, f32), String> {
        if matches!(self.session, Session::Pdf(_)) {
            return self.decode_fit_pdf_cancellable(max_edge, cancel);
        }
        if cancel() {
            return Err("cancelled".into());
        }
        let max_edge = max_edge.max(1);
        let long = self.logical_width.max(self.logical_height).max(1) as f32;
        let fit_ratio = max_edge as f32 / long;
        let fit_w = ((self.logical_width as f32) * fit_ratio).round().max(1.0) as u32;
        let fit_h = ((self.logical_height as f32) * fit_ratio).round().max(1.0) as u32;

        let out_img = match &mut self.session {
            Session::Psd { path, .. } => {
                let d = crate::psd_preview::decode_composite(path, Some(max_edge))?;
                (*d.rgba).clone()
            }
            Session::Pdf(_) => unreachable!(),
            Session::Raster(r) => r.decode_fit(fit_w, fit_h)?,
        };
        if cancel() {
            return Err("cancelled".into());
        }
        let fit_scale = out_img.width() as f32 / self.logical_width.max(1) as f32;
        Ok((out_img, fit_scale))
    }

    pub fn decode_fit_pdf_cancellable(
        &mut self,
        max_edge: u32,
        cancel: &dyn Fn() -> bool,
    ) -> Result<(RgbaImage, f32), String> {
        if !matches!(self.session, Session::Pdf(_)) {
            return self.decode_fit_cancellable(max_edge, cancel);
        }
        if cancel() {
            return Err("已取消".into());
        }
        let max_edge = max_edge.max(1);
        let long = self.logical_width.max(self.logical_height).max(1) as f32;
        let fit_ratio = max_edge as f32 / long;
        let fit_w = ((self.logical_width as f32) * fit_ratio).round().max(1.0) as u32;
        let fit_h = ((self.logical_height as f32) * fit_ratio).round().max(1.0) as u32;
        let Session::Pdf(p) = &mut self.session else {
            unreachable!()
        };
        let Some(_pdfium_guard) = crate::decode::lock_pdfium_cancellable(cancel) else {
            return Err("已取消".into());
        };
        if cancel() {
            return Err("已取消".into());
        }
        let out_img = p.render_fit(fit_w, fit_h)?;
        if cancel() {
            return Err("已取消".into());
        }
        let fit_scale = out_img.width() as f32 / self.logical_width.max(1) as f32;
        Ok((out_img, fit_scale))
    }
}

impl PdfSession {
    /// 直接以像素偏移渲染视口区域（FPDF_RenderPageBitmap 的 size_x/size_y 是整页缩放后的总像素尺寸，
    /// start_x/start_y 为相对瓦片左上角的负偏移，pdfium 只光栅化与瓦片相交的内容）。
    fn render_window(
        &mut self,
        tx: i32,
        ty: i32,
        tw: i32,
        th: i32,
        full_w: i32,
        full_h: i32,
    ) -> Result<RgbaImage, String> {
        let _pdfium_guard = crate::decode::lock_pdfium();
        if tw <= 0 || th <= 0 || full_w <= 0 || full_h <= 0 {
            return Err("PDF 渲染尺寸无效".into());
        }
        if i64::from(tw) * i64::from(th) > 64_000_000 {
            return Err("PDF 单次渲染尺寸超过像素预算".into());
        }
        let needed = (tw as usize) * (th as usize) * 4;
        if self.scratch.len() < needed {
            self.scratch.resize(needed, 255);
        }
        let b = self.pdfium.bindings();
        let stride = tw.checked_mul(4).ok_or("stride overflow")?;
        {
            let bm: FPDF_BITMAP = b.FPDFBitmap_CreateEx(
                tw,
                th,
                4, // FPDFBitmap_BGRA = 4（2 是 Gray 灰度格式，绝不能用）；配合 FPDF_REVERSE_BYTE_ORDER 输出 RGBA
                self.scratch.as_mut_ptr() as *mut _,
                stride,
            );
            if bm.is_null() {
                return Err("FPDFBitmap_CreateEx 失败".into());
            }
            b.FPDFBitmap_FillRect(bm, 0, 0, tw, th, 0xFFFFFFFF);
            let annot = if crate::config::pdf_render_annotations_enabled() {
                1
            } else {
                0
            };
            // FPDF_ANNOT | FPDF_REVERSE_BYTE_ORDER | FPDF_RENDER_LIMITEDIMAGECACHE(512) —— 限制大图缓存，防止 5000² CMYK 图常驻数百 MB
            let flags = annot | 16 | 512;
            b.FPDF_RenderPageBitmap(bm, self.page_handle, -tx, -ty, full_w, full_h, 0, flags);
            b.FPDFBitmap_Destroy(bm);
        }
        RgbaImage::from_raw(tw as u32, th as u32, self.scratch[..needed].to_vec())
            .ok_or_else(|| "PDF 位图缓冲尺寸不匹配".into())
    }

    fn decode_region(&mut self, rect: [u32; 4], scale: f32) -> Result<RgbaImage, String> {
        let [x, y, w, h] = rect;
        let out_w = ((w as f32) * scale).round().max(1.0) as i32;
        let out_h = ((h as f32) * scale).round().max(1.0) as i32;
        let s_pdf = self.base_scale * scale;
        let full_w = (self.page_width_pt * s_pdf).round().max(1.0) as i32;
        let full_h = (self.page_height_pt * s_pdf).round().max(1.0) as i32;
        let tx = ((x as f32) * scale).round() as i32;
        let ty = ((y as f32) * scale).round() as i32;
        self.render_window(tx, ty, out_w, out_h, full_w, full_h)
    }

    fn render_fit(&mut self, fit_w: u32, fit_h: u32) -> Result<RgbaImage, String> {
        self.render_window(0, 0, fit_w as i32, fit_h as i32, fit_w as i32, fit_h as i32)
    }
}

fn psd_canvas_size(path: &Path) -> Option<(u32, u32)> {
    let mut f = std::fs::File::open(path).ok()?;
    let mut header = [0u8; 26];
    f.read_exact(&mut header).ok()?;
    if &header[..4] != b"8BPS" {
        return None;
    }
    let h = u32::from_be_bytes(header[14..18].try_into().ok()?);
    let w = u32::from_be_bytes(header[18..22].try_into().ok()?);
    Some((w, h))
}

impl RasterSession {
    fn decode_raw_rect(&self, rect: WICRect) -> Result<RgbaImage, String> {
        let (rw, rh) = (rect.Width as u32, rect.Height as u32);
        let stride = rw.checked_mul(4).ok_or("stride 溢出")?;
        let byte_len = (stride as usize)
            .checked_mul(rh as usize)
            .ok_or("像素缓冲大小溢出")?;
        let mut buf = vec![0u8; byte_len];
        unsafe {
            self.converter
                .CopyPixels(&rect, stride, &mut buf)
                .map_err(|e| format!("WIC CopyPixels 失败: {e}"))?;
        }
        if self.cmyk_bgra {
            for px in buf.chunks_exact_mut(4) {
                px.swap(0, 2);
            }
        }
        RgbaImage::from_raw(rw, rh, buf).ok_or_else(|| "RGBA 缓冲尺寸不匹配".into())
    }

    fn crop_from_fallback(&mut self, rect: [u32; 4]) -> Result<RgbaImage, String> {
        let [x, y, w, h] = rect;
        self.with_fallback(|full| {
            let x0 = x.min(full.width());
            let y0 = y.min(full.height());
            let x1 = x.saturating_add(w).min(full.width());
            let y1 = y.saturating_add(h).min(full.height());
            if x1 <= x0 || y1 <= y0 {
                return Err("回退裁剪区域越界".into());
            }
            let sub = imageops::crop_imm(full, x0, y0, x1 - x0, y1 - y0).to_image();
            if (x1 - x0, y1 - y0) == (w, h) {
                return Ok(sub);
            }
            let mut out = RgbaImage::new(w, h);
            imageops::overlay(&mut out, &sub, 0, 0);
            Ok(out)
        })
    }

    fn decode_region_strip(
        &mut self,
        rect: [u32; 4],
        out_w: u32,
        out_h: u32,
        cancel: &dyn Fn() -> bool,
    ) -> Result<RgbaImage, String> {
        let [ox, oy, ow, oh] = rect;
        if ox.checked_add(ow).is_none_or(|x2| x2 > self.raw_width)
            || oy.checked_add(oh).is_none_or(|y2| y2 > self.raw_height)
        {
            return Err("WIC 逻辑区域越界".into());
        }
        let (rx, ry, rw, rh) =
            oriented_region_to_raw(rect, self.raw_width, self.raw_height, self.orientation);
        if rw == 0
            || rh == 0
            || rx.checked_add(rw).is_none_or(|x2| x2 > self.raw_width)
            || ry.checked_add(rh).is_none_or(|y2| y2 > self.raw_height)
        {
            return Err("WIC 原始区域越界".into());
        }
        let stride = (rw as usize).checked_mul(4).ok_or("stride 溢出")?;
        let byte_len = stride.checked_mul(rh as usize).ok_or("像素缓冲大小溢出")?;
        let mut raw_buf = Vec::new();
        raw_buf
            .try_reserve_exact(byte_len)
            .map_err(|_| "像素缓冲分配失败".to_string())?;
        raw_buf.resize(byte_len, 0);

        let strip_h = 96u32;
        let mut sy = 0u32;
        while sy < rh {
            if cancel() {
                return Err("cancelled".into());
            }
            let sh = strip_h.min(rh - sy);
            let wic_rect = WICRect {
                X: rx as i32,
                Y: (ry + sy) as i32,
                Width: rw as i32,
                Height: sh as i32,
            };
            let off = (sy as usize) * stride;
            let end = off + (sh as usize) * stride;
            unsafe {
                self.converter
                    .CopyPixels(&wic_rect, stride as u32, &mut raw_buf[off..end])
                    .map_err(|e| format!("WIC 条带 CopyPixels 失败: {e}"))?;
            }
            sy += sh;
        }
        if cancel() {
            return Err("cancelled".into());
        }
        if self.cmyk_bgra {
            for px in raw_buf.chunks_exact_mut(4) {
                px.swap(0, 2);
            }
        }
        let raw_img = RgbaImage::from_raw(rw, rh, raw_buf)
            .ok_or_else(|| "RGBA 缓冲尺寸不匹配".to_string())?;
        let oriented = apply_exif_orientation(DynamicImage::ImageRgba8(raw_img), self.orientation)
            .into_rgba8();
        if oriented.width() == out_w && oriented.height() == out_h {
            Ok(oriented)
        } else {
            Ok(imageops::resize(
                &oriented,
                out_w,
                out_h,
                imageops::FilterType::Triangle,
            ))
        }
    }

    fn decode_region(
        &mut self,
        rect: [u32; 4],
        out_w: u32,
        out_h: u32,
    ) -> Result<RgbaImage, String> {
        let oriented = if self.use_fallback {
            self.crop_from_fallback(rect)?
        } else {
            let (rx, ry, rw, rh) =
                oriented_region_to_raw(rect, self.raw_width, self.raw_height, self.orientation);
            if rw == 0
                || rh == 0
                || rx.checked_add(rw).is_none_or(|x2| x2 > self.raw_width)
                || ry.checked_add(rh).is_none_or(|y2| y2 > self.raw_height)
            {
                return Err("WIC 原始区域越界".into());
            }
            let wic_rect = WICRect {
                X: rx as i32,
                Y: ry as i32,
                Width: rw as i32,
                Height: rh as i32,
            };
            match self.decode_raw_rect(wic_rect) {
                Ok(raw_img) => {
                    apply_exif_orientation(DynamicImage::ImageRgba8(raw_img), self.orientation)
                        .into_rgba8()
                }
                Err(_) => {
                    self.use_fallback = true;
                    self.crop_from_fallback(rect)?
                }
            }
        };
        if oriented.width() == out_w && oriented.height() == out_h {
            return Ok(oriented);
        }
        Ok(imageops::resize(
            &oriented,
            out_w,
            out_h,
            imageops::FilterType::Triangle,
        ))
    }

    fn decode_fit(&mut self, fit_w: u32, fit_h: u32) -> Result<RgbaImage, String> {
        if !self.use_fallback {
            let (raw_fit_w, raw_fit_h) = if matches!(self.orientation, 5..=8) {
                (fit_h, fit_w)
            } else {
                (fit_w, fit_h)
            };
            let cmyk = self.cmyk_bgra;
            let scaled = unsafe {
                let scaler = self.factory.CreateBitmapScaler();
                let conv = self.factory.CreateFormatConverter();
                match (scaler, conv) {
                    (Ok(scaler), Ok(conv)) => {
                        let r1 = scaler.Initialize(
                            &self.frame,
                            raw_fit_w,
                            raw_fit_h,
                            WICBitmapInterpolationModeFant,
                        );
                        if r1.is_err() {
                            None
                        } else {
                            let fmt = if cmyk {
                                GUID_WICPixelFormat32bppBGRA
                            } else {
                                GUID_WICPixelFormat32bppRGBA
                            };
                            let r2 = conv.Initialize(
                                &scaler,
                                &fmt,
                                WICBitmapDitherTypeNone,
                                None,
                                0.0,
                                WICBitmapPaletteTypeCustom,
                            );
                            if r2.is_err() {
                                None
                            } else {
                                let stride = raw_fit_w * 4;
                                let mut buf = vec![0u8; (stride * raw_fit_h) as usize];
                                match conv.CopyPixels(std::ptr::null(), stride, &mut buf) {
                                    Ok(()) => {
                                        if cmyk {
                                            for px in buf.chunks_exact_mut(4) {
                                                px.swap(0, 2);
                                            }
                                        }
                                        RgbaImage::from_raw(raw_fit_w, raw_fit_h, buf)
                                    }
                                    Err(_) => None,
                                }
                            }
                        }
                    }
                    _ => None,
                }
            };
            if let Some(raw_scaled) = scaled {
                return Ok(apply_exif_orientation(
                    DynamicImage::ImageRgba8(raw_scaled),
                    self.orientation,
                )
                .into_rgba8());
            }
        }
        self.with_fallback(|full| {
            Ok(imageops::resize(
                full,
                fit_w,
                fit_h,
                imageops::FilterType::Triangle,
            ))
        })
    }
}

fn apply_exif_orientation(img: DynamicImage, orientation: u16) -> DynamicImage {
    crate::decode::apply_exif_orientation(img, orientation)
}

fn oriented_region_to_raw(
    region: [u32; 4],
    raw_width: u32,
    raw_height: u32,
    orientation: u16,
) -> (u32, u32, u32, u32) {
    let [x, y, width, height] = region;
    let sub = |a: u32, b: u32| a.saturating_sub(b);
    match orientation {
        2 => (sub(sub(raw_width, x), width), y, width, height),
        3 => (
            sub(sub(raw_width, x), width),
            sub(sub(raw_height, y), height),
            width,
            height,
        ),
        4 => (x, sub(sub(raw_height, y), height), width, height),
        5 => (y, x, height, width),
        6 => (y, sub(sub(raw_height, x), width), height, width),
        7 => (
            sub(sub(raw_width, y), height),
            sub(sub(raw_height, x), width),
            height,
            width,
        ),
        8 => (sub(sub(raw_width, y), height), x, height, width),
        _ => (x, y, width, height),
    }
}

#[cfg(test)]
mod live_tests {
    use super::*;
    use std::time::Instant;

    #[test]
    #[ignore = "manual local benchmark"]
    fn live_perf_on_user_files() {
        let Some(pdf_path) = std::env::var_os("KAKAVIEW_TEST_PDF")
            .map(PathBuf::from)
            .filter(|p| p.exists())
        else {
            eprintln!("KAKAVIEW_TEST_PDF not set or missing, skipping");
            return;
        };
        let t = Instant::now();
        let mut dec = RegionDecoder::open(&pdf_path, 0, 2200.0 / 2979.87, None).unwrap();
        println!(
            "PDF open: {:.1}ms logical={:?}",
            t.elapsed().as_secs_f64() * 1000.0,
            dec.logical_size()
        );
        let (lw, lh) = dec.logical_size();
        let t1 = Instant::now();
        let mut total = 0.0;
        for (dx, dy) in [(0, 0), (1, 1), (2, 0), (0, 2)] {
            let cx = (lw as i32 - 400) / 2 + dx * 100;
            let cy = (lh as i32 - 400) / 2 + dy * 100;
            let r = [cx.max(0) as u32, cy.max(0) as u32, 400, 400];
            let t2 = Instant::now();
            let img = dec.decode_region(r, 2.0).unwrap();
            let dt = t2.elapsed().as_secs_f64() * 1000.0;
            total += dt;
            assert_eq!((img.width(), img.height()), (800, 800));
        }
        println!(
            "PDF 4 tiles (scale=2, 2048px each) total={:.1}ms avg={:.1}ms (outer {:.1}ms)",
            total,
            total / 4.0,
            t1.elapsed().as_secs_f64() * 1000.0
        );
    }
}

#[cfg(test)]
mod region_decoder_unit_tests {
    use super::*;

    #[test]
    fn wic_raster_region_colors_cancellable_and_square_orientation() {
        let dir = std::env::temp_dir().join(format!("kv-rd-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let bmp_path = dir.join("colors.bmp");
        let img = RgbaImage::from_fn(64, 48, |x, _y| {
            if x < 32 {
                image::Rgba([255, 0, 0, 255])
            } else {
                image::Rgba([0, 0, 255, 255])
            }
        });
        image::DynamicImage::ImageRgba8(img)
            .save(&bmp_path)
            .unwrap();

        let mut dec = RegionDecoder::open(&bmp_path, 0, 1.0, None).unwrap();
        assert_eq!(dec.logical_size(), (64, 48));
        let left = dec
            .decode_region_cancellable([0, 0, 32, 48], 1.0, &|| false)
            .unwrap();
        assert_eq!(left.width(), 32);
        assert!(
            left.get_pixel(5, 5)[0] > 250 && left.get_pixel(5, 5)[2] < 5,
            "red pixel: {:?}",
            left.get_pixel(5, 5)
        );
        let right = dec.decode_region([32, 0, 32, 48], 1.0).unwrap();
        assert!(
            right.get_pixel(10, 10)[2] > 250 && right.get_pixel(10, 10)[0] < 5,
            "blue pixel: {:?}",
            right.get_pixel(10, 10)
        );
        assert!(
            dec.decode_region([60, 0, 10, 10], 1.0).is_err(),
            "out of bounds must Err"
        );
        assert_eq!(
            dec.decode_region_cancellable([0, 0, 32, 32], 1.0, &|| true)
                .unwrap_err(),
            "cancelled"
        );

        // PNG tall strip cancellable path
        let png_path = dir.join("tall.png");
        let tall = RgbaImage::from_fn(120, 700, |_x, y| {
            if y < 350 {
                image::Rgba([255, 0, 0, 255])
            } else {
                image::Rgba([0, 255, 0, 255])
            }
        });
        image::DynamicImage::ImageRgba8(tall)
            .save(&png_path)
            .unwrap();
        let mut pdec = RegionDecoder::open(&png_path, 0, 1.0, None).unwrap();
        let reg = pdec
            .decode_region_cancellable([10, 200, 100, 500], 1.0, &|| false)
            .unwrap();
        assert_eq!(reg.dimensions(), (100, 500));
        assert!(reg.get_pixel(5, 50)[0] > 250 && reg.get_pixel(5, 450)[1] > 250);
        assert!(
            pdec.decode_region_cancellable([10, 0, 100, 700], 1.0, &|| true)
                .is_err()
        );
        let (fit, fs) = pdec.decode_fit_cancellable(256, &|| false).unwrap();
        assert!((fit.width() as f32 / 120.0 - fs).abs() < 1e-6);

        drop(dec);
        drop(pdec);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn square_exif_orientation_applied_in_fallback_and_jpeg() {
        let dir = std::env::temp_dir().join(format!("kv-rd-exif-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let img = RgbaImage::from_fn(32, 32, |x, y| {
            if x < 16 && y < 16 {
                image::Rgba([255, 0, 0, 255])
            } else {
                image::Rgba([0, 0, 255, 255])
            }
        });

        // WebP via decode_fallback_image with orientation 6 (square)
        let webp_path = dir.join("sq.webp");
        img.save(&webp_path).unwrap();
        let fb = decode_fallback_image(&webp_path, 6).unwrap();
        let exp6 = apply_exif_orientation(DynamicImage::ImageRgba8(img.clone()), 6).into_rgba8();
        assert_eq!(fb.dimensions(), exp6.dimensions());
        assert!(
            compare_diff(&fb, &exp6) < 40,
            "webp fallback exif 6 not applied"
        );

        // JPEG with APP1 Exif orientation=6 inserted after SOI -> exif_meta and RegionDecoder agree
        let jpg_path = dir.join("sq_exif.jpg");
        let mut jpeg: Vec<u8> = Vec::new();
        {
            let mut enc = image::codecs::jpeg::JpegEncoder::new(&mut jpeg);
            enc.encode_image(&img).unwrap();
        }
        let tiff: [u8; 26] = [
            b'I', b'I', 42, 0, 8, 0, 0, 0, 1, 0, 0x12, 0x01, 3, 0, 1, 0, 0, 0, 6, 0, 0, 0, 0, 0, 0,
            0,
        ];
        let mut app1 = vec![0xFF, 0xE1];
        let seg_len = (2 + 6 + tiff.len()) as u16;
        app1.extend_from_slice(&seg_len.to_be_bytes());
        app1.extend_from_slice(b"Exif\x00\x00");
        app1.extend_from_slice(&tiff);
        let mut full = vec![0xFF, 0xD8];
        full.extend_from_slice(&app1);
        full.extend_from_slice(&jpeg[2..]);
        std::fs::write(&jpg_path, full).unwrap();

        let orient = crate::exif_meta::exif_orientation(&jpg_path);
        assert_eq!(orient, 6);
        let mut dec = RegionDecoder::open(&jpg_path, 0, 1.0, None).unwrap();
        assert_eq!(dec.logical_size(), (32, 32));
        let r1 = dec.decode_region([0, 0, 16, 16], 1.0).unwrap();
        let full_oriented =
            apply_exif_orientation(DynamicImage::ImageRgba8(img), orient).into_rgba8();
        assert!(
            compare_diff(
                &r1,
                &imageops::crop_imm(&full_oriented, 0, 0, 16, 16).to_image()
            ) < 40
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    fn compare_diff(a: &RgbaImage, b: &RgbaImage) -> i32 {
        let mut maxd = 0i32;
        for (pa, pb) in a.as_raw().chunks_exact(4).zip(b.as_raw().chunks_exact(4)) {
            for c in 0..3 {
                maxd = maxd.max((i32::from(pa[c]) - i32::from(pb[c])).abs());
            }
        }
        maxd
    }
}
