//! 基于 Windows 系统 ICM/WCS (`mscms.dll`) 的专业色彩管理：CMYK → sRGB 与广色域 RGB → sRGB。
use std::cell::RefCell;
use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use image::ImageDecoder as _;
const OPEN_EXISTING: u32 = 3;
const FLAG_BLACK_POINT_COMPENSATION: u32 = 0x2000;
const MAX_CACHED_TRANSFORMS: usize = 32;
const MAX_SRGB_CHECK_CACHE: usize = 256;

use windows::Win32::UI::ColorSystem::{
    BM_KYMCQUADS, BM_xBGRQUADS, CloseColorProfile, CreateMultiProfileTransform,
    DeleteColorTransform, INTENT_PERCEPTUAL, INTENT_RELATIVE_COLORIMETRIC, OpenColorProfileW,
    PROFILE, PROFILE_MEMBUFFER, PROFILE_READ, PROOF_MODE, TranslateBitmapBits,
};

struct TransformHolder {
    h_tr: isize,
    h_src: isize,
    h_dst: isize,
    lock: Mutex<()>,
    _src_buf: Vec<u8>,
    _dst_buf: Vec<u8>,
}

// SAFETY: h_tr / h_src / h_dst 的所有权由 Arc<TransformHolder> 独占管理；
// TranslateBitmapBits 必须在 lock 保护下串行调用（微软 mscms 不保证 transform 句柄多线程并发安全）。
unsafe impl Send for TransformHolder {}
unsafe impl Sync for TransformHolder {}

impl Drop for TransformHolder {
    fn drop(&mut self) {
        unsafe {
            if self.h_tr != 0 {
                let _ = DeleteColorTransform(self.h_tr);
            }
            if self.h_src != 0 {
                let _ = CloseColorProfile(Some(self.h_src));
            }
            if self.h_dst != 0 {
                let _ = CloseColorProfile(Some(self.h_dst));
            }
        }
    }
}

struct CachedTransform {
    holder: Arc<TransformHolder>,
    last_used: u64,
}

struct CmsCache {
    transforms: HashMap<u64, CachedTransform>,
    cmyk_defaults: HashMap<String, Arc<Vec<u8>>>,
    srgb: Option<Arc<Vec<u8>>>,
    srgb_checks: HashMap<u64, bool>,
    tick: u64,
}

unsafe impl Send for CmsCache {}

impl Default for CmsCache {
    fn default() -> Self {
        Self {
            transforms: HashMap::new(),
            cmyk_defaults: HashMap::new(),
            srgb: None,
            srgb_checks: HashMap::new(),
            tick: 0,
        }
    }
}

fn cms_cache() -> &'static Mutex<CmsCache> {
    static CACHE: OnceLock<Mutex<CmsCache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(CmsCache::default()))
}

thread_local! {
    static PSD_INK_SCRATCH: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
}

fn color_profiles_dir() -> PathBuf {
    std::env::var_os("WINDIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows"))
        .join("System32")
        .join("spool")
        .join("drivers")
        .join("color")
}

fn profile_space(bytes: &[u8]) -> Option<&[u8]> {
    if bytes.len() < 128 {
        return None;
    }
    bytes.get(16..20)
}

fn load_srgb_profile(cache: &mut CmsCache) -> Option<Arc<Vec<u8>>> {
    if let Some(bytes) = &cache.srgb {
        return Some(Arc::clone(bytes));
    }
    let candidates = [
        "sRGB Color Space Profile.icm",
        "sRGB Color Space Profile.icc",
        "sRGB.icc",
        "sRGB.icm",
    ];
    for name in candidates {
        if let Ok(bytes) = std::fs::read(color_profiles_dir().join(name))
            && profile_space(&bytes) == Some(b"RGB ")
        {
            let bytes = Arc::new(bytes);
            cache.srgb = Some(Arc::clone(&bytes));
            return Some(bytes);
        }
    }
    None
}

fn default_cmyk_profile(cache: &mut CmsCache, name_hint: &str) -> Option<Arc<Vec<u8>>> {
    if let Some(bytes) = cache.cmyk_defaults.get(name_hint) {
        return Some(Arc::clone(bytes));
    }
    let dir = color_profiles_dir();
    let mut candidates: Vec<PathBuf> = Vec::new();
    for entry in std::fs::read_dir(&dir).ok()?.flatten() {
        let path = entry.path();
        let ext_ok = path
            .extension()
            .and_then(|s| s.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("icm") || e.eq_ignore_ascii_case("icc"));
        if ext_ok {
            candidates.push(path);
        }
    }
    let mut found: Option<Vec<u8>> = None;
    for path in &candidates {
        let fname = path.file_name().and_then(|s| s.to_str()).unwrap_or("").to_ascii_lowercase();
        let matches_hint = match name_hint {
            "swop" => fname.contains("swop"),
            "fogra" => fname.contains("fogra"),
            _ => false,
        };
        if !matches_hint {
            continue;
        }
        if let Ok(bytes) = std::fs::read(path)
            && profile_space(&bytes) == Some(b"CMYK")
        {
            found = Some(bytes);
            break;
        }
    }
    if found.is_none() {
        for name in ["RSWOP.icm", "RSWOP.icc", "JapanColor2001Coated.icm", "CoatedFOGRA39.icc", "USWebCoatedSWOP.icc"] {
            if let Ok(bytes) = std::fs::read(dir.join(name))
                && profile_space(&bytes) == Some(b"CMYK")
            {
                found = Some(bytes);
                break;
            }
        }
    }
    if found.is_none() {
        for path in &candidates {
            if let Ok(bytes) = std::fs::read(path)
                && profile_space(&bytes) == Some(b"CMYK")
            {
                found = Some(bytes);
                break;
            }
        }
    }
    if let Some(bytes) = found {
        let bytes = Arc::new(bytes);
        cache.cmyk_defaults.insert(name_hint.to_string(), Arc::clone(&bytes));
        return Some(bytes);
    }
    None
}

pub fn is_srgb_profile(profile: &[u8]) -> bool {
    if profile_space(profile) != Some(b"RGB ") || profile.get(12..16) == Some(b"link") {
        return false;
    }
    let fingerprint = hash_bytes(&[profile]);
    if let Ok(mut cache) = cms_cache().lock() {
        if let Some(&cached) = cache.srgb_checks.get(&fingerprint) {
            return cached;
        }
        let result = uncached_is_srgb_profile(&mut cache, profile);
        if cache.srgb_checks.len() >= MAX_SRGB_CHECK_CACHE {
            cache.srgb_checks.clear();
        }
        cache.srgb_checks.insert(fingerprint, result);
        return result;
    }
    false
}

fn uncached_is_srgb_profile(cache: &mut CmsCache, profile: &[u8]) -> bool {
    if load_srgb_profile(cache).is_some_and(|sys| sys.as_slice() == profile) {
        return true;
    }
    let Some(desc) = profile_description(profile) else {
        return false;
    };
    let desc = desc.to_ascii_lowercase();
    if !desc.contains("srgb") {
        return false;
    }
    const NON_SRGB_HINTS: [&str; 13] = [
        "adobe",
        "p3",
        "prophoto",
        "wide",
        "eci",
        "rec2020",
        "rec.2020",
        "2020",
        "dcip3",
        "romm",
        "beta",
        "linear",
        "aces",
    ];
    !NON_SRGB_HINTS.iter().any(|h| desc.contains(h))
}

fn be_u32(bytes: &[u8], offset: usize) -> Option<usize> {
    let end = offset.checked_add(4)?;
    let slice = bytes.get(offset..end)?;
    Some(u32::from_be_bytes(slice.try_into().ok()?) as usize)
}

pub(crate) fn profile_description(bytes: &[u8]) -> Option<String> {
    if bytes.len() < 132 {
        return None;
    }
    let tag_count = be_u32(bytes, 128)?;
    let table_end = 132usize.checked_add(tag_count.checked_mul(12)?)?;
    if table_end > bytes.len() {
        return None;
    }
    for i in 0..tag_count {
        let entry = 132 + i * 12;
        if bytes.get(entry..entry + 4) != Some(b"desc") {
            continue;
        }
        let off = be_u32(bytes, entry + 4)?;
        let size = be_u32(bytes, entry + 8)?;
        let tag = bytes.get(off..off.checked_add(size)?)?;
        if tag.len() < 12 {
            continue;
        }
        if tag.get(0..4) == Some(b"desc") {
            let len = be_u32(tag, 8)?;
            let end = 12usize.checked_add(len)?.min(tag.len());
            let raw = tag.get(12..end)?;
            let nul = raw.iter().position(|&b| b == 0).unwrap_or(raw.len());
            if let Ok(s) = std::str::from_utf8(&raw[..nul]) {
                let s = s.trim();
                if !s.is_empty() {
                    return Some(s.to_owned());
                }
            }
        } else if tag.get(0..4) == Some(b"mluc") && tag.len() >= 16 {
            let count = be_u32(tag, 8)?;
            let rec_size = be_u32(tag, 12)?;
            if count == 0 || rec_size < 12 {
                continue;
            }
            for r in 0..count.min(256) {
                let Some(base) = 16usize.checked_add(r.saturating_mul(rec_size)) else {
                    break;
                };
                let Some(rec_end) = base.checked_add(12) else {
                    break;
                };
                if rec_end > tag.len() {
                    break;
                }
                let Some(len) = be_u32(tag, base + 4) else {
                    continue;
                };
                let Some(start) = be_u32(tag, base + 8) else {
                    continue;
                };
                let Some(end) = start.checked_add(len) else {
                    continue;
                };
                let Some(slice) = tag.get(start..end) else {
                    continue;
                };
                if len % 2 != 0 || len > 4096 {
                    continue;
                }
                let u16s: Vec<u16> = slice
                    .chunks_exact(2)
                    .map(|c| u16::from_be_bytes([c[0], c[1]]))
                    .collect();
                if let Ok(s) = String::from_utf16(&u16s) {
                    let s = s.trim_matches('\0').trim();
                    if !s.is_empty() {
                        return Some(s.to_owned());
                    }
                }
            }
        }
    }
    None
}

fn hash_bytes(parts: &[&[u8]]) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    for p in parts {
        p.hash(&mut h);
    }
    h.finish()
}

fn open_mem_profile(bytes: &[u8]) -> Option<isize> {
    if bytes.is_empty() || bytes.len() > u32::MAX as usize {
        return None;
    }
    let prof = PROFILE {
        dwType: PROFILE_MEMBUFFER,
        pProfileData: bytes.as_ptr() as *mut core::ffi::c_void,
        cbDataSize: bytes.len() as u32,
    };
    let h = unsafe { OpenColorProfileW(&prof, PROFILE_READ, 0, OPEN_EXISTING) };
    if h == 0 { None } else { Some(h) }
}

fn build_transform(src_bytes: Vec<u8>, dst_bytes: Vec<u8>, intent: u32, proof: bool) -> Option<TransformHolder> {
    let h_src = open_mem_profile(&src_bytes)?;
    let h_dst = match open_mem_profile(&dst_bytes) {
        Some(h) => h,
        None => {
            unsafe {
                let _ = CloseColorProfile(Some(h_src));
            }
            return None;
        }
    };
    let intents = [intent, intent];
    let flags = (if proof { PROOF_MODE } else { 0 }) | FLAG_BLACK_POINT_COMPENSATION;
    let h_tr = unsafe { CreateMultiProfileTransform(&[h_src, h_dst], &intents, flags, 0) };
    if h_tr == 0 {
        unsafe {
            let _ = CloseColorProfile(Some(h_src));
            let _ = CloseColorProfile(Some(h_dst));
        }
        return None;
    }
    Some(TransformHolder {
        h_tr,
        h_src,
        h_dst,
        lock: Mutex::new(()),
        _src_buf: src_bytes,
        _dst_buf: dst_bytes,
    })
}

fn with_transform<F, T>(cache_key: u64, src: &[u8], dst: &[u8], intent: u32, proof: bool, f: F) -> Result<T, String>
where
    F: FnOnce(isize) -> T,
{
    let holder = {
        let mut cache = cms_cache()
            .lock()
            .map_err(|_| "色彩管理缓存锁异常".to_string())?;
        cache.tick += 1;
        let tick = cache.tick;

        if let Some(entry) = cache.transforms.get_mut(&cache_key) {
            entry.last_used = tick;
            Arc::clone(&entry.holder)
        } else {
            let holder = build_transform(src.to_vec(), dst.to_vec(), intent, proof)
                .map(Arc::new)
                .ok_or_else(|| "无法创建 ICC 色彩转换（不支持的 profile 格式）".to_string())?;
            while cache.transforms.len() >= MAX_CACHED_TRANSFORMS {
                let Some(oldest_key) = cache
                    .transforms
                    .iter()
                    .min_by_key(|(_, v)| v.last_used)
                    .map(|(k, _)| *k)
                else {
                    break;
                };
                cache.transforms.remove(&oldest_key);
            }
            cache.transforms.insert(
                cache_key,
                CachedTransform {
                    holder: Arc::clone(&holder),
                    last_used: tick,
                },
            );
            holder
        }
    };
    let _guard = holder
        .lock
        .lock()
        .map_err(|_| "色彩转换句柄锁异常".to_string())?;
    Ok(f(holder.h_tr))
}

/// `ink_cmyk` 每像素 4 字节为 [C, M, Y, K] 油墨量（0 = 无墨，255 = 满墨）。
/// 输出 `out_rgba` 每像素 [R, G, B, A]（A 固定 255）。
pub fn cmyk_ink_to_rgba(
    ink_cmyk: &[u8],
    out_rgba: &mut [u8],
    pixel_count: usize,
    icc_profile: Option<&[u8]>,
    intent: u32,
) -> Result<(), String> {
    if pixel_count > usize::MAX / 4 || ink_cmyk.len() < pixel_count * 4 || out_rgba.len() < pixel_count * 4 {
        return Err("CMYK 像素缓冲长度不足".into());
    }
    if pixel_count == 0 {
        return Ok(());
    }

    let custom_icc = icc_profile.filter(|p| profile_space(p) == Some(b"CMYK"));
    let fallback_icc;
    let effective_icc: &[u8] = if let Some(p) = custom_icc {
        p
    } else {
        let mut cache = cms_cache().lock().map_err(|_| "色彩缓存锁异常".to_string())?;
        fallback_icc = default_cmyk_profile(&mut cache, "swop");
        drop(cache);
        match fallback_icc.as_deref() {
            Some(bytes) => bytes,
            None => {
                naive_cmyk_to_rgba(ink_cmyk, out_rgba, pixel_count);
                return Ok(());
            }
        }
    };

    let srgb = {
        let mut cache = cms_cache().lock().map_err(|_| "色彩缓存锁异常".to_string())?;
        match load_srgb_profile(&mut cache) {
            Some(b) => b,
            None => {
                drop(cache);
                naive_cmyk_to_rgba(ink_cmyk, out_rgba, pixel_count);
                return Ok(());
            }
        }
    };

    let width = pixel_count.min(u32::MAX as usize) as u32;
    let stride = width.saturating_mul(4);
    let key = hash_bytes(&[b"cmyk-ink-v2-bpc", effective_icc, &srgb, &intent.to_be_bytes()]);
    let run_res = with_transform(key, effective_icc, &srgb, intent, false, |h_tr| unsafe {
        TranslateBitmapBits(
            h_tr,
            ink_cmyk.as_ptr() as *const core::ffi::c_void,
            BM_KYMCQUADS,
            width,
            1,
            stride,
            out_rgba.as_mut_ptr() as *mut core::ffi::c_void,
            BM_xBGRQUADS,
            stride,
            None,
            None,
        )
        .as_bool()
    });

    match run_res {
        Ok(true) => {
            for px in out_rgba[..pixel_count * 4].chunks_exact_mut(4) {
                px[3] = 255;
            }
            Ok(())
        }
        _ => {
            naive_cmyk_to_rgba(ink_cmyk, out_rgba, pixel_count);
            Ok(())
        }
    }
}

/// 注意：PSD 文件内部存储的 CMYK 是反相值（255 表示 0 油墨），传入前需先 `255 - v`。
pub fn psd_stored_cmyk_to_rgba(
    stored: &[u8],
    out_rgba: &mut [u8],
    pixel_count: usize,
    icc_profile: Option<&[u8]>,
) -> Result<(), String> {
    if pixel_count > usize::MAX / 4 || stored.len() < pixel_count * 4 || out_rgba.len() < pixel_count * 4 {
        return Err("PSD CMYK 缓冲长度不足".into());
    }
    if pixel_count == 0 {
        return Ok(());
    }
    const MAX_SCRATCH_BYTES: usize = 64 * 1024 * 1024;
    let len = pixel_count * 4;
    if len <= MAX_SCRATCH_BYTES {
        return PSD_INK_SCRATCH.with(|cell| {
            let mut ink = cell.borrow_mut();
            ink.resize(len, 0);
            for (src, dst) in stored[..len].iter().zip(ink.iter_mut()) {
                *dst = 255u8.saturating_sub(*src);
            }
            cmyk_ink_to_rgba(&ink[..len], out_rgba, pixel_count, icc_profile, INTENT_RELATIVE_COLORIMETRIC)
        });
    }
    let mut ink = vec![0u8; len];
    for (src, dst) in stored[..len].iter().zip(ink.iter_mut()) {
        *dst = 255u8.saturating_sub(*src);
    }
    cmyk_ink_to_rgba(&ink, out_rgba, pixel_count, icc_profile, INTENT_RELATIVE_COLORIMETRIC)
}

fn naive_cmyk_to_rgba(cmyk: &[u8], out: &mut [u8], pixel_count: usize) {
    for i in 0..pixel_count {
        let c = cmyk[i * 4] as f32 / 255.0;
        let m = cmyk[i * 4 + 1] as f32 / 255.0;
        let y = cmyk[i * 4 + 2] as f32 / 255.0;
        let k = cmyk[i * 4 + 3] as f32 / 255.0;
        out[i * 4] = ((1.0 - c) * (1.0 - k) * 255.0).round() as u8;
        out[i * 4 + 1] = ((1.0 - m) * (1.0 - k) * 255.0).round() as u8;
        out[i * 4 + 2] = ((1.0 - y) * (1.0 - k) * 255.0).round() as u8;
        out[i * 4 + 3] = 255;
    }
}

pub fn rgb_profile_to_srgba(rgba: &mut [u8], profile: &[u8]) -> bool {
    if rgba.is_empty() || rgba.len() % 4 != 0 || profile_space(profile) != Some(b"RGB ") || is_srgb_profile(profile) {
        return false;
    }
    let Some(srgb) = ({
        let mut cache = match cms_cache().lock() {
            Ok(c) => c,
            Err(_) => return false,
        };
        load_srgb_profile(&mut cache)
    }) else {
        return false;
    };
    let width_bytes = (rgba.len() / 4).min(u32::MAX as usize) as u32;
    let stride = width_bytes.saturating_mul(4);
    let key = hash_bytes(&[b"rgb-xbgr-v2-bpc", profile, &srgb]);
    let res = with_transform(key, profile, &srgb, INTENT_RELATIVE_COLORIMETRIC, false, |h_tr| unsafe {
        TranslateBitmapBits(
            h_tr,
            rgba.as_ptr() as *const core::ffi::c_void,
            BM_xBGRQUADS,
            width_bytes,
            1,
            stride,
            rgba.as_mut_ptr() as *mut core::ffi::c_void,
            BM_xBGRQUADS,
            stride,
            None,
            None,
        )
        .as_bool()
    });
    res.unwrap_or(false)
}

pub fn path_icc_profile(path: &Path) -> Option<Vec<u8>> {
    let reader = image::ImageReader::open(path).ok()?.with_guessed_format().ok()?;
    let mut decoder = reader.into_decoder().ok()?;
    decoder.icc_profile().ok().flatten()
}

pub const INTENT_PERCEPTUAL_PUB: u32 = INTENT_PERCEPTUAL;

#[cfg(test)]
mod tests {
    use super::*;

    fn synthetic_icc(desc_payload: Vec<u8>) -> Vec<u8> {
        let mut icc = vec![0u8; 144];
        icc[12..16].copy_from_slice(b"mntr");
        icc[16..20].copy_from_slice(b"RGB ");
        icc[36..40].copy_from_slice(b"acsp");
        icc[128..132].copy_from_slice(&1u32.to_be_bytes());
        icc[132..136].copy_from_slice(b"desc");
        icc[136..140].copy_from_slice(&144u32.to_be_bytes());
        icc[140..144].copy_from_slice(&(desc_payload.len() as u32).to_be_bytes());
        icc.extend_from_slice(&desc_payload);
        icc
    }

    fn mluc_payload(text: &str) -> Vec<u8> {
        let units: Vec<u16> = text.encode_utf16().collect();
        let data_len = (units.len() * 2) as u32;
        let mut t = Vec::new();
        t.extend_from_slice(b"mluc");
        t.extend_from_slice(&[0; 4]);
        t.extend_from_slice(&1u32.to_be_bytes());
        t.extend_from_slice(&12u32.to_be_bytes());
        t.extend_from_slice(b"enUS");
        t.extend_from_slice(&data_len.to_be_bytes());
        t.extend_from_slice(&28u32.to_be_bytes());
        for u in units {
            t.extend_from_slice(&u.to_be_bytes());
        }
        t
    }

    #[test]
    fn cmyk_pure_cyan_uses_profile_not_naive_formula() {
        let cmyk = [255u8, 0, 0, 0, 0, 255, 0, 0, 0, 0, 255, 0, 0, 0, 0, 255];
        let mut out = [0u8; 16];
        cmyk_ink_to_rgba(&cmyk, &mut out, 4, None, INTENT_PERCEPTUAL).unwrap();
        let c = [out[0], out[1], out[2]];
        println!("SWOP cyan RGB = {c:?}");
        assert!(c[0] < 20 && c[1] > 120 && c[1] < 195 && c[2] > 185, "unexpected cyan {c:?}");
        assert!(out[4] > 200 && out[5] < 80 && out[6] > 100, "unexpected magenta {:?}", &out[4..7]);

        let mut psd_stored = [0u8; 4];
        psd_stored.copy_from_slice(&[0, 255, 255, 255]);
        let mut out_psd = [0u8; 4];
        psd_stored_cmyk_to_rgba(&psd_stored, &mut out_psd, 1, None).unwrap();
        assert_eq!(c, [out_psd[0], out_psd[1], out_psd[2]], "PSD inverted cyan must match ink cyan");
    }

    #[test]
    fn mluc_description_and_srgb_detection() {
        let srgb_icc = synthetic_icc(mluc_payload("sRGB"));
        assert_eq!(profile_description(&srgb_icc).as_deref(), Some("sRGB"));
        assert!(is_srgb_profile(&srgb_icc));

        let p3_icc = synthetic_icc(mluc_payload("Display P3"));
        assert_eq!(profile_description(&p3_icc).as_deref(), Some("Display P3"));
        assert!(!is_srgb_profile(&p3_icc));

        let ascii_icc = synthetic_icc({
            let mut t = b"desc".to_vec();
            t.extend_from_slice(&[0; 4]);
            t.extend_from_slice(&14u32.to_be_bytes());
            t.extend_from_slice(b"sRGB\x00");
            t
        });
        assert_eq!(profile_description(&ascii_icc).as_deref(), Some("sRGB"));
        assert!(is_srgb_profile(&ascii_icc));

        let mut link_icc = synthetic_icc(mluc_payload("sRGB"));
        link_icc[12..16].copy_from_slice(b"link");
        assert!(!is_srgb_profile(&link_icc));

        let mut corrupt = mluc_payload("sRGB");
        corrupt[24..28].copy_from_slice(&u32::MAX.to_be_bytes());
        assert!(profile_description(&synthetic_icc(corrupt)).is_none());
    }

    fn find_p3_profile() -> Option<Vec<u8>> {
        for name in [
            "Dell_U2723QE_DCIP3_v2.icm",
            "Display P3.icc",
            "DisplayP3.icc",
            "P3.icc",
        ] {
            if let Ok(bytes) = std::fs::read(color_profiles_dir().join(name)) {
                return Some(bytes);
            }
        }
        None
    }

    #[test]
    fn p3_to_srgb_preserves_red_blue_order() {
        let Some(icc) = find_p3_profile() else {
            eprintln!("P3 profile not found; skipping");
            return;
        };
        let mut px = vec![200u8, 30, 20, 255, 20, 30, 200, 255, 40, 180, 30, 255];
        assert!(rgb_profile_to_srgba(&mut px, &icc));
        eprintln!("P3 -> sRGB red={:?} blue={:?} green={:?}", &px[0..4], &px[4..8], &px[8..12]);
        assert!(px[0] > 180 && px[2] < 60, "red turned into blue! {:?}", &px[0..4]);
        assert!(px[4] < 60 && px[6] > 180, "blue turned into red! {:?}", &px[4..8]);
    }

    #[test]
    fn transform_outlives_source_buffer_and_cache_eviction() {
        let Some(icc) = find_p3_profile() else {
            eprintln!("P3 profile not found; skipping");
            return;
        };
        let srgb = {
            let mut cache = cms_cache().lock().unwrap();
            load_srgb_profile(&mut cache).unwrap().to_vec()
        };
        let held = {
            let scoped_profile = icc.clone();
            let key = hash_bytes(&[b"lifetime-test", &scoped_profile]);
            with_transform(key, &scoped_profile, &srgb, INTENT_RELATIVE_COLORIMETRIC, false, |_| ())
                .unwrap();
            let holder = {
                let cache = cms_cache().lock().unwrap();
                Arc::clone(&cache.transforms.get(&key).unwrap().holder)
            };
            drop(scoped_profile);
            holder
        };

        for i in 0..(MAX_CACHED_TRANSFORMS * 2) {
            let filler = hash_bytes(&[b"evict-filler", &i.to_le_bytes()]);
            with_transform(filler, &icc, &srgb, INTENT_RELATIVE_COLORIMETRIC, false, |_| ()).unwrap();
        }

        assert_ne!(held.h_tr, 0);
        {
            let _guard = held.lock.lock().unwrap();
            let mut px = [200u8, 30, 20, 255];
            let ok = unsafe {
                TranslateBitmapBits(
                    held.h_tr,
                    px.as_ptr() as *const core::ffi::c_void,
                    BM_xBGRQUADS,
                    1,
                    1,
                    4,
                    px.as_mut_ptr() as *mut core::ffi::c_void,
                    BM_xBGRQUADS,
                    4,
                    None,
                    None,
                )
                .as_bool()
            };
            assert!(ok);
            assert!(px[0] > 180 && px[2] < 60, "unexpected P3 red after eviction: {px:?}");
        }
        drop(held);
    }
}
