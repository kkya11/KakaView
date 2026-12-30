//! 大栅格与 PDF/AI 渲染结果缓存。使用原始 RGBA，命中时跳过重复解码。
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use crate::decode::{DecodedImage, FileKind, FileMeta};

const MAGIC: &[u8; 4] = b"KKR2";
const RENDER_CACHE_VERSION: &str = "render-v4";
const MAX_EDGE: u32 = 3200;
const MAX_ENTRY_BYTES: u64 = 128 * 1024 * 1024;
const MAX_CACHE_BYTES: u64 = 512 * 1024 * 1024;

fn cache_dir() -> Option<PathBuf> {
    std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("TEMP").map(PathBuf::from))
        .map(|root| root.join("KakaView").join("render-cache"))
}

fn fnv1a(bytes: &[u8]) -> u64 {
    let mut hash = 0xcbf29ce484222325u64;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

fn cache_file_for_stamp(
    path: &Path,
    page: usize,
    edge: u32,
    kind: FileKind,
    stamp: crate::worker::FileStamp,
) -> Option<PathBuf> {
    let directory = cache_dir()?;
    cleanup_stale_temps(&directory);
    let key = format!(
        "{}|{}|{}|{}|{}|{:?}|{}",
        path.to_string_lossy(),
        stamp.1,
        stamp.0,
        page,
        edge,
        kind,
        RENDER_CACHE_VERSION
    );
    Some(directory.join(format!("{:016x}.kkr", fnv1a(key.as_bytes()))))
}

fn cleanup_stale_temps(dir: &Path) {
    static LAST_CLEANUP: AtomicU64 = AtomicU64::new(0);
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let last = LAST_CLEANUP.load(Ordering::Relaxed);
    if !should_run_periodic(last, now)
        || LAST_CLEANUP
            .compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
            .is_err()
    {
        return;
    }
    cleanup_stale_temps_unthrottled(dir);
}

fn should_run_periodic(last: u64, now: u64) -> bool {
    now.saturating_sub(last) >= 60
}

fn cleanup_stale_temps_unthrottled(dir: &Path) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with(".tmp-"))
            && entry
                .metadata()
                .ok()
                .and_then(|meta| meta.modified().ok())
                .and_then(|modified| modified.elapsed().ok())
                .is_some_and(|age| age > std::time::Duration::from_secs(120))
        {
            let _ = fs::remove_file(path);
        }
    }
}

fn read_u8(file: &mut File) -> io::Result<u8> {
    let mut value = [0; 1];
    file.read_exact(&mut value)?;
    Ok(value[0])
}

fn read_u16(file: &mut File) -> io::Result<u16> {
    let mut value = [0; 2];
    file.read_exact(&mut value)?;
    Ok(u16::from_le_bytes(value))
}

fn read_u32(file: &mut File) -> io::Result<u32> {
    let mut value = [0; 4];
    file.read_exact(&mut value)?;
    Ok(u32::from_le_bytes(value))
}

fn read_u64(file: &mut File) -> io::Result<u64> {
    let mut value = [0; 8];
    file.read_exact(&mut value)?;
    Ok(u64::from_le_bytes(value))
}

fn read_text(file: &mut File) -> io::Result<String> {
    let len = read_u32(file)? as usize;
    if len > 64 * 1024 {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "缓存文本过长"));
    }
    let mut bytes = vec![0; len];
    file.read_exact(&mut bytes)?;
    String::from_utf8(bytes).map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "缓存文本无效"))
}

fn write_text(file: &mut File, text: &str) -> io::Result<()> {
    let bytes = text.as_bytes();
    if bytes.len() > 64 * 1024 {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "缓存文本过长"));
    }
    file.write_all(&(bytes.len() as u32).to_le_bytes())?;
    file.write_all(bytes)
}

/// 按调用方捕获的 stamp 定位缓存，绝不在内部重新读盘计算 key（避免 TOCTOU 用旧像素污染新 stamp 键）。
pub fn load_for_stamp(
    path: &Path,
    page: usize,
    edge: u32,
    kind: FileKind,
    stamp: crate::worker::FileStamp,
) -> Option<DecodedImage> {
    let cache = cache_file_for_stamp(path, page, edge, kind, stamp)?;
    let mut file = File::open(&cache).ok()?;
    let result = read_entry(&mut file, edge, kind);
    drop(file);
    if result.is_none() {
        let _ = fs::remove_file(cache);
    } else if let Ok(file) = OpenOptions::new().write(true).open(&cache) {
        // Keep the on-disk LRU based on last use. Metadata-only touch avoids rewriting
        // the potentially hundreds of megabytes of decoded pixels.
        let _ = file.set_modified(SystemTime::now());
    }
    result
}

fn read_entry(file: &mut File, edge: u32, expected_kind: FileKind) -> Option<DecodedImage> {
    let total = file.metadata().ok()?.len();
    if total < 64 || total > MAX_ENTRY_BYTES {
        return None;
    }
    let mut magic = [0; 4];
    file.read_exact(&mut magic).ok()?;
    if &magic != MAGIC || read_u32(file).ok()? != 2 {
        return None;
    }
    let width = read_u32(file).ok()?;
    let height = read_u32(file).ok()?;
    let source_width = read_u32(file).ok()?;
    let source_height = read_u32(file).ok()?;
    let page_count = read_u32(file).ok()? as usize;
    let kind = match read_u8(file).ok()? {
        1 => FileKind::Raster,
        4 => FileKind::Pdf,
        5 => FileKind::AiPdf,
        _ => return None,
    };
    let layer_count = read_u32(file).ok()? as usize;
    let channels = read_u16(file).ok()?;
    let icc_present = read_u8(file).ok()? != 0;
    let color_mode = read_text(file).ok()?;
    let bit_depth = read_text(file).ok()?;
    let dpi = read_text(file).ok()?;
    let extra = read_text(file).ok()?;
    let rgba_len = read_u64(file).ok()?;
    let expected = u64::from(width)
        .checked_mul(u64::from(height))?
        .checked_mul(4)?;
    if kind != expected_kind
        || width == 0
        || height == 0
        || width.max(height) > edge.min(MAX_EDGE)
        || source_width == 0
        || source_height == 0
        || page_count == 0
        || rgba_len != expected
        || rgba_len > MAX_ENTRY_BYTES
    {
        return None;
    }
    let mut rgba = vec![0; rgba_len as usize];
    file.read_exact(&mut rgba).ok()?;
    Some(DecodedImage {
        rgba: Arc::new(image::RgbaImage::from_raw(width, height, rgba)?),
        meta: FileMeta {
            width: source_width,
            height: source_height,
            page_count,
            color_mode,
            bit_depth,
            dpi,
            layer_count,
            channels,
            icc_present,
            extra,
        },
        kind,
        layers: Vec::new(),
        gif_frames: Vec::new(),
    })
}

pub fn store_for_stamp(
    path: &Path,
    page: usize,
    edge: u32,
    decoded: &DecodedImage,
    stamp: crate::worker::FileStamp,
) {
    let started = Instant::now();
    if !matches!(
        decoded.kind,
        FileKind::Raster | FileKind::Pdf | FileKind::AiPdf
    ) || decoded.rgba.width() == 0
        || decoded.rgba.height() == 0
        || decoded.rgba.width().max(decoded.rgba.height()) > edge.min(MAX_EDGE)
    {
        return;
    }
    if crate::worker::file_stamp(path) != Some(stamp) {
        return;
    }
    let Some(cache) = cache_file_for_stamp(path, page, edge, decoded.kind, stamp) else {
        return;
    };
    let Some(parent) = cache.parent() else { return };
    if fs::create_dir_all(parent).is_err() || cache.is_file() {
        return;
    }
    cleanup_stale_temps(parent);
    let temp = parent.join(format!(
        ".tmp-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    let Ok(mut file) = OpenOptions::new().write(true).create_new(true).open(&temp) else {
        return;
    };
    let result = (|| -> io::Result<()> {
        let image = decoded.rgba.as_ref();
        file.write_all(MAGIC)?;
        file.write_all(&2u32.to_le_bytes())?;
        file.write_all(&image.width().to_le_bytes())?;
        file.write_all(&image.height().to_le_bytes())?;
        file.write_all(&decoded.meta.width.to_le_bytes())?;
        file.write_all(&decoded.meta.height.to_le_bytes())?;
        file.write_all(&(decoded.meta.page_count.max(1) as u32).to_le_bytes())?;
        file.write_all(&[match decoded.kind {
            FileKind::Raster => 1,
            FileKind::Pdf => 4,
            FileKind::AiPdf => 5,
            _ => return Err(io::Error::new(io::ErrorKind::InvalidData, "类型不支持")),
        }])?;
        file.write_all(&(decoded.meta.layer_count.min(u32::MAX as usize) as u32).to_le_bytes())?;
        file.write_all(&decoded.meta.channels.to_le_bytes())?;
        file.write_all(&[u8::from(decoded.meta.icc_present)])?;
        write_text(&mut file, &decoded.meta.color_mode)?;
        write_text(&mut file, &decoded.meta.bit_depth)?;
        write_text(&mut file, &decoded.meta.dpi)?;
        write_text(&mut file, &decoded.meta.extra)?;
        let bytes = image.as_raw();
        file.write_all(&(bytes.len() as u64).to_le_bytes())?;
        file.write_all(bytes)
    })();
    drop(file);
    if result.is_ok() {
        if fs::rename(&temp, &cache).is_err() {
            let _ = fs::remove_file(&temp);
        }
    } else {
        let _ = fs::remove_file(&temp);
    }
    prune(parent);
    crate::perf::mark("render-cache-store", path, started);
}

fn prune(dir: &Path) {
    static LAST_PRUNE: AtomicU64 = AtomicU64::new(0);
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let last = LAST_PRUNE.load(Ordering::Relaxed);
    if !should_run_periodic(last, now)
        || LAST_PRUNE
            .compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
            .is_err()
    {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut files = Vec::new();
    let mut bytes = 0u64;
    for entry in entries.flatten() {
        let path = entry.path();
        if path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with(".tmp-"))
        {
            let stale = entry
                .metadata()
                .ok()
                .and_then(|metadata| metadata.modified().ok())
                .and_then(|modified| SystemTime::now().duration_since(modified).ok())
                .is_some_and(|age| age > std::time::Duration::from_secs(10));
            if stale {
                let _ = fs::remove_file(path);
            }
            continue;
        }
        if path.extension().and_then(|ext| ext.to_str()) == Some("kkr")
            && let Ok(meta) = entry.metadata()
        {
            bytes = bytes.saturating_add(meta.len());
            files.push((path, meta.modified().unwrap_or(UNIX_EPOCH), meta.len()));
        }
    }
    if bytes <= MAX_CACHE_BYTES && files.len() <= 24 {
        return;
    }
    files.sort_by_key(|(_, modified, _)| *modified);
    let mut count = files.len();
    for (path, _, size) in files {
        if bytes <= MAX_CACHE_BYTES && count <= 24 {
            break;
        }
        if fs::remove_file(path).is_ok() {
            bytes = bytes.saturating_sub(size);
            count = count.saturating_sub(1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cleanup_interval_is_sixty_seconds() {
        assert!(!should_run_periodic(1000, 1000));
        assert!(!should_run_periodic(1000, 1059));
        assert!(should_run_periodic(1000, 1060));
        assert!(!should_run_periodic(1000, 999));
    }

    #[test]
    fn cache_path_uses_v4_namespace() {
        assert_eq!(RENDER_CACHE_VERSION, "render-v4");
        let path = std::env::temp_dir().join(format!(
            "kakaview-render-cache-test-{}-{}.bin",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::write(&path, b"test").unwrap();
        let stamp = crate::worker::file_stamp(&path).unwrap();
        let cached = cache_file_for_stamp(&path, 0, MAX_EDGE, FileKind::Raster, stamp);
        assert_eq!(cached, cache_file_for_stamp(&path, 0, MAX_EDGE, FileKind::Raster, stamp));
        let _ = fs::remove_file(&path);
        let cached = cached.expect("cache path should be generated for stamp");
        assert_eq!(cached.parent(), cache_dir().as_deref());
        assert_eq!(cached.extension().and_then(|s| s.to_str()), Some("kkr"));
    }

    #[test]
    fn store_and_load_use_caller_stamp_key_even_after_source_changes() {
        let base = std::env::temp_dir().join(format!(
            "kakaview-render-stamp-test-{}-{}",
            std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()
        ));
        fs::create_dir_all(&base).unwrap();
        let src = base.join("sample.png");
        fs::write(&src, b"old-content-100").unwrap();
        let old_stamp = crate::worker::file_stamp(&src).unwrap();
        let rgba = image::RgbaImage::from_pixel(16, 16, image::Rgba([200, 30, 40, 255]));
        let decoded = DecodedImage {
            rgba: Arc::new(rgba.clone()),
            meta: FileMeta { width: 16, height: 16, page_count: 1, ..Default::default() },
            kind: FileKind::Raster,
            layers: Vec::new(),
            gif_frames: Vec::new(),
        };
        let old_key = cache_file_for_stamp(&src, 0, MAX_EDGE, FileKind::Raster, old_stamp).unwrap();

        // 模拟任务解码完成后源文件被覆盖：stamp 已变 -> 拒绝写入旧 stamp 或新 stamp 键
        fs::write(&src, b"brand-new-content-with-different-length-999").unwrap();
        let new_stamp = crate::worker::file_stamp(&src).unwrap();
        assert_ne!(old_stamp, new_stamp);
        store_for_stamp(&src, 0, MAX_EDGE, &decoded, old_stamp);
        assert!(!old_key.exists(), "源已变化时不得写入旧 stamp 缓存");

        // 使用与源一致的 stamp 写入后，即使源随后再次改变，load_for_stamp 也只按指定 stamp 查键
        store_for_stamp(&src, 0, MAX_EDGE, &decoded, new_stamp);
        let new_key = cache_file_for_stamp(&src, 0, MAX_EDGE, FileKind::Raster, new_stamp).unwrap();
        assert!(new_key.is_file(), "匹配当前 stamp 应正常落盘");
        let hit = load_for_stamp(&src, 0, MAX_EDGE, FileKind::Raster, new_stamp);
        assert!(hit.is_some(), "按对应 stamp 应命中缓存");
        assert!(load_for_stamp(&src, 0, MAX_EDGE, FileKind::Raster, old_stamp).is_none(), "旧 stamp 键不得误命中新内容");
        assert_eq!(
            cache_file_for_stamp(&src, 0, MAX_EDGE, FileKind::Raster, new_stamp).unwrap(),
            new_key
        );
        let _ = fs::remove_file(&new_key);
        let _ = fs::remove_dir_all(&base);
    }
}
