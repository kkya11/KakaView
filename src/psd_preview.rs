//! 从 PSD/PSB 的图像资源区读取 JPEG 预览，跳过图层和合成图的像素数据。
use std::fs::File;
use std::io::{BufReader, Cursor, Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::Arc;

use image::codecs::jpeg::JpegDecoder;
use image::{DynamicImage, ImageDecoder, RgbaImage};
use rust_motion_psd::ColorMode;
use rust_motion_psd::resources::ids;

use crate::decode::{DecodedImage, FileKind, FileMeta, color_mode_name};

const MAX_RESOURCE_BYTES: u64 = 128 * 1024 * 1024;
const MAX_RESOURCES: usize = 2048;
const MAX_JPEG_BYTES: u32 = 4 * 1024 * 1024;
const MAX_PREVIEW_EDGE: u32 = 2048;
const MAX_MERGED_BYTES: u64 = 512 * 1024 * 1024;
pub(crate) const MAX_COMPOSITE_PIXELS: u64 = 64_000_000;

#[derive(Clone, Copy)]
struct Thumbnail {
    position: u64,
    length: u32,
}

pub(crate) fn embedded_preview(path: &Path) -> Option<DecodedImage> {
    let file = File::open(path).ok()?;
    let size = file.metadata().ok()?.len();
    read_preview(&mut BufReader::new(file), size)
}

/// Reads only the PSD/PSB header so callers can choose a bounded decode path
/// before allocating a full composite buffer.
pub(crate) fn dimensions(path: &Path) -> Option<(u32, u32)> {
    let mut file = File::open(path).ok()?;
    let header = read::<26>(&mut file)?;
    if &header[..4] != b"8BPS" {
        return None;
    }
    let version = u16::from_be_bytes([header[4], header[5]]);
    if !matches!(version, 1 | 2) {
        return None;
    }
    let height = u32::from_be_bytes(header[14..18].try_into().ok()?);
    let width = u32::from_be_bytes(header[18..22].try_into().ok()?);
    if width == 0 || height == 0 {
        return None;
    }
    Some((width, height))
}

fn read_preview(reader: &mut (impl Read + Seek), file_size: u64) -> Option<DecodedImage> {
    let header = read::<26>(reader)?;
    if &header[..4] != b"8BPS" {
        return None;
    }
    let max_dimension = match u16::from_be_bytes(header[4..6].try_into().ok()?) {
        1 => 30_000,
        2 => 300_000,
        _ => return None,
    };
    let channels = u16::from_be_bytes(header[12..14].try_into().ok()?);
    let height = u32::from_be_bytes(header[14..18].try_into().ok()?);
    let width = u32::from_be_bytes(header[18..22].try_into().ok()?);
    let depth = u16::from_be_bytes(header[22..24].try_into().ok()?);
    let mode = ColorMode::from_u16(u16::from_be_bytes(header[24..26].try_into().ok()?));
    if !(1..=max_dimension).contains(&width)
        || !(1..=max_dimension).contains(&height)
        || !(1..=56).contains(&channels)
        || !matches!(depth, 1 | 8 | 16 | 32)
    {
        return None;
    }

    // Both PSD and PSB use 32-bit lengths for color mode data and image resources.
    let resource_section = 30 + u64::from(u32::from_be_bytes(read(reader)?));
    if resource_section + 4 > file_size {
        return None;
    }
    if resource_section != 30 {
        reader.seek(SeekFrom::Start(resource_section)).ok()?;
    }
    let resources_size = u64::from(u32::from_be_bytes(read(reader)?));
    let mut position = resource_section + 4;
    let end = position + resources_size;
    if end > file_size || resources_size > MAX_RESOURCE_BYTES {
        return None;
    }

    let mut current = None;
    let mut legacy = None;
    let mut icc_present = false;
    let mut dpi = String::new();
    for _ in 0..MAX_RESOURCES {
        if position == end {
            break;
        }
        // 4-byte signature, 2-byte id, even-padded Pascal name, 4-byte length.
        if end - position < 12 {
            return None;
        }
        let tag = read::<7>(reader)?;
        let id = u16::from_be_bytes([tag[4], tag[5]]);
        let name_tail = u64::from(tag[6]).saturating_add(2) & !1;
        let length_position = position + 6 + name_tail;
        let data_position = length_position + 4;
        if data_position > end {
            return None;
        }
        reader.seek_relative(name_tail as i64 - 1).ok()?;
        let length = u32::from_be_bytes(read(reader)?);
        let padded_length = (u64::from(length) + 1) & !1;
        let next = data_position + padded_length;
        if next > end {
            return None;
        }

        let mut consumed = 0;
        if &tag[..4] == b"8BIM" {
            let thumbnail = Thumbnail {
                position: data_position,
                length,
            };
            match id {
                ids::THUMBNAIL if current.is_none() => current = Some(thumbnail),
                ids::THUMBNAIL_PS4 if legacy.is_none() => legacy = Some(thumbnail),
                ids::ICC_PROFILE if length > 0 => icc_present = true,
                ids::RESOLUTION_INFO if length >= 16 => {
                    let horizontal = u32::from_be_bytes(read(reader)?);
                    dpi = format!("{:.0} DPI", f64::from(horizontal) / 65_536.0);
                    consumed = 4;
                }
                _ => {}
            }
        }
        reader
            .seek_relative((padded_length - consumed) as i64)
            .ok()?;
        position = next;
    }
    if position != end {
        return None;
    }

    let canvas = (width, height);
    let rgba = current
        .and_then(|block| decode_jpeg_thumbnail(reader, block, canvas))
        .or_else(|| legacy.and_then(|block| decode_raw_thumbnail(reader, block, canvas)))?;
    Some(DecodedImage {
        rgba: Arc::new(rgba),
        meta: FileMeta {
            width,
            height,
            page_count: 1,
            color_mode: color_mode_name(mode).into(),
            bit_depth: format!("{depth} 位/通道"),
            channels,
            dpi,
            icc_present,
            // Photoshop saves a flattened RGB JPEG. Its colors and background are approximate.
            extra: "内嵌 JPEG 预览 · 色彩及透明度以完整图为准".into(),
            ..FileMeta::default()
        },
        kind: FileKind::Psd,
        layers: Vec::new(),
        gif_frames: Vec::new(),
    })
}

fn read<const N: usize>(reader: &mut impl Read) -> Option<[u8; N]> {
    let mut bytes = [0; N];
    reader.read_exact(&mut bytes).ok()?;
    Some(bytes)
}

fn decode_jpeg_thumbnail(
    reader: &mut (impl Read + Seek),
    block: Thumbnail,
    (source_width, source_height): (u32, u32),
) -> Option<RgbaImage> {
    let payload_length = block.length.checked_sub(28)?;
    reader.seek(SeekFrom::Start(block.position)).ok()?;
    let header = read::<28>(reader)?;
    let word = |offset| -> Option<u32> {
        Some(u32::from_be_bytes(
            header.get(offset..offset + 4)?.try_into().ok()?,
        ))
    };
    let (width, height, jpeg_length) = (word(4)?, word(8)?, word(20)?);
    let scaled_width = u64::from(width) * u64::from(source_height);
    let scaled_height = u64::from(height) * u64::from(source_width);
    if word(0)? != 1 // Adobe's JPEG format code
        || header[24..28] != [0, 24, 0, 1] // 24 bits, one plane
        || !(2..=MAX_JPEG_BYTES.min(payload_length)).contains(&jpeg_length)
        || !(1..=MAX_PREVIEW_EDGE).contains(&width)
        || !(1..=MAX_PREVIEW_EDGE).contains(&height)
        || scaled_width.abs_diff(scaled_height) * 20 > scaled_width.max(scaled_height)
    {
        return None;
    }

    let mut jpeg = vec![0; jpeg_length as usize];
    reader.read_exact(&mut jpeg).ok()?;
    let decoder = JpegDecoder::new(Cursor::new(jpeg)).ok()?;
    if decoder.dimensions() != (width, height) {
        return None;
    }
    Some(DynamicImage::from_decoder(decoder).ok()?.into_rgba8())
}

fn decode_raw_thumbnail(
    reader: &mut (impl Read + Seek),
    block: Thumbnail,
    (source_width, source_height): (u32, u32),
) -> Option<RgbaImage> {
    let payload_length = block.length.checked_sub(28)?;
    reader.seek(SeekFrom::Start(block.position)).ok()?;
    let header = read::<28>(reader)?;
    let word = |offset| -> Option<u32> {
        Some(u32::from_be_bytes(
            header.get(offset..offset + 4)?.try_into().ok()?,
        ))
    };
    let (width, height, row_bytes) = (word(4)?, word(8)?, word(12)?);
    let byte_count = row_bytes.checked_mul(height)?;
    let min_row_bytes = width.checked_mul(3)?;
    let scaled_width = u64::from(width) * u64::from(source_height);
    let scaled_height = u64::from(height) * u64::from(source_width);
    if word(0)? != 0 // Photoshop 4 raw BGR format
        || header[24..28] != [0, 24, 0, 1]
        || !(1..=MAX_PREVIEW_EDGE).contains(&width)
        || !(1..=MAX_PREVIEW_EDGE).contains(&height)
        || row_bytes < min_row_bytes
        || row_bytes - min_row_bytes > 3
        || byte_count != word(16)?
        || !matches!(word(20)?, 0) && word(20)? != byte_count
        || byte_count > payload_length
        || scaled_width.abs_diff(scaled_height) * 20 > scaled_width.max(scaled_height)
    {
        return None;
    }

    let mut raw = vec![0; byte_count as usize];
    reader.read_exact(&mut raw).ok()?;
    let mut rgba = RgbaImage::new(width, height);
    let stride = row_bytes as usize;
    for y in 0..height as usize {
        for x in 0..width as usize {
            let source = y * stride + x * 3;
            rgba.put_pixel(
                x as u32,
                y as u32,
                image::Rgba([raw[source + 2], raw[source + 1], raw[source], 255]),
            );
        }
    }
    Some(rgba)
}

/// Decodes a PSD/PSB merged image while seeking over the potentially huge layer section.
/// Returns an error when the source's merged alpha semantics cannot be reproduced safely.
pub(crate) fn decode_composite(path: &Path, max_edge: Option<u32>) -> Result<DecodedImage, String> {
    let mut file = File::open(path).map_err(|error| format!("无法打开文件：{error}"))?;
    let file_size = file
        .metadata()
        .map_err(|error| format!("无法读取文件信息：{error}"))?
        .len();
    let header_bytes = read::<26>(&mut file).ok_or_else(|| "PSD 文件头无效".to_string())?;
    if &header_bytes[..4] != b"8BPS" {
        return Err("PSD 文件签名无效".into());
    }
    let version = u16::from_be_bytes([header_bytes[4], header_bytes[5]]);
    let (length_field_size, max_dimension) = match version {
        1 => (4usize, 30_000u32),
        2 => (8usize, 300_000u32),
        _ => return Err("不支持的 PSD 版本".into()),
    };
    let channels = u16::from_be_bytes([header_bytes[12], header_bytes[13]]);
    let height = u32::from_be_bytes(header_bytes[14..18].try_into().unwrap());
    let width = u32::from_be_bytes(header_bytes[18..22].try_into().unwrap());
    let depth = u16::from_be_bytes([header_bytes[22], header_bytes[23]]);
    let mode = ColorMode::from_u16(u16::from_be_bytes([header_bytes[24], header_bytes[25]]));
    if !(1..=max_dimension).contains(&width)
        || !(1..=max_dimension).contains(&height)
        || !(1..=56).contains(&channels)
        || !matches!(depth, 1 | 8 | 16 | 32)
        || u64::from(width) * u64::from(height) > MAX_COMPOSITE_PIXELS
    {
        return Err("PSD 文件头中的尺寸或通道数无效".into());
    }

    let color_data_size = u64::from(u32::from_be_bytes(
        read::<4>(&mut file).ok_or_else(|| "PSD 色彩数据长度无效".to_string())?,
    ));
    let color_data_end = file
        .stream_position()
        .map_err(|error| format!("无法定位 PSD 色彩数据：{error}"))?
        .checked_add(color_data_size);
    if color_data_size > MAX_RESOURCE_BYTES || color_data_end.is_none_or(|end| end > file_size) {
        return Err("PSD 色彩数据长度超出限制".into());
    }
    let mut color_data = vec![0; color_data_size as usize];
    file.read_exact(&mut color_data)
        .map_err(|error| format!("无法读取 PSD 色彩数据：{error}"))?;

    let resource_size = u64::from(u32::from_be_bytes(
        read::<4>(&mut file).ok_or_else(|| "PSD 资源区长度无效".to_string())?,
    ));
    let resource_end = file
        .stream_position()
        .map_err(|error| format!("无法定位 PSD 资源区：{error}"))?
        .checked_add(resource_size);
    if resource_size > MAX_RESOURCE_BYTES || resource_end.is_none_or(|end| end > file_size) {
        return Err("PSD 资源区长度超出限制".into());
    }
    let mut resource_data = vec![0; resource_size as usize];
    file.read_exact(&mut resource_data)
        .map_err(|error| format!("无法读取 PSD 资源区：{error}"))?;

    let layer_mask_start = file
        .stream_position()
        .map_err(|error| format!("无法定位 PSD 图层区：{error}"))?;
    let layer_mask_length = read_layer_section_length(&mut file, length_field_size)
        .ok_or_else(|| "PSD 图层区长度无效".to_string())?;
    let section_start = layer_mask_start + length_field_size as u64;
    let section_end = section_start
        .checked_add(layer_mask_length)
        .ok_or_else(|| "PSD 图层区长度溢出".to_string())?;
    if section_end > file_size {
        return Err("PSD 图层区超过文件范围".into());
    }

    let mut layer_merged_alpha = false;
    let mut has_layer_info = false;
    if layer_mask_length >= length_field_size as u64 {
        file.seek(SeekFrom::Start(section_start))
            .map_err(|error| format!("无法定位 PSD 图层信息：{error}"))?;
        let info_length = read_layer_section_length(&mut file, length_field_size)
            .ok_or_else(|| "PSD 图层信息长度无效".to_string())?;
        if info_length > 0 {
            let info_end = section_start
                .checked_add(length_field_size as u64)
                .and_then(|start| start.checked_add(info_length));
            if info_length < 2 || info_end.is_none_or(|end| end > section_end) {
                return Err("PSD 图层信息范围无效".into());
            }
            let mut count = [0; 2];
            file.read_exact(&mut count)
                .map_err(|error| format!("无法读取 PSD 图层数量：{error}"))?;
            let count = i16::from_be_bytes(count);
            if count == i16::MIN {
                return Err("PSD 图层数量无效".into());
            }
            has_layer_info = true;
            layer_merged_alpha = count < 0;
            let color_channels = mode.color_channels().unwrap_or(channels);
            if channels > color_channels && !layer_merged_alpha {
                return Err("PSD 合成透明通道标记不明确".into());
            }
        }
    }

    file.seek(SeekFrom::Start(section_end))
        .map_err(|error| format!("无法定位 PSD 合成图：{error}"))?;
    let merged_length = file_size.saturating_sub(section_end);
    if merged_length == 0 || merged_length > MAX_MERGED_BYTES {
        return Err("PSD 合成图数据超出解码范围".into());
    }
    let mut minimal_file = Vec::with_capacity(
        (header_bytes.len()
            + 8
            + color_data.len()
            + resource_data.len()
            + 2 * length_field_size
            + merged_length as usize)
            .saturating_add(1024 * 1024),
    );
    minimal_file.extend_from_slice(&header_bytes);
    minimal_file.extend_from_slice(&(color_data.len() as u32).to_be_bytes());
    minimal_file.extend_from_slice(&color_data);
    minimal_file.extend_from_slice(&(resource_data.len() as u32).to_be_bytes());
    minimal_file.extend_from_slice(&resource_data);
    if length_field_size == 4 {
        minimal_file.extend_from_slice(&0u32.to_be_bytes());
    } else {
        minimal_file.extend_from_slice(&0u64.to_be_bytes());
    }
    minimal_file.resize(minimal_file.len() + merged_length as usize, 0);
    let merged_start = minimal_file.len() - merged_length as usize;
    file.read_exact(&mut minimal_file[merged_start..])
        .map_err(|error| format!("无法读取 PSD 合成图：{error}"))?;

    let mut parsed = rust_motion_psd::PsdFile::from_bytes(&minimal_file)
        .map_err(|error| format!("PSD 合成图解析失败：{error}"))?;
    if !parsed.has_real_merged_data().unwrap_or(true) {
        return Err("PSD 未保存真实合成图".into());
    }
    if has_layer_info {
        parsed.layer_info = Some(rust_motion_psd::LayerInfo {
            merged_alpha: layer_merged_alpha,
            ..Default::default()
        });
    }
    let composite = parsed
        .composite_rgba8()
        .map_err(|error| format!("PSD 合成图解码失败：{error}"))?;
    let image = RgbaImage::from_raw(composite.width, composite.height, composite.data)
        .ok_or_else(|| "PSD 像素缓冲长度无效".to_string())?;
    let image = match max_edge {
        Some(edge) if edge > 0 && image.width().max(image.height()) > edge => {
            let longest = u64::from(image.width().max(image.height()));
            let fit = |dimension| {
                (u64::from(dimension) * u64::from(edge))
                    .div_ceil(longest)
                    .max(1) as u32
            };
            image::imageops::thumbnail(&image, fit(image.width()), fit(image.height()))
        }
        _ => image,
    };

    let (icc_present, dpi) = resource_metadata(&resource_data);
    let meta = FileMeta {
        width,
        height,
        page_count: 1,
        color_mode: color_mode_name(mode).into(),
        bit_depth: format!("{depth} 位/通道"),
        channels,
        icc_present,
        dpi,
        ..FileMeta::default()
    };
    Ok(DecodedImage {
        rgba: Arc::new(image),
        meta,
        kind: FileKind::Psd,
        layers: Vec::new(),
        gif_frames: Vec::new(),
    })
}

fn read_layer_section_length(reader: &mut impl Read, bytes: usize) -> Option<u64> {
    match bytes {
        4 => Some(u64::from(u32::from_be_bytes(read(reader)?))),
        8 => Some(u64::from_be_bytes(read(reader)?)),
        _ => None,
    }
}

fn resource_metadata(data: &[u8]) -> (bool, String) {
    let mut position = 0;
    let mut icc_present = false;
    let mut dpi = String::new();
    for _ in 0..MAX_RESOURCES {
        if data.len().saturating_sub(position) < 12 {
            break;
        }
        let Some(tag) = data.get(position..position + 4) else {
            break;
        };
        let Some(id_bytes) = data.get(position + 4..position + 6) else {
            break;
        };
        let Some(name_len) = data.get(position + 6) else {
            break;
        };
        let id = u16::from_be_bytes([id_bytes[0], id_bytes[1]]);
        let name_tail = (usize::from(*name_len) + 2) & !1;
        let Some(size_offset) = position.checked_add(6 + name_tail) else {
            break;
        };
        let Some(length_bytes) = data.get(size_offset..size_offset.saturating_add(4)) else {
            break;
        };
        let length = u32::from_be_bytes([
            length_bytes[0],
            length_bytes[1],
            length_bytes[2],
            length_bytes[3],
        ]) as usize;
        let offset = size_offset + 4;
        let Some(padded_length) = length.checked_add(1).map(|value| value & !1) else {
            break;
        };
        let Some(next) = offset.checked_add(padded_length) else {
            break;
        };
        if next > data.len() {
            break;
        }
        if tag == b"8BIM" {
            icc_present |= id == ids::ICC_PROFILE && length > 0;
            if id == ids::RESOLUTION_INFO
                && length >= 16
                && let Some(bytes) = data.get(offset..offset + 4)
            {
                dpi = format!(
                    "{:.0} DPI",
                    f64::from(u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
                        / 65_536.0
                );
            }
        }
        position = next;
    }
    (icc_present, dpi)
}
