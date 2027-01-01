//! PNG 单遍顺序流式解码（非隔行，8-bit RGBA 行输出），供分页像素仓库按条带直接写入映射内存。

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::BufReader;
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use png::{BitDepth, ColorType, Transformations};

const SHARE_ALL: u32 = 0x7;
const MAX_SUPPORT_CACHE: usize = 256;

static SUPPORT_CACHE: OnceLock<Mutex<HashMap<PathBuf, ((u64, u64), bool)>>> = OnceLock::new();

fn support_cache() -> &'static Mutex<HashMap<PathBuf, ((u64, u64), bool)>> {
    SUPPORT_CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn support_cache_key(path: &Path) -> PathBuf {
    PathBuf::from(path.to_string_lossy().to_lowercase())
}

fn file_fingerprint(path: &Path) -> Option<(u64, u64)> {
    let meta = fs::metadata(path).ok()?;
    let mtime = meta
        .modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_nanos() as u64;
    Some((meta.len(), mtime))
}

fn open_shared(path: &Path) -> std::io::Result<File> {
    OpenOptions::new().read(true).share_mode(SHARE_ALL).open(path)
}

struct PngStreamReader {
    reader: png::Reader<BufReader<File>>,
    raw_buf: Vec<u8>,
    rgba_scratch: Vec<u8>,
    color_type: ColorType,
    width: u32,
    height: u32,
}

impl PngStreamReader {
    fn open(path: &Path) -> Result<Self, String> {
        let file = open_shared(path).map_err(|e| format!("无法打开 PNG：{e}"))?;
        let buf = BufReader::with_capacity(256 * 1024, file);
        let mut decoder = png::Decoder::new(buf);
        decoder.set_transformations(Transformations::EXPAND | Transformations::STRIP_16);
        decoder.set_ignore_text_chunk(true);
        let reader = decoder
            .read_info()
            .map_err(|e| format!("读取 PNG 头失败：{e}"))?;
        let info = reader.info();
        if info.interlaced {
            return Err("不支持隔行 PNG 流式解码".into());
        }
        let width = info.width;
        let height = info.height;
        if width == 0 || height == 0 {
            return Err("PNG 尺寸为零".into());
        }
        let (ct, depth) = reader.output_color_type();
        if depth != BitDepth::Eight {
            return Err(format!("PNG 转换后位深非 8-bit：{depth:?}"));
        }
        let channels = match ct {
            ColorType::Grayscale => 1usize,
            ColorType::GrayscaleAlpha => 2,
            ColorType::Rgb => 3,
            ColorType::Rgba => 4,
            ColorType::Indexed => return Err("Indexed PNG 转换后仍为索引色".into()),
        };
        let raw_len = (width as usize)
            .checked_mul(channels)
            .ok_or_else(|| "PNG 行字节溢出".to_string())?;
        Ok(Self {
            reader,
            raw_buf: vec![0u8; raw_len],
            rgba_scratch: Vec::with_capacity((width as usize) * 4),
            color_type: ct,
            width,
            height,
        })
    }

    fn next_rgba_row(&mut self) -> Result<Option<&[u8]>, String> {
        match self.reader.read_row(&mut self.raw_buf) {
            Ok(Some(_)) => {}
            Ok(None) => return Ok(None),
            Err(e) => return Err(format!("PNG 行解码失败：{e}")),
        }
        let w = self.width as usize;
        let src = &self.raw_buf[..];
        self.rgba_scratch.resize(w * 4, 255);
        let dst = &mut self.rgba_scratch;
        match self.color_type {
            ColorType::Rgba => dst.copy_from_slice(src),
            ColorType::Rgb => {
                for (s, d) in src.chunks_exact(3).zip(dst.chunks_exact_mut(4)) {
                    d[0] = s[0];
                    d[1] = s[1];
                    d[2] = s[2];
                    d[3] = 255;
                }
            }
            ColorType::Grayscale => {
                for (&g, d) in src.iter().zip(dst.chunks_exact_mut(4)) {
                    d[0] = g;
                    d[1] = g;
                    d[2] = g;
                    d[3] = 255;
                }
            }
            ColorType::GrayscaleAlpha => {
                for (s, d) in src.chunks_exact(2).zip(dst.chunks_exact_mut(4)) {
                    d[0] = s[0];
                    d[1] = s[0];
                    d[2] = s[0];
                    d[3] = s[1];
                }
            }
            ColorType::Indexed => return Err("不支持的索引行".into()),
        }
        Ok(Some(&self.rgba_scratch[..]))
    }
}

/// 是否为可走单遍流式解码的非隔行 PNG（按文件大小与修改时间缓存判定结果）。
pub fn supports_streaming(path: &Path) -> bool {
    let cache_key = support_cache_key(path);
    let fp = file_fingerprint(path);
    if let Some(fp) = fp {
        let cache = support_cache().lock().unwrap_or_else(|e| e.into_inner());
        if let Some((cached_fp, ok)) = cache.get(&cache_key) {
            if *cached_fp == fp {
                return *ok;
            }
        }
    }

    let result = (|| {
        let file = open_shared(path).ok()?;
        let buf = BufReader::with_capacity(64 * 1024, file);
        let mut decoder = png::Decoder::new(buf);
        decoder.set_transformations(Transformations::EXPAND | Transformations::STRIP_16);
        decoder.set_ignore_text_chunk(true);
        let reader = decoder.read_info().ok()?;
        let info = reader.info();
        Some(info.width > 0 && info.height > 0 && !info.interlaced)
    })()
    .unwrap_or(false);

    if let Some(fp) = fp {
        let mut cache = support_cache().lock().unwrap_or_else(|e| e.into_inner());
        if cache.len() >= MAX_SUPPORT_CACHE {
            cache.clear();
        }
        cache.insert(cache_key, (fp, result));
    }
    result
}

/// 单遍顺序解码 PNG 并以最多 64 行一批回调给调用方（供分页像素仓库直接写入映射内存，全程零整图分配）。
pub fn stream_png_bands(
    path: &Path,
    mut on_band: impl FnMut(u32, &[u8]) -> bool,
    cancel: &dyn Fn() -> bool,
) -> Result<(u32, u32), String> {
    let mut reader = PngStreamReader::open(path)?;
    let (w, h) = (reader.width, reader.height);
    let row_bytes = (w as usize) * 4;
    let mut band = Vec::with_capacity(row_bytes * 64);
    let mut y = 0u32;
    while y < h {
        if cancel() {
            return Err("已取消".into());
        }
        band.clear();
        let end = (y + 64).min(h);
        while y < end {
            let row = reader.next_rgba_row()?;
            match row {
                Some(r) => {
                    band.extend_from_slice(r);
                    y += 1;
                }
                None => return Err(format!("PNG 数据提前结束于第 {y} 行")),
            }
        }
        if !on_band(y - ((band.len() / row_bytes.max(1)) as u32), &band) {
            return Err("已取消".into());
        }
    }
    Ok((w, h))
}

/// 清除某个文件路径的流式支持判定缓存（删除/重命名/原地保存前调用）。
pub fn release_path(path: &Path) {
    let mut cache = support_cache().lock().unwrap_or_else(|e| e.into_inner());
    cache.remove(&support_cache_key(path));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pattern_pixel(x: u32, y: u32, rgba: bool) -> [u8; 4] {
        let r = ((x.wrapping_mul(7)).wrapping_add(y.wrapping_mul(13))) % 251;
        let g = (y.wrapping_mul(3)) % 256;
        let b = x % 256;
        let a = if rgba {
            ((x.wrapping_add(y.wrapping_mul(5))) % 200 + 56) as u8
        } else {
            255
        };
        [r as u8, g as u8, b as u8, a]
    }

    fn write_test_png(path: &Path, w: u32, h: u32, ct: ColorType) {
        let ch = match ct {
            ColorType::Rgb => 3,
            ColorType::Rgba => 4,
            ColorType::Grayscale => 1,
            ColorType::GrayscaleAlpha => 2,
            _ => unreachable!(),
        };
        let mut raw = Vec::with_capacity((w * h) as usize * ch);
        for y in 0..h {
            for x in 0..w {
                let p = pattern_pixel(x, y, ct == ColorType::Rgba);
                match ct {
                    ColorType::Rgb => raw.extend_from_slice(&p[..3]),
                    ColorType::Rgba => raw.extend_from_slice(&p),
                    ColorType::Grayscale => raw.push(p[1]),
                    ColorType::GrayscaleAlpha => raw.extend_from_slice(&[p[1], p[3]]),
                    _ => {}
                }
            }
        }
        let file = File::create(path).unwrap();
        let mut enc = png::Encoder::new(file, w, h);
        enc.set_color(ct);
        enc.set_depth(BitDepth::Eight);
        let mut writer = enc.write_header().unwrap();
        writer.write_image_data(&raw).unwrap();
    }

    fn crc32_hash(data: &[u8]) -> u32 {
        let mut crc = 0xffff_ffffu32;
        for &b in data {
            crc ^= b as u32;
            for _ in 0..8 {
                crc = if crc & 1 != 0 { (crc >> 1) ^ 0xedb8_8320 } else { crc >> 1 };
            }
        }
        !crc
    }

    #[test]
    fn supports_rgb_rgba_gray_and_rejects_interlaced() {
        let dir = std::env::temp_dir().join(format!("kv_png_sup_{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let rgb = dir.join("rgb.png");
        let rgba = dir.join("rgba.png");
        let gray = dir.join("gray.png");
        write_test_png(&rgb, 64, 40, ColorType::Rgb);
        write_test_png(&rgba, 50, 33, ColorType::Rgba);
        write_test_png(&gray, 50, 33, ColorType::Grayscale);

        assert!(supports_streaming(&rgb));
        assert!(supports_streaming(&rgba));
        assert!(supports_streaming(&gray));

        let inter = dir.join("inter.png");
        fs::copy(&rgb, &inter).unwrap();
        {
            use std::io::{Read, Seek, SeekFrom, Write};
            let mut f = OpenOptions::new().read(true).write(true).open(&inter).unwrap();
            f.seek(SeekFrom::Start(12)).unwrap();
            let mut ihdr_body = [0u8; 17];
            f.read_exact(&mut ihdr_body).unwrap();
            ihdr_body[16] = 1;
            let crc_val = crc32_hash(&ihdr_body);
            f.seek(SeekFrom::Start(12)).unwrap();
            f.write_all(&ihdr_body).unwrap();
            f.seek(SeekFrom::Start(29)).unwrap();
            f.write_all(&crc_val.to_be_bytes()).unwrap();
        }
        assert!(!supports_streaming(&inter), "IHDR interlace=1 must be rejected");
        assert!(PngStreamReader::open(&inter).is_err());

        release_path(&rgb);
        release_path(&rgba);
        release_path(&gray);
        assert!(!support_cache().lock().unwrap().contains_key(&support_cache_key(&rgb)));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn stream_png_bands_matches_image_decode() {
        let dir = std::env::temp_dir().join(format!("kv_png_bands_{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();

        for (name, ct) in [
            ("rgb", ColorType::Rgb),
            ("rgba", ColorType::Rgba),
            ("gray", ColorType::Grayscale),
            ("graya", ColorType::GrayscaleAlpha),
        ] {
            let path = dir.join(format!("{name}.png"));
            let (w, h) = (73, 150);
            write_test_png(&path, w, h, ct);

            let mut streamed = Vec::new();
            let mut band_starts = Vec::new();
            let dims = stream_png_bands(
                &path,
                |y0, data| {
                    band_starts.push(y0);
                    streamed.extend_from_slice(data);
                    true
                },
                &|| false,
            )
            .unwrap();
            assert_eq!(dims, (w, h));
            assert_eq!(band_starts, vec![0, 64, 128]);

            let expected = image::open(&path).unwrap().to_rgba8();
            assert_eq!((expected.width(), expected.height()), (w, h));
            assert_eq!(streamed.as_slice(), expected.as_raw().as_slice());

            assert!(stream_png_bands(&path, |_, _| false, &|| false).is_err());
            assert!(stream_png_bands(&path, |_, _| true, &|| true).is_err());
        }

        let _ = fs::remove_dir_all(&dir);
    }
}
