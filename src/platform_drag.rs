//! Windows outbound OLE drag-and-drop. The file is the original, pixel formats describe the view.
use super::{DragPixelSource, DragSpec, build_dib_v5, build_dib_white, build_pdf_smask};
use image::{ImageEncoder, RgbaImage};
use std::cell::{OnceCell, RefCell};
use std::mem::{ManuallyDrop, size_of};
use std::os::windows::ffi::OsStrExt;
use std::path::Path;
use std::ptr;
use std::sync::{Arc, OnceLock};
use windows::Win32::Foundation::{
    COLORREF, DATA_S_SAMEFORMATETC, DRAGDROP_S_CANCEL, DRAGDROP_S_DROP,
    DRAGDROP_S_USEDEFAULTCURSORS, DV_E_DVASPECT, DV_E_FORMATETC, DV_E_LINDEX, DV_E_TYMED,
    E_NOTIMPL, E_OUTOFMEMORY, GlobalFree, HGLOBAL, OLE_E_ADVISENOTSUPPORTED, POINT, S_OK, SIZE,
};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateDIBSection, DIB_RGB_COLORS, DeleteObject, HGDIOBJ,
};
use windows::Win32::System::Com::StructuredStorage::CreateStreamOnHGlobal;
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, CoCreateInstance, DATADIR_GET, DVASPECT_CONTENT, FORMATETC, IAdviseSink,
    IDataObject, IDataObject_Impl, IEnumFORMATETC, IEnumSTATDATA, STGMEDIUM, STGMEDIUM_0,
    TYMED_HGLOBAL, TYMED_ISTREAM,
};
use windows::Win32::System::DataExchange::RegisterClipboardFormatW;
use windows::Win32::System::Memory::{
    GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock,
};
use windows::Win32::System::Ole::{
    CF_DIB, CF_DIBV5, CF_HDROP, DROPEFFECT, DROPEFFECT_COPY, DROPEFFECT_NONE, DoDragDrop,
    IDropSource, IDropSource_Impl, OleInitialize, OleUninitialize,
};
use windows::Win32::System::SystemServices::{MK_LBUTTON, MODIFIERKEYS_FLAGS};
use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_LBUTTON};
use windows::Win32::UI::Shell::{
    CFSTR_PREFERREDDROPEFFECT, CLSID_DragDropHelper, DROPFILES, IDragSourceHelper,
    SHCreateStdEnumFmtEtc, SHDRAGIMAGE,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GA_ROOT, GetAncestor, GetClassNameW, GetCursorPos, WindowFromPoint,
};
use windows::core::{BOOL, Error, HRESULT, PCWSTR, Ref, Result, implement, w};

const GLOBAL: u32 = TYMED_HGLOBAL.0 as u32;
const STREAM: u32 = TYMED_ISTREAM.0 as u32;
const MAX_PIXEL_EDGE: u32 = 8192;

struct OleGuard;

impl OleGuard {
    fn new() -> Result<Self> {
        // Winit also initializes OLE on the UI thread. S_FALSE is a successful nested init.
        unsafe { OleInitialize(None)? };
        Ok(Self)
    }
}

impl Drop for OleGuard {
    fn drop(&mut self) {
        unsafe { OleUninitialize() };
    }
}

fn clipboard_format(name: PCWSTR) -> u16 {
    unsafe { RegisterClipboardFormatW(name) as u16 }
}

fn format_etc(format: u16, medium: u32) -> FORMATETC {
    FORMATETC {
        cfFormat: format,
        dwAspect: DVASPECT_CONTENT.0,
        lindex: -1,
        tymed: medium,
        ..Default::default()
    }
}

fn dropfiles(path: &Path) -> Vec<u8> {
    let mut bytes = (size_of::<DROPFILES>() as u32).to_le_bytes().to_vec();
    bytes.extend_from_slice(&0i32.to_le_bytes()); // pt.x
    bytes.extend_from_slice(&0i32.to_le_bytes()); // pt.y
    bytes.extend_from_slice(&0i32.to_le_bytes()); // fNC
    bytes.extend_from_slice(&1i32.to_le_bytes()); // fWide
    for ch in path.as_os_str().encode_wide().chain([0, 0]) {
        bytes.extend_from_slice(&ch.to_le_bytes());
    }
    bytes
}

fn global_block(bytes: &[u8]) -> Result<HGLOBAL> {
    let block = unsafe { GlobalAlloc(GMEM_MOVEABLE, bytes.len().max(1))? };
    let dest = unsafe { GlobalLock(block) }.cast::<u8>();
    if dest.is_null() {
        let _ = unsafe { GlobalFree(Some(block)) };
        return Err(Error::from_hresult(E_OUTOFMEMORY));
    }
    unsafe {
        ptr::copy_nonoverlapping(bytes.as_ptr(), dest, bytes.len());
        let _ = GlobalUnlock(block);
    }
    Ok(block)
}

fn storage_medium(bytes: &[u8], allowed: u32) -> Result<STGMEDIUM> {
    let block = global_block(bytes)?;
    if allowed & GLOBAL != 0 {
        return Ok(STGMEDIUM {
            tymed: GLOBAL,
            u: STGMEDIUM_0 { hGlobal: block },
            pUnkForRelease: ManuallyDrop::new(None),
        });
    }
    // On success the stream owns the HGLOBAL and frees it when released.
    match unsafe { CreateStreamOnHGlobal(block, true) } {
        Ok(stream) => Ok(STGMEDIUM {
            tymed: STREAM,
            u: STGMEDIUM_0 {
                pstm: ManuallyDrop::new(Some(stream)),
            },
            pUnkForRelease: ManuallyDrop::new(None),
        }),
        Err(error) => {
            let _ = unsafe { GlobalFree(Some(block)) };
            Err(error)
        }
    }
}

fn duplicate_global(source: HGLOBAL) -> Result<HGLOBAL> {
    let size = unsafe { GlobalSize(source) };
    let copy = unsafe { GlobalAlloc(GMEM_MOVEABLE, size.max(1))? };
    let source_ptr = unsafe { GlobalLock(source) }.cast::<u8>();
    let copy_ptr = unsafe { GlobalLock(copy) }.cast::<u8>();
    if source_ptr.is_null() || copy_ptr.is_null() {
        if !source_ptr.is_null() {
            let _ = unsafe { GlobalUnlock(source) };
        }
        if !copy_ptr.is_null() {
            let _ = unsafe { GlobalUnlock(copy) };
        }
        let _ = unsafe { GlobalFree(Some(copy)) };
        return Err(Error::from_hresult(E_OUTOFMEMORY));
    }
    unsafe {
        ptr::copy_nonoverlapping(source_ptr, copy_ptr, size);
        let _ = GlobalUnlock(source);
        let _ = GlobalUnlock(copy);
    }
    Ok(copy)
}

fn duplicate_medium(source: &STGMEDIUM) -> Result<STGMEDIUM> {
    match source.tymed {
        GLOBAL => Ok(STGMEDIUM {
            tymed: GLOBAL,
            u: STGMEDIUM_0 {
                hGlobal: duplicate_global(unsafe { source.u.hGlobal })?,
            },
            pUnkForRelease: ManuallyDrop::new(None),
        }),
        STREAM => {
            let stored_stream = unsafe { source.u.pstm.as_ref() };
            let stream = stored_stream
                .as_ref()
                .ok_or_else(|| Error::from_hresult(DV_E_TYMED))?;
            let stream = (*stream).clone();
            Ok(STGMEDIUM {
                tymed: STREAM,
                u: STGMEDIUM_0 {
                    pstm: ManuallyDrop::new(Some(stream)),
                },
                pUnkForRelease: ManuallyDrop::new(None),
            })
        }
        _ => Err(Error::from_hresult(DV_E_TYMED)),
    }
}

fn decode_drag_pixels(path: &Path, source: DragPixelSource) -> Option<Arc<RgbaImage>> {
    let original = crate::decode::decode_for_clipboard(path, source.page, source.layer)
        .ok()?
        .rgba;
    let longest = original.width().max(original.height());
    let rotation = source.angle.rem_euclid(360);
    let needs_transform = rotation != 0 || source.flip_h || source.flip_v;
    if longest <= MAX_PIXEL_EDGE && !needs_transform {
        return Some(original);
    }
    let resized = if longest > MAX_PIXEL_EDGE {
        image::imageops::resize(
            original.as_ref(),
            ((u64::from(original.width()) * u64::from(MAX_PIXEL_EDGE)) / u64::from(longest)).max(1) as u32,
            ((u64::from(original.height()) * u64::from(MAX_PIXEL_EDGE)) / u64::from(longest)).max(1) as u32,
            image::imageops::FilterType::Lanczos3,
        )
    } else {
        (*original).clone()
    };
    let pixels = crate::state::transform_image(&resized, source.angle, source.flip_h, source.flip_v);
    Some(Arc::new(pixels))
}

fn scaled_thumbnail(src: &RgbaImage, max_edge: u32) -> RgbaImage {
    let longest = src.width().max(src.height());
    if longest <= max_edge {
        return src.clone();
    }
    let scaled = |px| ((u64::from(px) * u64::from(max_edge)) / u64::from(longest)).max(1) as u32;
    image::imageops::thumbnail(src, scaled(src.width()), scaled(src.height()))
}

fn cursor_is_file_surface() -> bool {
    let mut cursor = POINT::default();
    if unsafe { GetCursorPos(&mut cursor) }.is_err() {
        return false;
    }
    let window = unsafe { WindowFromPoint(cursor) };
    if window.is_invalid() {
        return false;
    }
    let root = unsafe { GetAncestor(window, GA_ROOT) };
    let mut class_name = [0u16; 128];
    let length = unsafe { GetClassNameW(root, &mut class_name) };
    if length <= 0 {
        return false;
    }
    matches!(
        String::from_utf16_lossy(&class_name[..length as usize]).as_str(),
        "CabinetWClass" | "ExploreWClass" | "Progman" | "WorkerW"
    )
}

#[implement(IDataObject)]
struct ImageDataObject {
    spec: DragSpec,
    dropfiles: Vec<u8>,
    pixels: OnceCell<Option<Arc<RgbaImage>>>,
    private_data: RefCell<Vec<(FORMATETC, STGMEDIUM)>>,
    png: u16,
    pdf: u16,
    preferred_effect: u16,
}

impl ImageDataObject {
    fn new(spec: DragSpec) -> Self {
        let png = clipboard_format(w!("PNG"));
        let pdf = clipboard_format(w!("Portable Document Format"));
        let preferred_effect = clipboard_format(CFSTR_PREFERREDDROPEFFECT);
        Self {
            dropfiles: dropfiles(&spec.path),
            spec,
            pixels: OnceCell::new(),
            private_data: RefCell::new(Vec::new()),
            png,
            pdf,
            preferred_effect,
        }
    }

    /// Return the formats exposed by this object for the whole drag lifetime.
    ///
    /// A data object must not make a format disappear after a target has
    /// enumerated it.  Explorer and third-party file managers often ask for
    /// `CF_HDROP` before they call `QueryGetData`, while image editors tend to
    /// enumerate the pixel formats first.  Keeping one format set makes both
    /// paths interoperable.  `prefer_files` only changes the order in the
    /// enumeration, which is a hint for consumers that use the first match.
    fn formats_for_target(&self, prefer_files: bool) -> Vec<FORMATETC> {
        let mut formats = Vec::with_capacity(6);
        if prefer_files {
            formats.push(format_etc(CF_HDROP.0, GLOBAL));
        }
        if self.preferred_effect != 0 {
            formats.push(format_etc(self.preferred_effect, GLOBAL));
        }
        if self.spec.pixels.is_some() || self.spec.pixel_source.is_some() {
            if self.png != 0 {
                formats.push(format_etc(self.png, GLOBAL | STREAM));
            }
            formats.push(format_etc(CF_DIBV5.0, GLOBAL));
            formats.push(format_etc(CF_DIB.0, GLOBAL));
            // PDF is a compatibility fallback for editors that preserve
            // transparency through a PDF drop, so keep it after the native
            // bitmap formats instead of letting it become the default.
            if self.pdf != 0 {
                formats.push(format_etc(self.pdf, GLOBAL));
            }
        }
        if !prefer_files {
            formats.push(format_etc(CF_HDROP.0, GLOBAL));
        }
        formats
    }

    fn pixel_data(&self) -> Result<&RgbaImage> {
        self.pixels
            .get_or_init(|| {
                let cached = self.spec.pixels.as_ref();
                let needs_full_decode = cached
                    .map(|img| img.width().max(img.height()) < MAX_PIXEL_EDGE)
                    .unwrap_or(true);
                if needs_full_decode {
                    if let Some(pixels) =
                        self.spec.pixel_source.and_then(|src| decode_drag_pixels(&self.spec.path, src))
                    {
                        return Some(pixels);
                    }
                }
                self.spec.pixels.clone()
            })
            .as_deref()
            .ok_or_else(|| Error::from_hresult(DV_E_FORMATETC))
    }

    fn supported_medium(&self, request: &FORMATETC) -> Result<u32> {
        // QueryGetData can be called after the pointer has crossed another
        // window.  Membership must therefore be independent of cursor state.
        self.supported_medium_for(request, false)
    }

    fn supported_medium_for(&self, request: &FORMATETC, file_surface: bool) -> Result<u32> {
        if request.dwAspect != DVASPECT_CONTENT.0 {
            return Err(Error::from_hresult(DV_E_DVASPECT));
        }
        if request.lindex != -1 {
            return Err(Error::from_hresult(DV_E_LINDEX));
        }
        let formats = self.formats_for_target(file_surface);
        let format = formats.iter().find(|f| f.cfFormat == request.cfFormat);
        let private_tymed = self
            .private_data
            .borrow()
            .iter()
            .find(|(f, _)| f.cfFormat == request.cfFormat)
            .map(|(f, _)| f.tymed);
        let advertised_tymed = format
            .map(|format| format.tymed)
            .or(private_tymed)
            .ok_or_else(|| Error::from_hresult(DV_E_FORMATETC))?;
        let allowed = request.tymed & advertised_tymed;
        if allowed == 0 {
            return Err(Error::from_hresult(DV_E_TYMED));
        }
        Ok(allowed)
    }

    fn duplicate_private_medium(&self, request: &FORMATETC) -> Result<STGMEDIUM> {
        let private_data = self.private_data.borrow();
        let Some((_, medium)) = private_data
            .iter()
            .find(|(format, _)| format.cfFormat == request.cfFormat)
        else {
            return Err(Error::from_hresult(DV_E_FORMATETC));
        };
        duplicate_medium(medium)
    }

    fn all_formats(&self, prefer_files: bool) -> Vec<FORMATETC> {
        let mut formats = self.formats_for_target(prefer_files);
        formats.extend(self.private_data.borrow().iter().map(|(format, _)| *format));
        formats
    }

    fn encode_png(&self) -> Result<Vec<u8>> {
        let pixels = self.pixel_data()?;
        let mut encoded = Vec::new();
        image::codecs::png::PngEncoder::new(&mut encoded)
            .write_image(
                pixels.as_raw(),
                pixels.width(),
                pixels.height(),
                image::ExtendedColorType::Rgba8,
            )
            .map_err(|_| Error::from_hresult(DV_E_FORMATETC))?;
        Ok(encoded)
    }
}

impl Drop for ImageDataObject {
    fn drop(&mut self) {
        for (_, mut medium) in self.private_data.get_mut().drain(..) {
            unsafe { windows::Win32::System::Ole::ReleaseStgMedium(&mut medium) };
        }
    }
}

impl IDataObject_Impl for ImageDataObject_Impl {
    fn GetData(&self, format: *const FORMATETC) -> Result<STGMEDIUM> {
        let request =
            unsafe { format.as_ref() }.ok_or_else(|| Error::from_hresult(DV_E_FORMATETC))?;
        let is_private = self
            .private_data
            .borrow()
            .iter()
            .any(|(stored, _)| stored.cfFormat == request.cfFormat);
        if is_private {
            let _ = self.supported_medium(request)?;
            return self.duplicate_private_medium(request);
        }
        let allowed = self.supported_medium(request)?;
        let format = request.cfFormat;
        if format == CF_HDROP.0 {
            return storage_medium(&self.dropfiles, allowed);
        }
        if format == self.preferred_effect {
            return storage_medium(&DROPEFFECT_COPY.0.to_le_bytes(), allowed);
        }
        let encoded = if format == self.png {
            self.encode_png()?
        } else if format == self.pdf {
            build_pdf_smask(self.pixel_data()?)
        } else if format == CF_DIBV5.0 {
            build_dib_v5(self.pixel_data()?)
        } else {
            build_dib_white(self.pixel_data()?)
        };
        storage_medium(&encoded, allowed)
    }

    fn GetDataHere(&self, format: *const FORMATETC, medium: *mut STGMEDIUM) -> Result<()> {
        let request =
            unsafe { format.as_ref() }.ok_or_else(|| Error::from_hresult(DV_E_FORMATETC))?;
        let target = unsafe { medium.as_ref() }.ok_or_else(|| Error::from_hresult(DV_E_TYMED))?;
        if request.cfFormat != self.png
            || self.supported_medium(request)? & STREAM == 0
            || target.tymed != STREAM
        {
            return Err(Error::from_hresult(DV_E_TYMED));
        }
        let stream =
            unsafe { target.u.pstm.as_ref() }.ok_or_else(|| Error::from_hresult(DV_E_TYMED))?;
        let bytes = self.encode_png()?;
        let len = bytes.len() as u32;
        let mut written = 0;
        unsafe { stream.Write(bytes.as_ptr().cast(), len, Some(&mut written)) }.ok()?;
        if written != len {
            return Err(Error::from_hresult(
                windows::Win32::Foundation::STG_E_MEDIUMFULL,
            ));
        }
        Ok(())
    }

    fn QueryGetData(&self, format: *const FORMATETC) -> HRESULT {
        match unsafe { format.as_ref() } {
            Some(request) => self
                .supported_medium(request)
                .map_or_else(|err| err.code(), |_| S_OK),
            None => DV_E_FORMATETC,
        }
    }

    fn GetCanonicalFormatEtc(&self, input: *const FORMATETC, output: *mut FORMATETC) -> HRESULT {
        let (Some(input), Some(output)) = (unsafe { input.as_ref() }, unsafe { output.as_mut() })
        else {
            return DV_E_FORMATETC;
        };
        *output = *input;
        output.ptd = ptr::null_mut();
        DATA_S_SAMEFORMATETC
    }

    fn SetData(
        &self,
        format: *const FORMATETC,
        medium: *const STGMEDIUM,
        release: BOOL,
    ) -> Result<()> {
        let format =
            unsafe { format.as_ref() }.ok_or_else(|| Error::from_hresult(DV_E_FORMATETC))?;
        let medium = unsafe { medium.as_ref() }.ok_or_else(|| Error::from_hresult(DV_E_TYMED))?;
        let stored = if release.as_bool() {
            unsafe { ptr::read(medium) }
        } else {
            duplicate_medium(medium)?
        };
        let mut private_data = self.private_data.borrow_mut();
        if let Some((_, previous)) = private_data
            .iter_mut()
            .find(|(existing, _)| existing.cfFormat == format.cfFormat)
        {
            unsafe { windows::Win32::System::Ole::ReleaseStgMedium(previous) };
            *previous = stored;
        } else {
            private_data.push((*format, stored));
        }
        Ok(())
    }

    fn EnumFormatEtc(&self, direction: u32) -> Result<IEnumFORMATETC> {
        if direction == DATADIR_GET.0 as u32 {
            unsafe { SHCreateStdEnumFmtEtc(&self.all_formats(cursor_is_file_surface())) }
        } else {
            Err(Error::from_hresult(E_NOTIMPL))
        }
    }

    fn DAdvise(
        &self,
        _format: *const FORMATETC,
        _flags: u32,
        _sink: Ref<IAdviseSink>,
    ) -> Result<u32> {
        Err(Error::from_hresult(OLE_E_ADVISENOTSUPPORTED))
    }

    fn DUnadvise(&self, _connection: u32) -> Result<()> {
        Err(Error::from_hresult(OLE_E_ADVISENOTSUPPORTED))
    }

    fn EnumDAdvise(&self) -> Result<IEnumSTATDATA> {
        Err(Error::from_hresult(OLE_E_ADVISENOTSUPPORTED))
    }
}

#[implement(IDropSource)]
struct ImageDropSource;

impl IDropSource_Impl for ImageDropSource_Impl {
    fn QueryContinueDrag(&self, escape_pressed: BOOL, key_state: MODIFIERKEYS_FLAGS) -> HRESULT {
        if escape_pressed.as_bool() {
            DRAGDROP_S_CANCEL
        } else if key_state.0 & MK_LBUTTON.0 == 0 {
            DRAGDROP_S_DROP
        } else {
            S_OK
        }
    }

    fn GiveFeedback(&self, _effect: DROPEFFECT) -> HRESULT {
        DRAGDROP_S_USEDEFAULTCURSORS
    }
}

fn data_object(spec: DragSpec) -> IDataObject {
    ImageDataObject::new(spec).into()
}

fn attach_drag_image(data: &IDataObject, preview: Option<&RgbaImage>) {
    static ICON: OnceLock<Option<RgbaImage>> = OnceLock::new();
    let icon = || {
        ICON.get_or_init(|| {
            let icon = image::load_from_memory_with_format(
                include_bytes!("../assets/kakaview-logo.png"),
                image::ImageFormat::Png,
            )
            .ok()?
            .into_rgba8();
            Some(scaled_thumbnail(&icon, 56))
        })
        .as_ref()
    };
    let source = if let Some(preview) = preview {
        scaled_thumbnail(preview, 156)
    } else if let Some(icon) = icon() {
        icon.clone()
    } else {
        return;
    };
    let Ok(helper) = (unsafe {
        CoCreateInstance::<_, IDragSourceHelper>(&CLSID_DragDropHelper, None, CLSCTX_INPROC_SERVER)
    }) else {
        return;
    };
    let (width, height) = (source.width() as i32, source.height() as i32);
    let info = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: width,
            biHeight: -height,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut bits = ptr::null_mut();
    let Ok(bitmap) = (unsafe { CreateDIBSection(None, &info, DIB_RGB_COLORS, &mut bits, None, 0) })
    else {
        return;
    };
    if !bits.is_null() {
        let dest = unsafe { std::slice::from_raw_parts_mut(bits.cast::<u8>(), source.len()) };
        for (dest, rgba) in dest.chunks_exact_mut(4).zip(source.pixels()) {
            // InitializeFromBitmap premultiplies alpha itself.
            dest.copy_from_slice(&[rgba[2], rgba[1], rgba[0], rgba[3]]);
        }
        let image = SHDRAGIMAGE {
            sizeDragImage: SIZE {
                cx: width,
                cy: height,
            },
            ptOffset: POINT { x: 0, y: 0 },
            hbmpDragImage: bitmap,
            crColorKey: COLORREF(u32::MAX),
        };
        let _ = unsafe { helper.InitializeFromBitmap(&image, data) };
    }
    let _ = unsafe { DeleteObject(HGDIOBJ(bitmap.0)) };
}

pub(super) fn run(spec: DragSpec) -> std::result::Result<bool, String> {
    let _ole = OleGuard::new().map_err(|err| format!("无法启动 Windows 拖放服务：{err}"))?;
    let preview = spec.preview.clone().or_else(|| spec.pixels.clone());
    let data = data_object(spec);
    attach_drag_image(&data, preview.as_deref());
    // The mouse may have been released while Explorer parsed the path.
    if unsafe { GetAsyncKeyState(i32::from(VK_LBUTTON.0)) } >= 0 {
        return Ok(false);
    }
    let source: IDropSource = ImageDropSource.into();
    let mut effect = DROPEFFECT_NONE;
    let result = unsafe { DoDragDrop(&data, &source, DROPEFFECT_COPY, &mut effect) };
    if result == DRAGDROP_S_DROP {
        Ok(effect.0 & DROPEFFECT_COPY.0 != 0)
    } else if result == DRAGDROP_S_CANCEL {
        Ok(false)
    } else {
        Err(format!("拖放未完成：{result:?}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;
    use windows::Win32::System::Ole::ReleaseStgMedium;
    use windows::core::ComObject;

    #[test]
    fn image_drag_exposes_shell_and_pixel_formats_lazily() {
        let _ole = OleGuard::new().unwrap();
        let path = std::path::absolute(Path::new("assets/sample-bamboo.jpg")).unwrap();
        let inner = ComObject::new(ImageDataObject::new(DragSpec {
            path: path.clone(),
            pixels: None,
            pixel_source: Some(DragPixelSource::default()),
            preview: None,
        }));
        let data: IDataObject = inner.to_interface();
        attach_drag_image(&data, None);

        let formats = inner.formats_for_target(true);
        let formats: Vec<u16> = formats.iter().map(|format| format.cfFormat).collect();
        assert!(formats.contains(&CF_HDROP.0));
        assert!(formats.contains(&inner.png));

        let bytes = dropfiles(&path);
        let mut wide = Vec::new();
        for pair in bytes[20..].chunks_exact(2) {
            let ch = u16::from_le_bytes([pair[0], pair[1]]);
            if ch == 0 {
                break;
            }
            wide.push(ch);
        }
        assert_eq!(Path::new(&OsString::from_wide(&wide)), path);
        assert!(
            inner
                .supported_medium_for(&format_etc(CF_HDROP.0, GLOBAL), true)
                .is_ok()
        );
        // CF_HDROP stays available outside Explorer as well.  This is needed
        // by third-party file managers that do not have a known window class.
        assert!(
            inner
                .supported_medium_for(&format_etc(CF_HDROP.0, GLOBAL), false)
                .is_ok()
        );
        let file_formats: Vec<u16> = inner
            .formats_for_target(true)
            .iter()
            .map(|format| format.cfFormat)
            .collect();
        let editor_formats: Vec<u16> = inner
            .formats_for_target(false)
            .iter()
            .map(|format| format.cfFormat)
            .collect();
        assert_eq!(
            file_formats
                .iter()
                .copied()
                .collect::<std::collections::BTreeSet<_>>(),
            editor_formats
                .iter()
                .copied()
                .collect::<std::collections::BTreeSet<_>>()
        );

        let mut preferred =
            unsafe { data.GetData(&format_etc(inner.preferred_effect, GLOBAL)) }.unwrap();
        let handle = unsafe { preferred.u.hGlobal };
        let effect = unsafe { GlobalLock(handle) }.cast::<u32>();
        assert!(!effect.is_null());
        assert_eq!(unsafe { effect.read_unaligned() }, DROPEFFECT_COPY.0);
        let _ = unsafe { GlobalUnlock(handle) };
        unsafe { ReleaseStgMedium(&mut preferred) };

        // The drag-image helper stores its private shell format through
        // SetData.  Retaining and returning it must work independently of
        // the cursor target and must not alter the lazy pixel state.
        let private_cf = clipboard_format(w!("KakaView Drag Test"));
        let private_format = format_etc(private_cf, GLOBAL);
        let private_medium = storage_medium(b"drag-image-private", GLOBAL).unwrap();
        unsafe { data.SetData(&private_format, &private_medium, true) }.unwrap();
        assert_eq!(unsafe { data.QueryGetData(&private_format) }, S_OK);
        let mut private_copy = unsafe { data.GetData(&private_format) }.unwrap();
        assert_eq!(private_copy.tymed, GLOBAL);
        let copied_handle = unsafe { private_copy.u.hGlobal };
        let copied_ptr = unsafe { GlobalLock(copied_handle) }.cast::<u8>();
        assert!(!copied_ptr.is_null());
        let copied = unsafe { std::slice::from_raw_parts(copied_ptr, b"drag-image-private".len()) };
        assert_eq!(copied, b"drag-image-private");
        let _ = unsafe { GlobalUnlock(copied_handle) };
        unsafe { ReleaseStgMedium(&mut private_copy) };
        assert!(inner.pixels.get().is_none());

        // A file target may ask for the shell format even when the cursor
        // classifier cannot identify its window class.  Serving it must not
        // force the lazy pixel decode.
        let mut hdrop = unsafe { data.GetData(&format_etc(CF_HDROP.0, GLOBAL)) }.unwrap();
        assert_eq!(hdrop.tymed, GLOBAL);
        unsafe { ReleaseStgMedium(&mut hdrop) };
        assert!(inner.pixels.get().is_none());

        let png_format = format_etc(inner.png, STREAM);
        assert_eq!(unsafe { data.QueryGetData(&png_format) }, S_OK);
        assert!(inner.pixels.get().is_none());
        let mut png = unsafe { data.GetData(&png_format) }.unwrap();
        assert_eq!(png.tymed, STREAM);
        unsafe { ReleaseStgMedium(&mut png) };
        assert!(inner.pixels.get().unwrap().is_some());
    }

    #[test]
    fn thin_preview_has_nonzero_dimensions() {
        let image = RgbaImage::new(1, 2000);
        assert_eq!(scaled_thumbnail(&image, 156).dimensions(), (1, 156));
    }
}
