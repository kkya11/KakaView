mod ai;
mod badge;
mod eps;
mod input;
mod pdf;
mod psd;
mod svg;
mod tiff;

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::{AtomicI32, Ordering};

use image::RgbaImage;
use windows_core::BOOL;
use windows::Win32::Foundation::{CLASS_E_CLASSNOTAVAILABLE, CLASS_E_NOAGGREGATION, E_FAIL, E_NOINTERFACE, E_POINTER, S_FALSE, S_OK};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateDIBSection, DIB_RGB_COLORS, DeleteObject, HBITMAP, HGDIOBJ,
};
use windows::Win32::System::Com::{
    CoTaskMemFree, IClassFactory, IClassFactory_Impl, IStream, STATFLAG_DEFAULT, STATSTG,
};
use windows::Win32::UI::Shell::{
    IInitializeWithItem, IInitializeWithItem_Impl, IThumbnailProvider, IThumbnailProvider_Impl,
    SIGDN_FILESYSPATH, WTSAT_ARGB, WTSAT_RGB, WTS_ALPHATYPE,
};
use windows::Win32::UI::Shell::PropertiesSystem::{
    IInitializeWithFile, IInitializeWithFile_Impl, IInitializeWithStream, IInitializeWithStream_Impl,
};
use windows::core::{GUID, IUnknown, Interface, PCWSTR, Ref};

use input::Source;

pub const CLSID_KAKAVIEW_THUMB: GUID = GUID::from_u128(0xd22d8b07_064f_463a_b34d_d2e60cab1132);


static LIVE_OBJECTS: AtomicI32 = AtomicI32::new(0);
static LOCK_COUNT: AtomicI32 = AtomicI32::new(0);

struct LiveGuard;

impl LiveGuard {
    fn new() -> Self {
        LIVE_OBJECTS.fetch_add(1, Ordering::SeqCst);
        Self
    }
}

impl Drop for LiveGuard {
    fn drop(&mut self) {
        LIVE_OBJECTS.fetch_sub(1, Ordering::SeqCst);
    }
}

enum InitializedSource {
    File(PathBuf),
    Stream(IStream),
}

#[windows::core::implement(
    IThumbnailProvider,
    IInitializeWithStream,
    IInitializeWithFile,
    IInitializeWithItem
)]
struct ThumbProvider {
    source: Mutex<Option<InitializedSource>>,
    _live: LiveGuard,
}

impl ThumbProvider {
    fn new() -> Self {
        Self {
            source: Mutex::new(None),
            _live: LiveGuard::new(),
        }
    }

    fn set_source(&self, source: InitializedSource) {
        if let Ok(mut slot) = self.source.lock() {
            *slot = Some(source);
        }
    }

    fn thumbnail_inner(&self, cx: u32) -> Option<(RgbaImage, bool)> {
        let guard = self.source.lock().ok()?;
        let source = guard.as_ref()?;
        let edge = cx.clamp(16, 1024);
        match source {
            InitializedSource::File(path) => thumbnail_file(path, &Source::Path(path.clone()), edge),
            InitializedSource::Stream(stream) => thumbnail_stream(stream, edge),
        }
    }
}

fn thumbnail_file(path: &std::path::Path, source: &Source, edge: u32) -> Option<(RgbaImage, bool)> {
    let ext = path
        .extension()
        .map(|s| s.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    let label = badge::badge_text_for_path(path);
    let scaled = |img: RgbaImage| {
        let mut img = psd::fit_thumbnail(&img, edge);
        if let Some(label) = label {
            badge::apply_badge(&mut img, label);
        }
        let a = has_alpha(&img);
        (img, a)
    };
    match ext.as_str() {
        "psd" | "psb" => psd::thumbnail(source).map(scaled),
        "pdf" => pdf::page1_thumbnail(source, edge).ok().map(scaled),
        "ai" => thumbnail_ai(source, edge).map(scaled),
        "eps" => eps::thumbnail(source, edge).map(scaled),
        "svg" => svg::thumbnail(source, edge).map(scaled),
        "tif" | "tiff" => tiff::tiff_thumbnail(source, edge).map(scaled),
        _ => None,
    }
}

fn thumbnail_ai(source: &Source, edge: u32) -> Option<RgbaImage> {
    let reader = source.open_reader()?;
    if let Some(img) = ai::embedded_thumbnail(&reader) {
        return Some(psd::fit_thumbnail(&img, edge));
    }
    let head = reader.read_slice(0, reader.len().min(4096))?;
    if head.windows(5).take(1024).any(|w| w == b"%PDF-") {
        return pdf::page1_thumbnail(source, edge).ok();
    }
    if looks_like_postscript(&head) {
        return eps::thumbnail(source, edge);
    }
    None
}

fn looks_like_postscript(head: &[u8]) -> bool {
    let trimmed = trim_bom_and_space(head);
    trimmed.starts_with(b"%!PS") || trimmed.starts_with(b"%!EPS")
}

fn trim_bom_and_space(mut bytes: &[u8]) -> &[u8] {
    if bytes.starts_with(&[0xEF, 0xBB, 0xBF]) {
        bytes = &bytes[3..];
    }
    while let Some((first, rest)) = bytes.split_first()
        && first.is_ascii_whitespace()
    {
        bytes = rest;
    }
    bytes
}

fn stream_name_ext(stream: &IStream) -> Option<String> {
    unsafe {
        let mut stat: STATSTG = std::mem::zeroed();
        stream.Stat(&mut stat, STATFLAG_DEFAULT).ok()?;
        let pwcs = stat.pwcsName;
        let name = if pwcs.is_null() {
            None
        } else {
            pwcs.to_string().ok()
        };
        if !pwcs.is_null() {
            CoTaskMemFree(Some(pwcs.0.cast()));
        }
        let name = name?;
        let path = std::path::Path::new(&name);
        path.extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase())
            .filter(|e| !e.is_empty())
    }
}

fn contains_ci(haystack: &[u8], needle: &[u8]) -> bool {
    haystack
        .windows(needle.len())
        .any(|w| w.eq_ignore_ascii_case(needle))
}

fn stream_badge_label(
    stream: &IStream,
    reader: &input::Reader,
    head: &[u8],
) -> Option<&'static str> {
    if let Some(ext) = stream_name_ext(stream)
        && let Some(label) = badge::badge_text_for_ext(&ext)
    {
        return Some(label);
    }
    if head.starts_with(b"8BPS") {
        let version = head.get(4..6).unwrap_or(&[0, 1]);
        return if version == [0, 2] { Some("PSB") } else { Some("PSD") };
    }
    if head.windows(5).take(1024).any(|w| w == b"%PDF-") {
        let head_window = reader.read_slice(0, reader.len().min(64 * 1024)).unwrap_or_default();
        let tail_offset = reader.len().saturating_sub(64 * 1024);
        let tail_window = reader
            .read_slice(tail_offset, reader.len() - tail_offset)
            .unwrap_or_default();
        let is_ai = contains_ci(&head_window, b"illustrator") || contains_ci(&tail_window, b"illustrator");
        return if is_ai { Some("AI") } else { Some("PDF") };
    }
    if head.starts_with(b"II*\x00") || head.starts_with(b"MM\x00*") {
        return Some("TIFF");
    }
    if looks_like_postscript(head) {
        return if contains_ci(head, b"illustrator") { Some("AI") } else { Some("EPS") };
    }
    if looks_like_svg(head) {
        return Some("SVG");
    }
    None
}

fn thumbnail_stream(stream: &IStream, edge: u32) -> Option<(RgbaImage, bool)> {
    let source = Source::Stream(stream.clone());
    let reader = input::Reader::from_stream(stream)?;
    let head = reader.read_slice(0, reader.len().min(4096))?;
    let label = stream_badge_label(stream, &reader, &head);
    let scaled = move |img: RgbaImage| {
        let mut img = psd::fit_thumbnail(&img, edge);
        if let Some(label) = label {
            badge::apply_badge(&mut img, label);
        }
        let a = has_alpha(&img);
        (img, a)
    };
    if head.starts_with(b"8BPS") {
        return psd::thumbnail(&source).map(scaled);
    }
    if head.windows(5).take(1024).any(|w| w == b"%PDF-") {
        if let Some(img) = thumbnail_ai(&source, edge) {
            return Some(scaled(img));
        }
        return pdf::page1_thumbnail(&source, edge).ok().map(scaled);
    }
    if let Some(img) = ai::embedded_thumbnail(&reader) {
        return Some(scaled(img));
    }
    if head.starts_with(b"II*\x00") || head.starts_with(b"MM\x00*") {
        return tiff::tiff_thumbnail(&source, edge).map(scaled);
    }
    if looks_like_postscript(&head) {
        return eps::thumbnail(&source, edge).map(scaled);
    }
    if looks_like_svg(&head) {
        return svg::thumbnail(&source, edge).map(scaled);
    }
    None
}

fn looks_like_svg(head: &[u8]) -> bool {
    let text = String::from_utf8_lossy(head);
    let lower = text.trim_start_matches('\u{feff}').trim_start().to_ascii_lowercase();
    lower.starts_with("<svg") || lower.starts_with("<?xml") || lower.contains("<svg")
}

fn has_alpha(img: &RgbaImage) -> bool {
    img.pixels().any(|p| p.0[3] < 255)
}

impl IThumbnailProvider_Impl for ThumbProvider_Impl {
    fn GetThumbnail(
        &self,
        cx: u32,
        phbmp: *mut HBITMAP,
        pdwalpha: *mut WTS_ALPHATYPE,
    ) -> windows_core::Result<()> {
        if phbmp.is_null() || pdwalpha.is_null() {
            return Err(windows_core::Error::from_hresult(E_POINTER));
        }
        unsafe {
            *phbmp = HBITMAP::default();
            *pdwalpha = windows::Win32::UI::Shell::WTSAT_UNKNOWN;
        }
        let result = catch_unwind(AssertUnwindSafe(|| self.thumbnail_inner(cx)));
        let Some((rgba, has_alpha)) = result.ok().flatten() else {
            return Err(windows_core::Error::from_hresult(E_FAIL));
        };
        let alpha_type = if has_alpha { WTSAT_ARGB } else { WTSAT_RGB };
        match rgba_to_hbitmap(&rgba, has_alpha) {
            Some(hbmp) => {
                unsafe {
                    *phbmp = hbmp;
                    *pdwalpha = alpha_type;
                }
                Ok(())
            }
            None => Err(windows_core::Error::from_hresult(E_FAIL)),
        }
    }
}

impl IInitializeWithStream_Impl for ThumbProvider_Impl {
    fn Initialize(&self, pstream: Ref<IStream>, _grfmode: u32) -> windows_core::Result<()> {
        let Some(stream) = pstream.cloned() else {
            return Err(windows_core::Error::from_hresult(E_POINTER));
        };
        self.set_source(InitializedSource::Stream(stream));
        Ok(())
    }
}

impl IInitializeWithFile_Impl for ThumbProvider_Impl {
    fn Initialize(&self, pszfilepath: &PCWSTR, _grfmode: u32) -> windows_core::Result<()> {
        if pszfilepath.is_null() {
            return Err(windows_core::Error::from_hresult(E_POINTER));
        }
        let s = unsafe { pszfilepath.to_string() }
            .map_err(|_| windows_core::Error::from_hresult(E_FAIL))?;
        self.set_source(InitializedSource::File(PathBuf::from(s)));
        Ok(())
    }
}

impl IInitializeWithItem_Impl for ThumbProvider_Impl {
    fn Initialize(
        &self,
        psi: Ref<windows::Win32::UI::Shell::IShellItem>,
        _grfmode: u32,
    ) -> windows_core::Result<()> {
        let Some(item) = psi.as_ref() else {
            return Err(windows_core::Error::from_hresult(E_POINTER));
        };
        unsafe {
            let pwstr = item
                .GetDisplayName(SIGDN_FILESYSPATH)
                .map_err(|_| windows_core::Error::from_hresult(E_FAIL))?;
            let s = pwstr
                .to_string()
                .map_err(|_| windows_core::Error::from_hresult(E_FAIL))?;
            windows::Win32::System::Com::CoTaskMemFree(Some(pwstr.0.cast()));
            self.set_source(InitializedSource::File(PathBuf::from(s)));
        }
        Ok(())
    }
}

fn rgba_to_hbitmap(img: &RgbaImage, premultiply: bool) -> Option<HBITMAP> {
    let (w, h) = img.dimensions();
    if w == 0 || h == 0 || w > 4096 || h > 4096 {
        return None;
    }
    unsafe {
        let mut bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w as i32,
                biHeight: -(h as i32),
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            bmiColors: [Default::default()],
        };
        let mut bits: *mut std::ffi::c_void = std::ptr::null_mut();
        let hbmp = CreateDIBSection(
            None,
            &mut bmi,
            DIB_RGB_COLORS,
            &mut bits,
            None,
            0,
        )
        .ok()?;
        if bits.is_null() {
            let _ = DeleteObject(HGDIOBJ(hbmp.0));
            return None;
        }
        let dst = std::slice::from_raw_parts_mut(bits.cast::<u8>(), (w * h * 4) as usize);
        for (i, px) in img.pixels().enumerate() {
            let [r, g, b, a] = px.0;
            let (rr, gg, bb) = if premultiply {
                (
                    ((u32::from(r) * u32::from(a) + 127) / 255) as u8,
                    ((u32::from(g) * u32::from(a) + 127) / 255) as u8,
                    ((u32::from(b) * u32::from(a) + 127) / 255) as u8,
                )
            } else {
                (r, g, b)
            };
            dst[i * 4] = bb;
            dst[i * 4 + 1] = gg;
            dst[i * 4 + 2] = rr;
            dst[i * 4 + 3] = if premultiply { a } else { 255 };
        }
        Some(hbmp)
    }
}

#[windows::core::implement(IClassFactory)]
struct ThumbClassFactory;

impl IClassFactory_Impl for ThumbClassFactory_Impl {
    fn CreateInstance(
        &self,
        punkouter: Ref<IUnknown>,
        riid: *const GUID,
        ppvobject: *mut *mut std::ffi::c_void,
    ) -> windows_core::Result<()> {
        if ppvobject.is_null() || riid.is_null() {
            return Err(windows_core::Error::from_hresult(E_POINTER));
        }
        unsafe { *ppvobject = std::ptr::null_mut() };
        if !punkouter.is_null() {
            return Err(windows_core::Error::from_hresult(CLASS_E_NOAGGREGATION));
        }
        let obj: IThumbnailProvider = ThumbProvider::new().into();
        let hr = unsafe { obj.query(riid, ppvobject) };
        if hr.is_ok() {
            Ok(())
        } else {
            Err(windows_core::Error::from_hresult(hr))
        }
    }

    fn LockServer(&self, flock: BOOL) -> windows_core::Result<()> {
        if flock.as_bool() {
            LOCK_COUNT.fetch_add(1, Ordering::SeqCst);
        } else {
            LOCK_COUNT.fetch_sub(1, Ordering::SeqCst);
        }
        Ok(())
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn DllGetClassObject(
    rclsid: *const GUID,
    riid: *const GUID,
    ppv: *mut *mut std::ffi::c_void,
) -> windows_core::HRESULT {
    if ppv.is_null() || rclsid.is_null() || riid.is_null() {
        return E_POINTER;
    }
    unsafe { *ppv = std::ptr::null_mut() };
    let result = catch_unwind(AssertUnwindSafe(|| unsafe {
        if *rclsid != CLSID_KAKAVIEW_THUMB {
            return CLASS_E_CLASSNOTAVAILABLE;
        }
        if *riid != IClassFactory::IID && *riid != IUnknown::IID {
            return E_NOINTERFACE;
        }
        let factory: IClassFactory = ThumbClassFactory.into();
        factory.query(riid, ppv)
    }));
    result.unwrap_or(E_FAIL)
}

#[unsafe(no_mangle)]
pub extern "system" fn DllCanUnloadNow() -> windows_core::HRESULT {
    if LIVE_OBJECTS.load(Ordering::SeqCst) == 0 && LOCK_COUNT.load(Ordering::SeqCst) <= 0 {
        S_OK
    } else {
        S_FALSE
    }
}

#[cfg(test)]
mod tests;
