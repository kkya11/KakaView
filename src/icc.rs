//! 嵌入 ICC profile 到 sRGB 的色彩管理转换（优先 mscms 原地转换，失败回退 WIC；失败时原样保留像素）。
use std::cell::RefCell;
use std::collections::HashMap;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use image::{ImageDecoder, RgbaImage};
use windows::Win32::Foundation::{GENERIC_READ, RPC_E_CHANGED_MODE};
use windows::Win32::Graphics::Imaging::{
    CLSID_WICImagingFactory, GUID_WICPixelFormat32bppBGRA, IWICColorContext, IWICImagingFactory,
    WICColorContextProfile, WICDecodeMetadataCacheOnDemand,
};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize,
};
use windows::core::PCWSTR;

const PROFILE_CACHE_CAP: usize = 32;

struct ComGuard(bool);

impl ComGuard {
    fn enter() -> Option<Self> {
        // SAFETY: 守卫与当前线程绑定，析构时与成功的 CoInitializeEx 配对释放。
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

struct ThreadWic {
    factory: IWICImagingFactory,
    _guard: ComGuard,
}

thread_local! {
    static THREAD_WIC: RefCell<Option<ThreadWic>> = const { RefCell::new(None) };
}

fn with_wic_factory<T>(f: impl FnOnce(&IWICImagingFactory) -> Option<T>) -> Option<T> {
    THREAD_WIC.with(|cell| {
        let mut slot = cell.borrow_mut();
        if slot.is_none() {
            let guard = ComGuard::enter()?;
            // SAFETY: 当前线程已完成 COM 初始化；factory 缓存在 thread_local 中，生命周期短于 _guard。
            let factory: IWICImagingFactory =
                unsafe { CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER) }
                    .ok()?;
            *slot = Some(ThreadWic {
                factory,
                _guard: guard,
            });
        }
        slot.as_ref().and_then(|w| f(&w.factory))
    })
}

pub(crate) fn srgb_profile_bytes() -> Option<&'static Vec<u8>> {
    static SRGB: OnceLock<Option<Vec<u8>>> = OnceLock::new();
    SRGB.get_or_init(|| {
        let windir = std::env::var_os("WINDIR").unwrap_or_else(|| r"C:\Windows".into());
        let dir = Path::new(&windir).join(r"System32\spool\drivers\color");
        for name in [
            "sRGB Color Space Profile.icm",
            "sRGB Color Space Profile.icc",
            "sRGB.icc",
            "sRGB.icm",
        ] {
            if let Ok(bytes) = std::fs::read(dir.join(name))
                && bytes.get(16..20) == Some(b"RGB ")
            {
                return Some(bytes);
            }
        }
        None
    })
    .as_ref()
}

pub fn srgb_icc_bytes() -> Option<&'static Vec<u8>> {
    srgb_profile_bytes()
}

fn profile_is_standard_srgb(bytes: &[u8]) -> bool {
    crate::color_mgmt::is_srgb_profile(bytes)
}

struct CachedProfile {
    mtime_ns: u128,
    size: u64,
    icc: Option<Arc<Vec<u8>>>,
}

fn profile_cache() -> &'static Mutex<HashMap<PathBuf, Vec<CachedProfile>>> {
    static CACHE: OnceLock<Mutex<HashMap<PathBuf, Vec<CachedProfile>>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn non_srgb_rgb_icc(path: &Path) -> Option<Arc<Vec<u8>>> {
    let meta = std::fs::metadata(path).ok()?;
    let mtime_ns = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let size = meta.len();

    {
        let cache = profile_cache().lock().ok()?;
        if let Some(entries) = cache.get(path)
            && let Some(hit) = entries
                .iter()
                .find(|e| e.mtime_ns == mtime_ns && e.size == size)
        {
            return hit.icc.clone();
        }
    }

    let icc = extract_uncached_non_srgb_rgb_icc(path).map(Arc::new);
    if let Ok(mut cache) = profile_cache().lock() {
        let total: usize = cache.values().map(Vec::len).sum();
        if total >= PROFILE_CACHE_CAP {
            if let Some(oldest_key) = cache
                .iter()
                .flat_map(|(k, v)| v.first().map(|e| (k.clone(), e.mtime_ns)))
                .min_by_key(|(_, t)| *t)
                .map(|(k, _)| k)
            {
                cache.remove(&oldest_key);
            }
        }
        cache
            .entry(path.to_path_buf())
            .or_default()
            .push(CachedProfile {
                mtime_ns,
                size,
                icc: icc.clone(),
            });
    }
    icc
}

fn extract_uncached_non_srgb_rgb_icc(path: &Path) -> Option<Vec<u8>> {
    if let Some(icc) = (|| {
        let reader = image::ImageReader::open(path).ok()?.with_guessed_format().ok()?;
        let mut decoder = reader.into_decoder().ok()?;
        decoder.icc_profile().ok().flatten()
    })() && icc.get(16..20) == Some(b"RGB ")
    {
        return if profile_is_standard_srgb(&icc) { None } else { Some(icc) };
    }
    let icc = extract_wic_profile(path).filter(|icc| icc.get(16..20) == Some(b"RGB "))?;
    if profile_is_standard_srgb(&icc) {
        None
    } else {
        Some(icc)
    }
}

fn extract_wic_profile(path: &Path) -> Option<Vec<u8>> {
    let mut filename: Vec<u16> = path.as_os_str().encode_wide().collect();
    if filename.contains(&0) {
        return None;
    }
    filename.push(0);
    with_wic_factory(|factory| unsafe {
        let decoder = factory
            .CreateDecoderFromFilename(
                PCWSTR(filename.as_ptr()),
                None,
                GENERIC_READ,
                WICDecodeMetadataCacheOnDemand,
            )
            .ok()?;
        let frame = decoder.GetFrame(0).ok()?;
        let mut count = 0u32;
        if frame.GetColorContexts(&mut [], &mut count).is_err() || count == 0 {
            return None;
        }
        let mut contexts: Vec<Option<IWICColorContext>> = vec![None; count as usize];
        if frame.GetColorContexts(&mut contexts, &mut count).is_err() {
            return None;
        }
        for ctx in contexts.into_iter().flatten() {
            if ctx.GetType().ok()? != WICColorContextProfile {
                continue;
            }
            let mut size = 0u32;
            if ctx.GetProfileBytes(&mut [], &mut size).is_err() || size == 0 || size > 16 * 1024 * 1024
            {
                continue;
            }
            let mut buf = vec![0u8; size as usize];
            if ctx.GetProfileBytes(&mut buf, &mut size).is_ok() {
                buf.truncate(size as usize);
                return Some(buf);
            }
        }
        None
    })
}

fn transform_icc_wic_in_place(rgba: &mut RgbaImage, icc: &[u8]) -> bool {
    if rgba.width() == 0 || rgba.height() == 0 || icc.len() < 128 || icc.get(16..20) != Some(b"RGB ")
    {
        return false;
    }
    let Some(srgb_bytes) = srgb_profile_bytes() else {
        return false;
    };
    let (w, h) = rgba.dimensions();
    let Some(stride) = w.checked_mul(4) else {
        return false;
    };
    let mut bgra_in = rgba.as_raw().clone();
    for px in bgra_in.chunks_exact_mut(4) {
        px.swap(0, 2);
    }

    let converted = with_wic_factory(|factory| unsafe {
        let src_ctx = factory.CreateColorContext().ok()?;
        src_ctx.InitializeFromMemory(icc).ok()?;
        let dst_ctx = factory.CreateColorContext().ok()?;
        dst_ctx.InitializeFromMemory(srgb_bytes).ok()?;

        let src_bitmap = factory
            .CreateBitmapFromMemory(
                w,
                h,
                &GUID_WICPixelFormat32bppBGRA,
                stride,
                bgra_in.as_slice(),
            )
            .ok()?;
        let source: windows::Win32::Graphics::Imaging::IWICBitmapSource =
            windows::core::Interface::cast(&src_bitmap).ok()?;
        let transformer = factory.CreateColorTransformer().ok()?;
        transformer
            .Initialize(&source, &src_ctx, &dst_ctx, &GUID_WICPixelFormat32bppBGRA)
            .ok()?;
        transformer
            .CopyPixels(std::ptr::null(), stride, rgba.as_mut())
            .ok()?;
        Some(())
    });

    if converted.is_some() {
        for px in rgba.as_mut().chunks_exact_mut(4) {
            px.swap(0, 2);
        }
        true
    } else {
        false
    }
}

/// 原地将 `rgba` 内嵌的非 sRGB RGB profile 转换到 sRGB；返回是否执行了转换。
/// 无 profile、非 RGB profile、标准 sRGB 或转换失败时直接返回 `false`，不修改像素。
pub fn convert_icc_in_place(path: &Path, rgba: &mut image::RgbaImage) -> bool {
    if rgba.width() == 0 || rgba.height() == 0 {
        return false;
    }
    let Some(icc) = non_srgb_rgb_icc(path) else {
        return false;
    };
    if crate::color_mgmt::rgb_profile_to_srgba(rgba.as_mut(), &icc) {
        return true;
    }
    transform_icc_wic_in_place(rgba, &icc)
}

/// 将图片内嵌的 RGB ICC profile 转换到 sRGB。无 profile、非 RGB profile 或转换失败时返回原图克隆。
pub fn apply_embedded_icc_to_srgb(path: &Path, rgba: &RgbaImage) -> RgbaImage {
    let mut out = rgba.clone();
    convert_icc_in_place(path, &mut out);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn srgb_icc_roundtrip_preserves_colors_and_handles_non_profile() {
        let Some(srgb) = srgb_profile_bytes() else {
            eprintln!("system sRGB profile not found; skipping");
            return;
        };
        assert_eq!(srgb.get(16..20), Some(b"RGB ".as_slice()));

        // 构造一张像素与 sRGB 编码完全一致、但显式标记嵌入 sRGB profile 的 PNG。
        let mut pixels = RgbaImage::new(4, 2);
        for (i, px) in pixels.pixels_mut().enumerate() {
            *px = image::Rgba([
                ((i as u8).wrapping_mul(37)).wrapping_add(20),
                ((i as u8).wrapping_mul(53)).wrapping_add(40),
                ((i as u8).wrapping_mul(91)).wrapping_add(10),
                255,
            ]);
        }
        let mut png = Vec::new();
        {
            let mut encoder = image::codecs::png::PngEncoder::new(&mut png);
            image::ImageEncoder::set_icc_profile(&mut encoder, srgb.clone()).unwrap();
            image::ImageEncoder::write_image(
                encoder,
                pixels.as_raw(),
                pixels.width(),
                pixels.height(),
                image::ExtendedColorType::Rgba8,
            )
            .unwrap();
        }

        let dir = std::env::temp_dir().join(format!("kakaview-icc-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("srgb_icc.png");
        std::fs::write(&file, &png).unwrap();

        let mut in_place = pixels.clone();
        assert!(!convert_icc_in_place(&file, &mut in_place));
        assert_eq!(in_place, pixels);

        let out = apply_embedded_icc_to_srgb(&file, &pixels);
        assert_eq!(out.dimensions(), pixels.dimensions());
        for (a, b) in out.pixels().zip(pixels.pixels()) {
            for c in 0..3 {
                assert!((i32::from(a[c]) - i32::from(b[c])).abs() < 3, "{a:?} vs {b:?}");
            }
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn non_icc_file_returns_unchanged_pixels() {
        let img = RgbaImage::from_pixel(4, 4, image::Rgba([10, 120, 240, 255]));
        let out = apply_embedded_icc_to_srgb(Path::new("missing_icc_file.png"), &img);
        assert_eq!(out, img);
        let mut in_place = img.clone();
        assert!(!convert_icc_in_place(Path::new("missing_icc_file.png"), &mut in_place));
        assert_eq!(in_place, img);
    }

    fn minimal_desc_profile(tag_sig: &[u8; 4], desc_type: &[u8; 4], desc_text: &str) -> Vec<u8> {
        let mut icc = vec![0u8; 132];
        icc[16..20].copy_from_slice(b"RGB ");
        icc[128..132].copy_from_slice(&1u32.to_be_bytes());
        let offset = 132 + 12;
        let payload: Vec<u8> = if desc_type == b"mluc" {
            let units: Vec<u16> = desc_text.encode_utf16().collect();
            let data_len = units.len() * 2;
            let data_offset = 16 + 12;
            let mut t = Vec::new();
            t.extend_from_slice(b"mluc");
            t.extend_from_slice(&[0; 4]);
            t.extend_from_slice(&1u32.to_be_bytes());
            t.extend_from_slice(&12u32.to_be_bytes());
            t.extend_from_slice(b"enUS");
            t.extend_from_slice(&(data_len as u32).to_be_bytes());
            t.extend_from_slice(&(data_offset as u32).to_be_bytes());
            for u in units {
                t.extend_from_slice(&u.to_be_bytes());
            }
            t
        } else {
            let mut t = Vec::new();
            t.extend_from_slice(desc_type);
            t.extend_from_slice(&[0; 4]);
            t.extend_from_slice(&((desc_text.len() + 1) as u32).to_be_bytes());
            t.extend_from_slice(desc_text.as_bytes());
            t.push(0);
            t
        };
        let size = payload.len();
        icc.extend_from_slice(tag_sig);
        icc.extend_from_slice(&(offset as u32).to_be_bytes());
        icc.extend_from_slice(&(size as u32).to_be_bytes());
        icc.extend_from_slice(&payload);
        icc
    }

    #[test]
    fn profile_desc_srgb_detection() {
        let srgb_v2 = minimal_desc_profile(b"desc", b"desc", "sRGB IEC61966-2.1");
        assert!(profile_is_standard_srgb(&srgb_v2));
        let srgb_mluc = minimal_desc_profile(b"desc", b"mluc", "sRGB");
        assert!(profile_is_standard_srgb(&srgb_mluc));
        let p3 = minimal_desc_profile(b"desc", b"mluc", "Display P3 sRGB-like");
        assert!(!profile_is_standard_srgb(&p3));
        let wide = minimal_desc_profile(b"desc", b"desc", "Wide Gamut sRGB");
        assert!(!profile_is_standard_srgb(&wide));
        let adobe = minimal_desc_profile(b"desc", b"desc", "Adobe RGB (1998)");
        assert!(!profile_is_standard_srgb(&adobe));
        assert!(!profile_is_standard_srgb(&[0u8; 64]));
    }
}
