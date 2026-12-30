use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use image::{ExtendedColorType, ImageDecoder, ImageEncoder, RgbImage, RgbaImage};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExportFormat {
    Png,
    Jpeg { quality: u8 },
    WebP,
}

const INVALID_FILENAME_CHARS: &str = "\\/:*?\"<>|";
const RESERVED_DEVICE_NAMES: [&str; 22] = [
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8", "COM9",
    "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

fn strip_verbatim_prefix(path: &Path) -> PathBuf {
    let s = path.to_string_lossy();
    if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
        PathBuf::from(format!(r"\\{}", rest))
    } else if let Some(rest) = s.strip_prefix(r"\\?\") {
        PathBuf::from(rest)
    } else {
        path.to_path_buf()
    }
}

fn is_reserved_stem(stem: &str) -> bool {
    let base = stem.split('.').next().unwrap_or(stem);
    let base = base.trim_end_matches(' ');
    RESERVED_DEVICE_NAMES
        .iter()
        .any(|reserved| base.eq_ignore_ascii_case(reserved))
}

fn validate_name(name: &str) -> Result<(), String> {
    if name.trim().is_empty() {
        return Err("文件名不能为空".to_string());
    }
    if INVALID_FILENAME_CHARS.chars().any(|c| name.contains(c)) {
        return Err("文件名不能包含这些字符：\\ / : * ? \" < > |".to_string());
    }
    if name.chars().any(|c| c.is_control()) {
        return Err("文件名不能包含控制字符或换行符".to_string());
    }
    if name.ends_with(' ') || name.ends_with('.') {
        return Err("文件名不能以空格或点结尾".to_string());
    }
    if is_reserved_stem(name) {
        return Err("不能使用 Windows 系统保留名称（如 CON、NUL、COM1）".to_string());
    }
    Ok(())
}

pub fn rename_file(old_path: &Path, new_name: &str) -> Result<PathBuf, String> {
    let clean_old = strip_verbatim_prefix(old_path);
    if !clean_old.exists() {
        return Err(format!("源文件不存在：{}", clean_old.display()));
    }

    validate_name(new_name)?;
    let base_name = new_name.to_string();

    let old_ext = clean_old.extension().map(|e| e.to_string_lossy().to_string());
    let has_dot_after_stem = match base_name.rfind('.') {
        Some(dot) => !base_name[dot + 1..].trim().is_empty(),
        None => false,
    };

    let final_name = if has_dot_after_stem || old_ext.is_none() {
        base_name
    } else {
        format!("{}.{}", base_name, old_ext.as_deref().unwrap_or(""))
    };

    validate_name(&final_name)?;

    let parent = clean_old
        .parent()
        .ok_or_else(|| "无法获取源文件所在目录".to_string())?;
    let target = parent.join(&final_name);

    let same_file = match (fs::canonicalize(&clean_old), fs::canonicalize(&target)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    };

    if same_file {
        return Ok(target);
    }

    if target.exists() {
        return Err("同名文件已存在，请换一个名称".to_string());
    }

    fs::rename(&clean_old, &target).map_err(|e| format!("重命名失败：{}", e))?;
    Ok(target)
}

fn flatten_onto_white(rgba: &RgbaImage) -> RgbImage {
    let mut rgb = RgbImage::new(rgba.width(), rgba.height());
    for (dst, src) in rgb.pixels_mut().zip(rgba.pixels()) {
        let a = src[3] as u32;
        let inv_a = 255 - a;
        let blend = |c: u8| -> u8 { ((c as u32 * a + 255 * inv_a + 127) / 255) as u8 };
        *dst = image::Rgb([blend(src[0]), blend(src[1]), blend(src[2])]);
    }
    rgb
}

fn encode_to_writer<W: Write>(
    mut writer: W,
    rgba: &RgbaImage,
    format: ExportFormat,
    icc: Option<&[u8]>,
) -> Result<(), String> {
    let icc = icc.filter(|bytes| !bytes.is_empty());
    match format {
        ExportFormat::Png => {
            let mut encoder = image::codecs::png::PngEncoder::new(&mut writer);
            if let Some(icc) = icc {
                encoder
                    .set_icc_profile(icc.to_vec())
                    .map_err(|e| format!("PNG 写入色彩配置失败：{e}"))?;
            }
            encoder
                .write_image(
                    rgba.as_raw(),
                    rgba.width(),
                    rgba.height(),
                    ExtendedColorType::Rgba8,
                )
                .map_err(|e| format!("PNG 编码失败：{}", e))?;
        }
        ExportFormat::Jpeg { quality } => {
            let rgb = flatten_onto_white(rgba);
            let quality = quality.clamp(1, 100);
            let mut encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut writer, quality);
            if let Some(icc) = icc {
                encoder
                    .set_icc_profile(icc.to_vec())
                    .map_err(|e| format!("JPG 写入色彩配置失败：{e}"))?;
            }
            encoder
                .write_image(
                    rgb.as_raw(),
                    rgb.width(),
                    rgb.height(),
                    ExtendedColorType::Rgb8,
                )
                .map_err(|e| format!("JPG 编码失败：{}", e))?;
        }
        ExportFormat::WebP => {
            let mut encoder = image::codecs::webp::WebPEncoder::new_lossless(&mut writer);
            if let Some(icc) = icc {
                let _ = encoder.set_icc_profile(icc.to_vec());
            }
            encoder
                .write_image(
                    rgba.as_raw(),
                    rgba.width(),
                    rgba.height(),
                    ExtendedColorType::Rgba8,
                )
                .map_err(|e| format!("WebP 编码失败：{}", e))?;
        }
    }
    writer.flush().map_err(|e| format!("写入文件失败：{}", e))?;
    Ok(())
}

pub fn save_image_to_path(rgba: &RgbaImage, target: &Path, format: ExportFormat) -> Result<(), String> {
    save_image_to_path_with_icc(rgba, target, format, None)
}

pub fn save_image_to_path_with_icc(
    rgba: &RgbaImage,
    target: &Path,
    format: ExportFormat,
    icc: Option<&[u8]>,
) -> Result<(), String> {
    let clean_target = strip_verbatim_prefix(target);
    let parent = clean_target
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    if !parent.exists() {
        fs::create_dir_all(&parent).map_err(|e| format!("无法创建目录：{e}"))?;
    }
    if fs::metadata(&clean_target).map(|m| m.is_dir()).unwrap_or(false) {
        return Err(format!("目标路径是文件夹，无法写入：{}", clean_target.display()));
    }

    let ext = clean_target
        .extension()
        .map(|e| e.to_string_lossy().to_string())
        .filter(|e| !e.is_empty())
        .unwrap_or_else(|| "tmp".to_string());
    let tmp_path = make_temp_path(&parent, &ext);
    let write_result = (|| -> Result<(), String> {
        let file = File::create(&tmp_path).map_err(|e| format!("无法创建临时文件：{e}"))?;
        let mut writer = BufWriter::new(file);
        encode_to_writer(&mut writer, rgba, format, icc)?;
        let mut file = writer
            .into_inner()
            .map_err(|e| format!("写入缓冲失败：{}", e.error()))?;
        file.flush().map_err(|e| format!("刷新文件缓冲失败：{e}"))?;
        file.sync_all().map_err(|e| format!("同步文件到磁盘失败：{e}"))?;
        drop(file);
        atomic_replace(&tmp_path, &clean_target).map_err(|e| format!("替换目标文件失败：{e}"))
    })();
    if write_result.is_err() {
        let _ = fs::remove_file(&tmp_path);
    }
    write_result
}

// 非 BMP 原地覆盖的编码格式：JPG 固定质量 98；BMP 单独走 encode_bmp_to_writer。
fn format_for_overwrite(ext: &str) -> Result<ExportFormat, String> {
    match ext.to_ascii_lowercase().as_str() {
        "png" => Ok(ExportFormat::Png),
        "jpg" | "jpeg" => Ok(ExportFormat::Jpeg { quality: 98 }),
        "webp" => Ok(ExportFormat::WebP),
        _ => Err("当前格式不支持直接覆盖原文件，请使用「导出为」保存副本".to_string()),
    }
}

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

fn make_temp_path(parent: &Path, ext: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let mut name = OsString::from(format!(".kv-save-{}-{}-{}", std::process::id(), nanos, seq));
    name.push(".");
    name.push(ext);
    parent.join(name)
}

pub(crate) fn atomic_replace(src: &Path, dst: &Path) -> io::Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows::Win32::Storage::FileSystem::{
            MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW,
        };
        use windows::core::PCWSTR;

        let src_wide: Vec<u16> = src.as_os_str().encode_wide().chain(Some(0)).collect();
        let dst_wide: Vec<u16> = dst.as_os_str().encode_wide().chain(Some(0)).collect();
        unsafe {
            MoveFileExW(
                PCWSTR(src_wide.as_ptr()),
                PCWSTR(dst_wide.as_ptr()),
                MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
            )
            .map_err(|e| io::Error::other(e.to_string()))?;
        }
        Ok(())
    }
    #[cfg(not(windows))]
    {
        fs::rename(src, dst)
    }
}

struct SourceMetadata {
    exif_tiff: Option<Vec<u8>>,
    icc: Option<Vec<u8>>,
}

fn read_be_u32(bytes: &[u8], offset: usize) -> Option<u32> {
    let slice = bytes.get(offset..offset + 4)?;
    Some(u32::from_be_bytes(slice.try_into().ok()?))
}

fn read_u16_endian(bytes: &[u8], offset: usize, little: bool) -> Option<u16> {
    let slice: [u8; 2] = bytes.get(offset..offset + 2)?.try_into().ok()?;
    Some(if little {
        u16::from_le_bytes(slice)
    } else {
        u16::from_be_bytes(slice)
    })
}

fn read_u32_endian(bytes: &[u8], offset: usize, little: bool) -> Option<u32> {
    let slice: [u8; 4] = bytes.get(offset..offset + 4)?.try_into().ok()?;
    Some(if little {
        u32::from_le_bytes(slice)
    } else {
        u32::from_be_bytes(slice)
    })
}

fn write_u16_endian(bytes: &mut [u8], offset: usize, value: u16, little: bool) {
    if offset + 2 > bytes.len() {
        return;
    }
    let out = if little { value.to_le_bytes() } else { value.to_be_bytes() };
    bytes[offset..offset + 2].copy_from_slice(&out);
}

/// Set the EXIF Orientation tag (0x0112, type SHORT, count 1) in IFD0 to 1, in place.
fn normalize_exif_orientation(exif_tiff: &mut [u8]) {
    if exif_tiff.len() < 8 {
        return;
    }
    let little = match &exif_tiff[0..2] {
        b"II" => true,
        b"MM" => false,
        _ => return,
    };
    if read_u16_endian(exif_tiff, 2, little) != Some(42) {
        return;
    }
    let Some(ifd_offset) = read_u32_endian(exif_tiff, 4, little).map(|v| v as usize) else {
        return;
    };
    if ifd_offset < 8 || ifd_offset + 2 > exif_tiff.len() {
        return;
    }
    let Some(count) = read_u16_endian(exif_tiff, ifd_offset, little).map(|v| usize::from(v)) else {
        return;
    };
    for i in 0..count {
        let entry = match ifd_offset.checked_add(2 + i * 12) {
            Some(off) if off + 12 <= exif_tiff.len() => off,
            _ => return,
        };
        if read_u16_endian(exif_tiff, entry, little) == Some(0x0112)
            && read_u16_endian(exif_tiff, entry + 2, little) == Some(3)
            && read_u32_endian(exif_tiff, entry + 4, little) == Some(1)
        {
            write_u16_endian(exif_tiff, entry + 8, 1, little);
            return;
        }
    }
}

fn parse_jpeg_metadata(bytes: &[u8]) -> SourceMetadata {
    let mut meta = SourceMetadata {
        exif_tiff: None,
        icc: None,
    };
    if bytes.len() < 2 || bytes[0] != 0xFF || bytes[1] != 0xD8 {
        return meta;
    }
    let mut pos = 2usize;
    let mut icc_parts: Vec<(u8, Vec<u8>)> = Vec::new();
    while pos + 4 <= bytes.len() {
        if bytes[pos] != 0xFF {
            break;
        }
        let marker = bytes[pos + 1];
        if marker == 0xD9 || marker == 0xDA {
            break;
        }
        if marker == 0xFF {
            pos += 1;
            continue;
        }
        let Some(len) = bytes
            .get(pos + 2..pos + 4)
            .and_then(|s| <[u8; 2]>::try_from(s).ok())
            .map(u16::from_be_bytes)
            .map(usize::from)
        else {
            break;
        };
        if len < 2 || pos + 2 + len > bytes.len() {
            break;
        }
        let payload = &bytes[pos + 4..pos + 2 + len];
        match marker {
            0xE1 if meta.exif_tiff.is_none() && payload.starts_with(b"Exif\0\0") => {
                let mut tiff = payload[6..].to_vec();
                normalize_exif_orientation(&mut tiff);
                meta.exif_tiff = Some(tiff);
            }
            0xE2 if payload.starts_with(b"ICC_PROFILE\0") && payload.len() >= 14 => {
                let seq = payload[12];
                let total = payload[13];
                if seq > 0 && total > 0 && total <= 60 && icc_parts.len() < 60 {
                    icc_parts.push((seq, payload[14..].to_vec()));
                }
            }
            _ => {}
        }
        pos += 2 + len;
    }
    if !icc_parts.is_empty() {
        icc_parts.sort_by_key(|(seq, _)| *seq);
        let contiguous = icc_parts
            .iter()
            .enumerate()
            .all(|(i, (seq, _))| usize::from(*seq) == i + 1);
        if contiguous {
            let total_len: usize = icc_parts.iter().map(|(_, d)| d.len()).sum();
            if total_len <= 16 * 1024 * 1024 {
                let mut profile = Vec::with_capacity(total_len);
                for (_, data) in &icc_parts {
                    profile.extend_from_slice(data);
                }
                meta.icc = Some(profile);
            }
        }
    }
    meta
}

fn parse_png_iccp_chunk(bytes: &[u8]) -> Option<(Vec<u8>, Vec<u8>)> {
    if bytes.len() < 8 || &bytes[0..8] != b"\x89PNG\r\n\x1a\n" {
        return None;
    }
    let mut pos = 8usize;
    while pos + 12 <= bytes.len() {
        let len = read_be_u32(bytes, pos)? as usize;
        let kind = bytes.get(pos + 4..pos + 8)?;
        let end = pos.checked_add(12)?.checked_add(len)?;
        if end > bytes.len() {
            return None;
        }
        if kind == b"iCCP" {
            let profile_bytes = &bytes[pos + 8..pos + 8 + len];
            if profile_bytes.len() > 12 {
                return Some((profile_bytes.to_vec(), bytes[pos..end].to_vec()));
            }
        }
        if kind == b"IDAT" || kind == b"IEND" {
            break;
        }
        pos = end;
    }
    None
}

fn extract_icc_via_decoder(original: &Path) -> Option<Vec<u8>> {
    let mut decoder = image::ImageReader::open(original)
        .ok()?
        .with_guessed_format()
        .ok()?
        .into_decoder()
        .ok()?;
    decoder.icc_profile().ok().flatten()
}

fn extract_source_metadata(original: &Path, ext_lower: &str) -> SourceMetadata {
    let mut meta = SourceMetadata {
        exif_tiff: None,
        icc: None,
    };
    match ext_lower {
        "jpg" | "jpeg" => {
            if let Ok(bytes) = fs::read(original) {
                meta = parse_jpeg_metadata(&bytes);
            }
            if meta.exif_tiff.is_none() {
                if let Ok(Some(tiff)) = extract_decoder_exif(original) {
                    let mut tiff = tiff;
                    normalize_exif_orientation(&mut tiff);
                    meta.exif_tiff = Some(tiff);
                }
            }
            if meta.icc.is_none() {
                meta.icc = extract_icc_via_decoder(original);
            }
        }
        "png" => {
            if let Ok(bytes) = fs::read(original)
                && let Some((_, raw_chunk)) = parse_png_iccp_chunk(&bytes)
            {
                meta.icc = Some(raw_chunk);
            }
            if meta.icc.is_none() {
                meta.icc = extract_icc_via_decoder(original);
            }
            if let Ok(Some(tiff)) = extract_decoder_exif(original) {
                let mut tiff = tiff;
                normalize_exif_orientation(&mut tiff);
                meta.exif_tiff = Some(tiff);
            }
        }
        "webp" => {
            meta.icc = extract_icc_via_decoder(original);
            if let Ok(Some(tiff)) = extract_decoder_exif(original) {
                let mut tiff = tiff;
                normalize_exif_orientation(&mut tiff);
                meta.exif_tiff = Some(tiff);
            }
        }
        _ => {}
    }
    meta
}

fn extract_decoder_exif(path: &Path) -> Result<Option<Vec<u8>>, image::ImageError> {
    let mut decoder = image::ImageReader::open(path)?.with_guessed_format()?.into_decoder()?;
    Ok(decoder.exif_metadata()?.map(|mut bytes| {
        if bytes.starts_with(b"Exif\0\0") {
            bytes.drain(..6);
        }
        bytes
    }))
}

fn raw_iccp_chunk_if_valid(raw_chunk: &[u8]) -> Option<Vec<u8>> {
    if raw_chunk.len() < 12 {
        return None;
    }
    let len = read_be_u32(raw_chunk, 0)? as usize;
    if len + 12 != raw_chunk.len() || &raw_chunk[4..8] != b"iCCP" {
        return None;
    }
    Some(raw_chunk.to_vec())
}

fn encode_jpeg_preserved<W: Write>(
    mut writer: W,
    rgba: &RgbaImage,
    quality: u8,
    meta: &SourceMetadata,
) -> Result<(), String> {
    let rgb = flatten_onto_white(rgba);
    let mut encoded = Vec::new();
    {
        let mut encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut encoded, quality.clamp(1, 100));
        if let Some(icc) = meta.icc.as_ref().filter(|v| !v.is_empty()) {
            let _ = ImageEncoder::set_icc_profile(&mut encoder, icc.clone());
        }
        encoder
            .write_image(
                rgb.as_raw(),
                rgb.width(),
                rgb.height(),
                ExtendedColorType::Rgb8,
            )
            .map_err(|e| format!("JPG 编码失败：{e}"))?;
    }
    let final_bytes = inject_jpeg_exif_segment(&encoded, meta.exif_tiff.as_deref());
    writer.write_all(&final_bytes).map_err(|e| format!("写入 JPG 失败：{e}"))?;
    writer.flush().map_err(|e| format!("写入 JPG 缓冲失败：{e}"))
}

fn build_jpeg_segment(marker: u8, payload: &[u8]) -> Vec<u8> {
    let len = (payload.len() + 2) as u16;
    let mut seg = Vec::with_capacity(payload.len() + 4);
    seg.push(0xFF);
    seg.push(marker);
    seg.extend_from_slice(&len.to_be_bytes());
    seg.extend_from_slice(payload);
    seg
}

fn inject_jpeg_exif_segment(encoded: &[u8], exif_tiff: Option<&[u8]>) -> Vec<u8> {
    if encoded.len() < 4 || encoded[0] != 0xFF || encoded[1] != 0xD8 {
        return encoded.to_vec();
    }
    let mut segments: Vec<(u8, &[u8])> = Vec::new();
    let mut pos = 2usize;
    while pos + 4 <= encoded.len() {
        if encoded[pos] != 0xFF {
            break;
        }
        let marker = encoded[pos + 1];
        if marker == 0xDA || marker == 0xD9 {
            break;
        }
        let Some(len) = encoded
            .get(pos + 2..pos + 4)
            .and_then(|s| <[u8; 2]>::try_from(s).ok())
            .map(u16::from_be_bytes)
            .map(usize::from)
        else {
            break;
        };
        if len < 2 || pos + 2 + len > encoded.len() {
            break;
        }
        if marker != 0xE1 {
            segments.push((marker, &encoded[pos..pos + 2 + len]));
        }
        pos += 2 + len;
    }

    let mut out = Vec::with_capacity(encoded.len() + 1024);
    out.extend_from_slice(&[0xFF, 0xD8]);
    let mut exif_inserted = false;
    let exif_segment = exif_tiff.and_then(|tiff| {
        if tiff.len() + 8 > usize::from(u16::MAX) {
            return None;
        }
        let mut payload = b"Exif\0\0".to_vec();
        payload.extend_from_slice(tiff);
        Some(build_jpeg_segment(0xE1, &payload))
    });
    for (marker, raw) in &segments {
        if !exif_inserted && *marker != 0xE0 {
            if let Some(seg) = exif_segment.as_ref() {
                out.extend_from_slice(seg);
            }
            exif_inserted = true;
        }
        out.extend_from_slice(raw);
    }
    if !exif_inserted {
        if let Some(seg) = exif_segment.as_ref() {
            out.extend_from_slice(seg);
        }
    }
    out.extend_from_slice(&encoded[pos..]);
    out
}

fn encode_png_preserved(
    writer: &mut impl Write,
    rgba: &RgbaImage,
    meta: &SourceMetadata,
) -> Result<(), String> {
    let mut encoded = Vec::new();
    {
        let mut encoder = image::codecs::png::PngEncoder::new(&mut encoded);
        if let Some(icc) = meta.icc.as_ref().filter(|v| !v.is_empty() && !v_is_raw_png_chunk(v)) {
            let _ = ImageEncoder::set_icc_profile(&mut encoder, icc.clone());
        }
        if let Some(exif) = meta.exif_tiff.as_ref().filter(|v| v.len() >= 8) {
            let _ = ImageEncoder::set_exif_metadata(&mut encoder, exif.clone());
        }
        encoder
            .write_image(
                rgba.as_raw(),
                rgba.width(),
                rgba.height(),
                ExtendedColorType::Rgba8,
            )
            .map_err(|e| format!("PNG 编码失败：{e}"))?;
    }
    if meta.icc.as_ref().is_some_and(|c| v_is_raw_png_chunk(c)) {
        write_png_with_raw_iccp(writer, &encoded, meta.icc.as_deref().unwrap_or(&[]))
            .map_err(|e| format!("写入 PNG 失败：{e}"))?;
        writer.flush().map_err(|e| format!("写入 PNG 缓冲失败：{e}"))?;
        return Ok(());
    }
    writer.write_all(&encoded).map_err(|e| format!("写入 PNG 失败：{e}"))?;
    writer.flush().map_err(|e| format!("写入 PNG 缓冲失败：{e}"))
}

fn write_png_with_raw_iccp(writer: &mut impl Write, encoded: &[u8], raw_iccp: &[u8]) -> io::Result<()> {
    if encoded.len() < 8 || raw_iccp_chunk_if_valid(raw_iccp).is_none() {
        return writer.write_all(encoded);
    }
    writer.write_all(&encoded[0..8])?;
    let mut pos = 8usize;
    let mut inserted = false;
    while pos + 12 <= encoded.len() {
        let Some(len) = read_be_u32(encoded, pos).map(|v| v as usize) else {
            break;
        };
        let Some(end) = pos.checked_add(12).and_then(|v| v.checked_add(len)) else {
            break;
        };
        if end > encoded.len() {
            break;
        }
        let kind = &encoded[pos + 4..pos + 8];
        if kind == b"iCCP" {
            pos = end;
            continue;
        }
        if !inserted && (kind == b"PLTE" || kind == b"IDAT") {
            writer.write_all(raw_iccp)?;
            inserted = true;
        }
        writer.write_all(&encoded[pos..end])?;
        pos = end;
        if kind == b"IEND" {
            break;
        }
    }
    if pos < encoded.len() {
        writer.write_all(&encoded[pos..])?;
    }
    Ok(())
}

fn v_is_raw_png_chunk(v: &[u8]) -> bool {
    raw_iccp_chunk_if_valid(v).is_some()
}

fn encode_webp_preserved(
    writer: &mut impl Write,
    rgba: &RgbaImage,
    meta: &SourceMetadata,
) -> Result<(), String> {
    let mut encoder = image::codecs::webp::WebPEncoder::new_lossless(&mut *writer);
    if let Some(icc) = meta.icc.as_ref().filter(|v| !v.is_empty()) {
        let _ = ImageEncoder::set_icc_profile(&mut encoder, icc.clone());
    }
    if let Some(exif) = meta.exif_tiff.as_ref().filter(|v| v.len() >= 8) {
        let _ = ImageEncoder::set_exif_metadata(&mut encoder, exif.clone());
    }
    encoder
        .write_image(
            rgba.as_raw(),
            rgba.width(),
            rgba.height(),
            ExtendedColorType::Rgba8,
        )
        .map_err(|e| format!("WebP 编码失败：{e}"))?;
    writer.flush().map_err(|e| format!("写入文件失败：{e}"))
}

pub fn save_rotated_in_place(original: &Path, rgba: &RgbaImage) -> Result<(), String> {
    let clean_original = strip_verbatim_prefix(original);
    if !clean_original.exists() {
        return Err(format!("原文件不存在：{}", clean_original.display()));
    }
    if fs::metadata(&clean_original)
        .map(|m| m.permissions().readonly())
        .unwrap_or(false)
    {
        return Err("原文件为只读，请先取消只读属性后再保存".to_string());
    }
    let ext = clean_original
        .extension()
        .map(|e| e.to_string_lossy().to_string())
        .unwrap_or_default();
    let ext_lower = ext.to_ascii_lowercase();
    let is_bmp = ext_lower == "bmp";
    if !is_bmp {
        let _ = format_for_overwrite(&ext)?;
    }
    let meta = extract_source_metadata(&clean_original, &ext_lower);

    let parent = clean_original
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));

    let tmp_path = make_temp_path(&parent, "tmp");

    let write_result = (|| -> Result<(), String> {
        let file = File::create(&tmp_path).map_err(|e| format!("无法创建临时文件：{}", e))?;
        let mut writer = BufWriter::new(file);
        if is_bmp {
            encode_bmp_to_writer(&mut writer, rgba)?;
        } else {
            match format_for_overwrite(&ext)? {
                ExportFormat::Png => encode_png_preserved(&mut writer, rgba, &meta)?,
                ExportFormat::Jpeg { quality } => {
                    encode_jpeg_preserved(&mut writer, rgba, quality, &meta)?;
                }
                ExportFormat::WebP => encode_webp_preserved(&mut writer, rgba, &meta)?,
            }
        }
        let mut file = writer
            .into_inner()
            .map_err(|e| format!("写入缓冲失败：{}", e))?;
        file.flush().map_err(|e| format!("刷新文件缓冲失败：{}", e))?;
        file.sync_all().map_err(|e| format!("同步文件到磁盘失败：{}", e))?;
        drop(file);
        atomic_replace(&tmp_path, &clean_original)
            .map_err(|e| format!("替换原文件失败：{}", e))?;
        Ok(())
    })();

    if write_result.is_err() {
        let _ = fs::remove_file(&tmp_path);
    }
    write_result
}

fn encode_bmp_to_writer<W: Write>(mut writer: W, rgba: &RgbaImage) -> Result<(), String> {
    let rgb = flatten_onto_white(rgba);
    let encoder = image::codecs::bmp::BmpEncoder::new(&mut writer);
    encoder
        .write_image(
            rgb.as_raw(),
            rgb.width(),
            rgb.height(),
            ExtendedColorType::Rgb8,
        )
        .map_err(|e| format!("BMP 编码失败：{}", e))?;
    writer.flush().map_err(|e| format!("写入文件失败：{}", e))?;
    Ok(())
}

pub(crate) fn rename_case_only(old: &Path, target_name: &str) -> Result<PathBuf, String> {
    let parent = old
        .parent()
        .ok_or_else(|| "无法获取源文件所在目录".to_string())?;
    let final_target = parent.join(target_name);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let temp_name = match old.extension().and_then(|e| e.to_str()) {
        Some(ext) if !ext.is_empty() => {
            format!(".kv-ren-{}-{nanos}.{ext}", std::process::id())
        }
        _ => format!(".kv-ren-{}-{nanos}", std::process::id()),
    };
    let intermediate = parent.join(temp_name);
    std::fs::rename(old, &intermediate)
        .map_err(|e| format!("重命名失败（临时改名）：{e}"))?;
    if let Err(e) = std::fs::rename(&intermediate, &final_target) {
        let _ = std::fs::rename(&intermediate, old);
        return Err(format!("重命名失败：{e}"));
    }
    Ok(final_target)
}

pub(crate) fn restore_overwrite_backup(target: &Path, backup: &Path) -> Result<(), String> {
    let parent = target.parent().unwrap_or_else(|| Path::new("."));
    let ext = target
        .extension()
        .map(|e| e.to_string_lossy().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "tmp".to_string());
    static RESTORE_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let seq = RESTORE_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = parent.join(format!(".kv-restore-{}-{nanos}-{seq}.{ext}", std::process::id()));

    let write_result = (|| -> Result<(), String> {
        std::fs::copy(backup, &tmp).map_err(|e| format!("读取备份失败：{e}"))?;
        let f = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&tmp)
            .map_err(|e| format!("打开恢复临时文件失败：{e}"))?;
        f.sync_all().map_err(|e| format!("同步恢复文件失败：{e}"))?;
        drop(f);
        atomic_replace(&tmp, target).map_err(|e| format!("原子替换原文件失败：{e}"))
    })();
    if write_result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    write_result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_root() -> PathBuf {
        std::env::temp_dir().join(format!("kv-fileops-test-{}", std::process::id()))
    }

    fn setup_case(name: &str) -> PathBuf {
        let dir = test_root().join(name);
        if dir.exists() {
            fs::remove_dir_all(&dir).unwrap();
        }
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn cleanup_case(dir: &Path) {
        let _ = fs::remove_dir_all(dir);
        let _ = fs::remove_dir(test_root());
    }

    fn sample_rgba(w: u32, h: u32) -> RgbaImage {
        let mut img = RgbaImage::new(w, h);
        for (x, y, p) in img.enumerate_pixels_mut() {
            *p = image::Rgba([
                (x * 40) as u8,
                (y * 70) as u8,
                ((x + y) * 30) as u8,
                255,
            ]);
        }
        img
    }

    #[test]
    fn test_rename_normal_and_auto_extension() {
        let dir = setup_case("rename_normal");
        let old = dir.join("photo.png");
        fs::write(&old, b"hello").unwrap();

        let new_path = rename_file(&old, "new_photo").unwrap();
        assert_eq!(new_path.file_name().unwrap(), "new_photo.png");
        assert!(!old.exists());
        assert_eq!(fs::read(&new_path).unwrap(), b"hello");

        let renamed_ext = rename_file(&new_path, "next.jpg").unwrap();
        assert_eq!(renamed_ext.file_name().unwrap(), "next.jpg");
        assert!(renamed_ext.exists());

        let with_ext_name = rename_file(&renamed_ext, "another.name.jpg").unwrap();
        assert_eq!(with_ext_name.file_name().unwrap(), "another.name.jpg");
        cleanup_case(&dir);
    }

    #[test]
    fn test_rename_rejects_invalid_and_reserved() {
        let dir = setup_case("rename_invalid");
        let old = dir.join("keep.png");
        fs::write(&old, b"content").unwrap();

        for bad in ["", "   ", "a/b.png", "a\\b", "a:b", "a*b", "a?b", "a\"b", "a<b", "a>b", "a|b", "a\nb", "a.png.", "a.png ", "CON.txt", "con", "COM1.jpg", "lpt9"] {
            assert!(rename_file(&old, bad).is_err(), "should reject: {:?}", bad);
        }
        assert!(old.exists());
        cleanup_case(&dir);
    }

    #[test]
    fn test_rename_collision_and_idempotent() {
        let dir = setup_case("rename_collision");
        let a = dir.join("a.txt");
        let b = dir.join("b.txt");
        fs::write(&a, b"aaa").unwrap();
        fs::write(&b, b"bbb").unwrap();

        assert!(rename_file(&a, "b.txt").is_err());
        assert_eq!(fs::read(&a).unwrap(), b"aaa");
        assert_eq!(fs::read(&b).unwrap(), b"bbb");

        let same = rename_file(&a, "a.txt").unwrap();
        assert_eq!(same.file_name().unwrap(), "a.txt");
        assert_eq!(fs::read(&same).unwrap(), b"aaa");

        let nonexistent = rename_file(&dir.join("missing.png"), "new_name").unwrap_err();
        assert!(nonexistent.contains("源文件不存在"));
        cleanup_case(&dir);
    }

    #[test]
    fn test_export_png_jpeg_webp_roundtrip() {
        let dir = setup_case("export_roundtrip");
        let mut img = sample_rgba(5, 4);
        img.put_pixel(0, 0, image::Rgba([255, 0, 0, 0]));

        let png_path = dir.join("out.png");
        save_image_to_path(&img, &png_path, ExportFormat::Png).unwrap();
        let back_png = image::open(&png_path).unwrap().to_rgba8();
        assert_eq!(back_png.dimensions(), (5, 4));
        assert_eq!(back_png.get_pixel(2, 2), img.get_pixel(2, 2));

        let jpg_path = dir.join("out.jpg");
        save_image_to_path(&img, &jpg_path, ExportFormat::Jpeg { quality: 92 }).unwrap();
        let back_jpg = image::open(&jpg_path).unwrap().to_rgb8();
        assert_eq!(back_jpg.dimensions(), (5, 4));
        // (0,0) is fully transparent red, composited to pure white
        let p = back_jpg.get_pixel(0, 0);
        assert!(p[0] > 245 && p[1] > 245 && p[2] > 245);

        let webp_path = dir.join("out.webp");
        save_image_to_path(&img, &webp_path, ExportFormat::WebP).unwrap();
        let back_webp = image::open(&webp_path).unwrap().to_rgba8();
        assert_eq!(back_webp.dimensions(), (5, 4));
        assert_eq!(back_webp.get_pixel(2, 2), img.get_pixel(2, 2));
        assert_eq!(back_webp.get_pixel(0, 0)[3], 0);
        cleanup_case(&dir);
    }

    #[test]
    fn test_save_rotated_in_place_png_and_jpeg() {
        let dir = setup_case("in_place");
        let mut orig = RgbaImage::new(2, 3);
        let colors = [
            image::Rgba([255, 0, 0, 255]),
            image::Rgba([0, 255, 0, 255]),
            image::Rgba([0, 0, 255, 255]),
            image::Rgba([255, 255, 0, 255]),
            image::Rgba([0, 255, 255, 255]),
            image::Rgba([255, 0, 255, 255]),
        ];
        for (i, c) in colors.iter().enumerate() {
            let x = (i % 2) as u32;
            let y = (i / 2) as u32;
            orig.put_pixel(x, y, *c);
        }
        let rotated = image::imageops::rotate90(&orig);
        assert_eq!(rotated.dimensions(), (3, 2));

        let png_path = dir.join("rotate.png");
        save_image_to_path(&orig, &png_path, ExportFormat::Png).unwrap();
        save_rotated_in_place(&png_path, &rotated).unwrap();
        let back_png = image::open(&png_path).unwrap().to_rgba8();
        assert_eq!(back_png.dimensions(), (3, 2));
        for (x, y, p) in rotated.enumerate_pixels() {
            assert_eq!(back_png.get_pixel(x, y), p);
        }

        let jpg_path = dir.join("rotate.jpg");
        save_image_to_path(&orig, &jpg_path, ExportFormat::Jpeg { quality: 95 }).unwrap();
        save_rotated_in_place(&jpg_path, &rotated).unwrap();
        let back_jpg = image::open(&jpg_path).unwrap().to_rgb8();
        assert_eq!(back_jpg.dimensions(), (3, 2));
        for (x, y, expected) in rotated.enumerate_pixels() {
            let got = back_jpg.get_pixel(x, y);
            for c in 0..3 {
                assert!(
                    (got[c] as i32 - expected[c] as i32).abs() <= 12,
                    "jpg pixel mismatch at ({}, {}): got {:?}, expected {:?}",
                    x,
                    y,
                    got,
                    expected
                );
            }
        }

        let bmp_path = dir.join("rotate.bmp");
        fs::write(&bmp_path, b"dummy").unwrap();
        save_rotated_in_place(&bmp_path, &rotated).unwrap();
        assert_eq!(&fs::read(&bmp_path).unwrap()[0..2], b"BM");
        assert_eq!(image::open(&bmp_path).unwrap().to_rgba8().dimensions(), (3, 2));

        let gif_path = dir.join("rotate.gif");
        fs::write(&gif_path, b"dummy").unwrap();
        let err = save_rotated_in_place(&gif_path, &rotated).unwrap_err();
        assert_eq!(err, "当前格式不支持直接覆盖原文件，请使用「导出为」保存副本");

        for entry in fs::read_dir(&dir).unwrap() {
            let name = entry.unwrap().file_name().to_string_lossy().to_string();
            assert!(!name.ends_with(".tmp"), "leftover temp file: {}", name);
            assert!(!name.starts_with(".kv-save-"), "leftover temp file: {}", name);
        }
        cleanup_case(&dir);
    }

    fn make_test_exif_tiff() -> Vec<u8> {
        // Little-endian TIFF: IFD0 with 2 tags: Make (0x010F, ASCII "KV\0") and Orientation (0x0112, SHORT, 6).
        let mut t = Vec::new();
        t.extend_from_slice(b"II");
        t.extend_from_slice(&42u16.to_le_bytes());
        t.extend_from_slice(&8u32.to_le_bytes());
        t.extend_from_slice(&2u16.to_le_bytes());
        // Tag Make: type ASCII (2), count 3, value offset 38 (after IFD: 8 + 2 + 24 + 4 = 38)
        t.extend_from_slice(&0x010Fu16.to_le_bytes());
        t.extend_from_slice(&2u16.to_le_bytes());
        t.extend_from_slice(&3u32.to_le_bytes());
        t.extend_from_slice(&38u32.to_le_bytes());
        // Tag Orientation: type SHORT (3), count 1, value 6
        t.extend_from_slice(&0x0112u16.to_le_bytes());
        t.extend_from_slice(&3u16.to_le_bytes());
        t.extend_from_slice(&1u32.to_le_bytes());
        t.extend_from_slice(&6u16.to_le_bytes());
        t.extend_from_slice(&[0, 0]);
        t.extend_from_slice(&0u32.to_le_bytes());
        t.extend_from_slice(b"KV\0");
        t
    }

    #[test]
    fn test_overwrite_preserves_exif_gps_icc_and_png_iccp() {
        let dir = setup_case("in_place_meta");
        let exif_tiff = make_test_exif_tiff();
        let icc: Vec<u8> = (0..256u32).map(|i| (i % 251) as u8).collect();

        let img = sample_rgba(8, 6);
        let mut jpg_bytes = Vec::new();
        {
            let mut enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpg_bytes, 95);
            ImageEncoder::set_icc_profile(&mut enc, icc.clone()).unwrap();
            ImageEncoder::set_exif_metadata(&mut enc, exif_tiff.clone()).unwrap();
            let rgb = image::DynamicImage::ImageRgba8(img.clone()).into_rgb8();
            ImageEncoder::write_image(
                enc,
                rgb.as_raw(),
                rgb.width(),
                rgb.height(),
                ExtendedColorType::Rgb8,
            )
            .unwrap();
        }
        let jpg_path = dir.join("meta.jpg");
        fs::write(&jpg_path, &jpg_bytes).unwrap();

        save_rotated_in_place(&jpg_path, &img).unwrap();
        let saved_jpg = fs::read(&jpg_path).unwrap();
        let parsed = parse_jpeg_metadata(&saved_jpg);
        let saved_tiff = parsed.exif_tiff.expect("EXIF APP1 preserved");
        assert_eq!(crate::exif_meta::exif_orientation(&jpg_path), 1);
        assert!(saved_tiff.windows(3).any(|w| w == b"KV\0"), "Make tag retained");
        assert_eq!(parsed.icc.as_deref(), Some(icc.as_slice()), "ICC profile preserved byte-for-byte");

        let mut png_bytes = Vec::new();
        {
            let mut enc = image::codecs::png::PngEncoder::new(&mut png_bytes);
            ImageEncoder::set_icc_profile(&mut enc, icc.clone()).unwrap();
            ImageEncoder::set_exif_metadata(&mut enc, exif_tiff.clone()).unwrap();
            ImageEncoder::write_image(
                enc,
                img.as_raw(),
                img.width(),
                img.height(),
                ExtendedColorType::Rgba8,
            )
            .unwrap();
        }
        let png_path = dir.join("meta.png");
        fs::write(&png_path, &png_bytes).unwrap();
        let (_, orig_raw_iccp) = parse_png_iccp_chunk(&png_bytes).expect("original iCCP");
        save_rotated_in_place(&png_path, &img).unwrap();
        let saved_png = fs::read(&png_path).unwrap();
        let (_, new_raw_iccp) = parse_png_iccp_chunk(&saved_png).expect("saved iCCP");
        assert_eq!(new_raw_iccp, orig_raw_iccp, "raw iCCP chunk copied verbatim");
        assert_eq!(crate::exif_meta::exif_orientation(&png_path), 1);

        cleanup_case(&dir);
    }

    fn assert_no_leftover_temp_files(dir: &Path) {
        for entry in fs::read_dir(dir).unwrap() {
            let name = entry.unwrap().file_name().to_string_lossy().to_string();
            assert!(!name.starts_with(".kv-save-"), "leftover temp file: {name}");
        }
    }

    #[test]
    fn test_atomic_export_failure_preserves_existing_target() {
        let dir = setup_case("atomic_export");
        let img = sample_rgba(6, 5);
        let target = dir.join("existing.png");
        fs::write(&target, b"original-bytes").unwrap();

        // 目标存在且为只读时，MoveFileExW 原子替换失败也不会截断原文件。
        let mut perms = fs::metadata(&target).unwrap().permissions();
        perms.set_readonly(true);
        fs::set_permissions(&target, perms).unwrap();
        let readonly_result = save_image_to_path(&img, &target, ExportFormat::Png);
        let mut perms = fs::metadata(&target).unwrap().permissions();
        perms.set_readonly(false);
        fs::set_permissions(&target, perms).unwrap();
        if readonly_result.is_err() {
            assert_eq!(fs::read(&target).unwrap(), b"original-bytes");
        }
        fs::write(&target, b"original-bytes").unwrap();

        let dir_target = dir.join("as_directory.png");
        fs::create_dir(&dir_target).unwrap();
        fs::write(dir_target.join("keep.txt"), b"keep").unwrap();
        let err = save_image_to_path_with_icc(&img, &dir_target, ExportFormat::Png, None).unwrap_err();
        assert!(err.contains("目标路径是文件夹"), "unexpected error: {err}");
        assert_eq!(fs::read(dir_target.join("keep.txt")).unwrap(), b"keep");

        let blocker = dir.join("blocker");
        fs::write(&blocker, b"not-a-dir").unwrap();
        let err = save_image_to_path(&img, &blocker.join("out.png"), ExportFormat::Png).unwrap_err();
        assert!(!err.is_empty());
        assert_eq!(fs::read(&blocker).unwrap(), b"not-a-dir");

        save_image_to_path(&img, &target, ExportFormat::Png).unwrap();
        assert_eq!(image::open(&target).unwrap().to_rgba8().dimensions(), (6, 5));
        assert_no_leftover_temp_files(&dir);
        cleanup_case(&dir);
    }

    #[test]
    fn test_save_rotated_in_place_rejects_readonly() {
        let dir = setup_case("in_place_readonly");
        let path = dir.join("readonly.png");
        let img = sample_rgba(4, 3);
        save_image_to_path(&img, &path, ExportFormat::Png).unwrap();
        let original_bytes = fs::read(&path).unwrap();

        let mut perms = fs::metadata(&path).unwrap().permissions();
        perms.set_readonly(true);
        fs::set_permissions(&path, perms).unwrap();

        let err = save_rotated_in_place(&path, &img).unwrap_err();
        assert_eq!(err, "原文件为只读，请先取消只读属性后再保存");
        assert_eq!(fs::read(&path).unwrap(), original_bytes);

        let mut perms = fs::metadata(&path).unwrap().permissions();
        perms.set_readonly(false);
        fs::set_permissions(&path, perms).unwrap();
        cleanup_case(&dir);
    }

    fn read_icc_via_decoder(path: &Path) -> Option<Vec<u8>> {
        let mut decoder = image::ImageReader::open(path)
            .unwrap()
            .with_guessed_format()
            .unwrap()
            .into_decoder()
            .unwrap();
        ImageDecoder::icc_profile(&mut decoder).ok().flatten()
    }

    #[test]
    fn test_export_with_icc_profile() {
        let Some(srgb) = crate::icc::srgb_profile_bytes() else {
            return;
        };
        let dir = setup_case("export_icc");
        let img = sample_rgba(8, 6);

        let png_path = dir.join("icc.png");
        save_image_to_path_with_icc(&img, &png_path, ExportFormat::Png, Some(srgb.as_slice())).unwrap();
        assert_eq!(read_icc_via_decoder(&png_path).as_deref(), Some(srgb.as_slice()));

        let jpg_path = dir.join("icc.jpg");
        save_image_to_path_with_icc(
            &img,
            &jpg_path,
            ExportFormat::Jpeg { quality: 95 },
            Some(srgb.as_slice()),
        )
        .unwrap();
        assert_eq!(read_icc_via_decoder(&jpg_path).as_deref(), Some(srgb.as_slice()));

        let plain_png = dir.join("no_icc.png");
        save_image_to_path(&img, &plain_png, ExportFormat::Png).unwrap();
        assert_eq!(read_icc_via_decoder(&plain_png), None);

        assert_no_leftover_temp_files(&dir);
        cleanup_case(&dir);
    }
}
