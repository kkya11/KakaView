//! 缩略图磁盘缓存：PNG 按源文件路径、修改时间、大小和渲染尺寸缓存。
use std::fs;
use std::io::{BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use image::{ImageDecoder, ImageEncoder};

const CACHE_MAGIC: &[u8; 4] = b"KKT2";
const THUMB_CACHE_VERSION: &str = "v4";
const MAX_CACHE_FILES: usize = 6000;
const MAX_CACHE_BYTES: u64 = 128 * 1024 * 1024;
static COUNTER: AtomicU64 = AtomicU64::new(0);

pub struct CachedThumbnail {
    pub image: image::RgbaImage,
    pub source_width: u32,
    pub source_height: u32,
}

pub fn cache_dir() -> Option<PathBuf> {
    let base = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("APPDATA").map(PathBuf::from))?;
    Some(base.join("KakaView").join("thumb-cache"))
}

fn stamp_of(source: &Path) -> Option<crate::worker::FileStamp> {
    crate::worker::file_stamp(source)
}

fn cache_file_for_stamp(
    source: &Path,
    page: usize,
    max_edge: u32,
    stamp: crate::worker::FileStamp,
) -> Option<PathBuf> {
    let (mtime, len) = stamp;
    let key = format!(
        "{}|{mtime}|{len}|{page}|{max_edge}|{THUMB_CACHE_VERSION}",
        source.to_string_lossy()
    );
    let hash = fnv1a64(key.as_bytes());
    Some(cache_dir()?.join(format!("{hash:016x}.kkt")))
}

/// Reserve the high end of the page namespace for PSD layer thumbnails.
/// Normal document pages remain small zero-based indices.
pub fn layer_cache_page(layer: usize) -> usize {
    usize::MAX.saturating_sub(layer)
}

fn fnv1a64(data: &[u8]) -> u64 {
    let mut h = 0xcbf29ce484222325u64;
    for &b in data {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

pub fn load(source: &Path, page: usize, max_edge: u32) -> Option<image::RgbaImage> {
    load_with_dimensions_for_stamp(source, page, max_edge, stamp_of(source)?).map(|cached| cached.image)
}

pub fn load_with_dimensions_for_stamp(
    source: &Path,
    page: usize,
    max_edge: u32,
    stamp: crate::worker::FileStamp,
) -> Option<CachedThumbnail> {
    let p = cache_file_for_stamp(source, page, max_edge, stamp)?;
    let cached = (|| {
        let mut reader = BufReader::new(fs::File::open(&p).ok()?);
        let mut magic = [0; 4];
        reader.read_exact(&mut magic).ok()?;
        if &magic != CACHE_MAGIC {
            return None;
        }
        let mut dimensions = [0; 16];
        reader.read_exact(&mut dimensions).ok()?;
        let w = u32::from_le_bytes(dimensions[0..4].try_into().ok()?);
        let h = u32::from_le_bytes(dimensions[4..8].try_into().ok()?);
        let source_width = u32::from_le_bytes(dimensions[8..12].try_into().ok()?);
        let source_height = u32::from_le_bytes(dimensions[12..16].try_into().ok()?);
        if w == 0 || h == 0 || source_width == 0 || source_height == 0 || w.max(h) > max_edge {
            return None;
        }
        let mut limits = image::Limits::default();
        limits.max_image_width = Some(w);
        limits.max_image_height = Some(h);
        limits.max_alloc = Some(8 * 1024 * 1024);
        let decoder = image::codecs::png::PngDecoder::with_limits(reader, limits).ok()?;
        if decoder.dimensions() != (w, h) {
            return None;
        }
        let image = image::DynamicImage::from_decoder(decoder)
            .ok()?
            .into_rgba8();
        Some(CachedThumbnail {
            image,
            source_width,
            source_height,
        })
    })();
    if cached.is_none() {
        // A bad cache file would block store() from repairing it on the next
        // decode. Remove any unreadable or incompatible entry here.
        let _ = fs::remove_file(p);
    }
    cached
}


pub fn store_for_stamp(
    source: &Path,
    page: usize,
    max_edge: u32,
    img: &image::RgbaImage,
    source_dimensions: (u32, u32),
    stamp: crate::worker::FileStamp,
) {
    // 写盘前确认源文件属性未再变化：避免把旧解码像素写到新文件名下。
    if stamp_of(source) != Some(stamp) {
        return;
    }
    if img.width() == 0
        || img.height() == 0
        || img.width().max(img.height()) > max_edge
        || source_dimensions.0 == 0
        || source_dimensions.1 == 0
    {
        return;
    }
    let Some(p) = cache_file_for_stamp(source, page, max_edge, stamp) else {
        return;
    };
    let Some(dir) = p.parent() else { return };
    if p.is_file() || fs::create_dir_all(dir).is_err() {
        return;
    }

    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let file_name = p.file_name().and_then(|s| s.to_str()).unwrap_or("cache.kkt");
    let tmp = p.with_file_name(format!("{file_name}.tmp-{}-{seq}", std::process::id()));
    if write_png(&tmp, img, source_dimensions).is_ok() {
        let renamed = fs::rename(&tmp, &p).is_ok() || {
            let _ = fs::remove_file(&p);
            fs::rename(&tmp, &p).is_ok()
        };
        if renamed {
            maybe_prune(dir);
        } else {
            let _ = fs::remove_file(&tmp);
        }
    } else {
        let _ = fs::remove_file(&tmp);
    }
}

fn write_png(
    path: &Path,
    img: &image::RgbaImage,
    source_dimensions: (u32, u32),
) -> Result<(), image::ImageError> {
    let mut out = BufWriter::new(fs::File::create(path)?);
    out.write_all(CACHE_MAGIC)?;
    out.write_all(&img.width().to_le_bytes())?;
    out.write_all(&img.height().to_le_bytes())?;
    out.write_all(&source_dimensions.0.to_le_bytes())?;
    out.write_all(&source_dimensions.1.to_le_bytes())?;
    image::codecs::png::PngEncoder::new_with_quality(
        &mut out,
        image::codecs::png::CompressionType::Fast,
        image::codecs::png::FilterType::Adaptive,
    )
    .write_image(
        img.as_raw(),
        img.width(),
        img.height(),
        image::ExtendedColorType::Rgba8,
    )?;
    out.flush()?;
    Ok(())
}

fn maybe_prune(dir: &Path) {
    static LAST_PRUNE_SECS: AtomicU64 = AtomicU64::new(0);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let last = LAST_PRUNE_SECS.load(Ordering::Relaxed);
    if now.saturating_sub(last) < 60
        || LAST_PRUNE_SECS
            .compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
            .is_err()
    {
        return;
    }
    let Ok(rd) = fs::read_dir(dir) else { return };
    let mut entries = Vec::new();
    let mut bytes = 0u64;
    for e in rd.flatten() {
        let p = e.path();
        if p.extension().and_then(|s| s.to_str()) == Some("kkt")
            && let Ok(md) = e.metadata()
            && md.is_file()
        {
            bytes = bytes.saturating_add(md.len());
            let modified = md.modified().unwrap_or(std::time::UNIX_EPOCH);
            entries.push((p, modified, md.len()));
        }
    }
    if entries.len() > MAX_CACHE_FILES || bytes > MAX_CACHE_BYTES {
        entries.sort_by_key(|(_, modified, _)| *modified);
        let mut count = entries.len();
        for (p, _, len) in entries {
            if count <= MAX_CACHE_FILES - 200 && bytes <= MAX_CACHE_BYTES * 7 / 8 {
                break;
            }
            if fs::remove_file(p).is_ok() {
                count -= 1;
                bytes = bytes.saturating_sub(len);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cache_key_includes_thumb_version_and_metadata() {
        let source = Path::new(r"C:\pics\sample.png");
        let current_key = format!(
            "{}|{}|{}|{}|{}|{THUMB_CACHE_VERSION}",
            source.to_string_lossy(),
            123u64,
            456u64,
            0usize,
            256u32
        );
        let legacy_key = format!(
            "{}|{}|{}|{}|{}",
            source.to_string_lossy(),
            123u64,
            456u64,
            0usize,
            256u32
        );
        assert_ne!(fnv1a64(current_key.as_bytes()), fnv1a64(legacy_key.as_bytes()));
        assert_eq!(THUMB_CACHE_VERSION, "v4");
    }
}
