use std::io::Cursor;

use image::codecs::jpeg::JpegDecoder;
use image::{DynamicImage, ImageDecoder, RgbaImage};
use rust_motion_psd::ColorMode;
use rust_motion_psd::resources::ids;

use crate::input::{Reader, Source};

const MAX_RESOURCE_BYTES: u64 = 64 * 1024 * 1024;
const MAX_RESOURCES: usize = 2048;
const MAX_JPEG_BYTES: u32 = 4 * 1024 * 1024;
const MAX_PREVIEW_EDGE: u32 = 2048;
const MAX_MERGED_BYTES: u64 = 256 * 1024 * 1024;
const MAX_COMPOSITE_PIXELS: u64 = 32_000_000;

#[derive(Clone, Copy)]
struct ThumbnailBlock {
    position: u64,
    length: u32,
}

pub fn thumbnail(source: &Source) -> Option<RgbaImage> {
    let reader = reader_for(source)?;
    embedded_thumbnail(&reader).or_else(|| merged_thumbnail(source))
}

fn reader_for(source: &Source) -> Option<Reader> {
    source.open_reader()
}

fn embedded_thumbnail(reader: &Reader) -> Option<RgbaImage> {
    let header_bytes = reader.read_slice(0, 26)?;
    let header = header_bytes.as_slice();
    if &header[..4] != b"8BPS" {
        return None;
    }
    let version = u16::from_be_bytes([header[4], header[5]]);
    let max_dimension = match version {
        1 => 30_000,
        2 => 300_000,
        _ => return None,
    };
    let channels = u16::from_be_bytes([header[12], header[13]]);
    let height = u32::from_be_bytes(header[14..18].try_into().ok()?);
    let width = u32::from_be_bytes(header[18..22].try_into().ok()?);
    let depth = u16::from_be_bytes(header[22..24].try_into().ok()?);
    if !(1..=max_dimension).contains(&width)
        || !(1..=max_dimension).contains(&height)
        || !(1..=56).contains(&channels)
        || !matches!(depth, 1 | 8 | 16 | 32)
    {
        return None;
    }

    let color_size = u64::from(u32::from_be_bytes(
        reader.read_slice(26, 4)?.try_into().ok()?,
    ));
    let resource_start = 30u64.checked_add(color_size)?;
    if resource_start.checked_add(4)? > reader.len() {
        return None;
    }
    let resources_size = u64::from(u32::from_be_bytes(
        reader.read_slice(resource_start, 4)?.try_into().ok()?,
    ));
    let mut position = resource_start + 4;
    let end = position.checked_add(resources_size)?;
    if end > reader.len() || resources_size > MAX_RESOURCE_BYTES {
        return None;
    }

    let mut jpeg_block = None;
    let mut raw_block = None;
    for _ in 0..MAX_RESOURCES {
        if position == end {
            break;
        }
        if end - position < 12 {
            return None;
        }
        let tag = reader.read_slice(position, 7)?;
        let id = u16::from_be_bytes([tag[4], tag[5]]);
        let name_tail = (u64::from(tag[6]) + 2) & !1;
        let length_position = position + 6 + name_tail;
        let data_position = length_position + 4;
        if data_position > end {
            return None;
        }
        let length = u32::from_be_bytes(
            reader.read_slice(length_position, 4)?.try_into().ok()?,
        );
        let padded_length = (u64::from(length) + 1) & !1;
        let next = data_position.checked_add(padded_length)?;
        if next > end {
            return None;
        }
        if &tag[..4] == b"8BIM" {
            let block = ThumbnailBlock {
                position: data_position,
                length,
            };
            if id == ids::THUMBNAIL && jpeg_block.is_none() {
                jpeg_block = Some(block);
            } else if id == ids::THUMBNAIL_PS4 && raw_block.is_none() {
                raw_block = Some(block);
            }
        }
        position = next;
    }
    if position != end {
        return None;
    }

    jpeg_block
        .and_then(|block| decode_jpeg_thumbnail(reader, block, (width, height)))
        .or_else(|| raw_block.and_then(|block| decode_raw_thumbnail(reader, block, (width, height))))
}

fn decode_jpeg_thumbnail(
    reader: &Reader,
    block: ThumbnailBlock,
    (source_width, source_height): (u32, u32),
) -> Option<RgbaImage> {
    let payload_length = block.length.checked_sub(28)?;
    let data = reader.read_slice(block.position, 28u64)?;
    let word = |offset: usize| -> Option<u32> {
        Some(u32::from_be_bytes(
            data.get(offset..offset + 4)?.try_into().ok()?,
        ))
    };
    let (width, height, jpeg_length) = (word(4)?, word(8)?, word(20)?);
    let scaled_width = u64::from(width) * u64::from(source_height);
    let scaled_height = u64::from(height) * u64::from(source_width);
    if word(0)? != 1
        || data[24..28] != [0, 24, 0, 1]
        || !(2..=MAX_JPEG_BYTES.min(payload_length)).contains(&jpeg_length)
        || !(1..=MAX_PREVIEW_EDGE).contains(&width)
        || !(1..=MAX_PREVIEW_EDGE).contains(&height)
        || scaled_width.abs_diff(scaled_height) * 20 > scaled_width.max(scaled_height)
    {
        return None;
    }
    let jpeg = reader.read_slice(block.position + 28, u64::from(jpeg_length))?;
    let decoder = JpegDecoder::new(Cursor::new(jpeg)).ok()?;
    if decoder.dimensions() != (width, height) {
        return None;
    }
    Some(DynamicImage::from_decoder(decoder).ok()?.into_rgba8())
}

fn decode_raw_thumbnail(
    reader: &Reader,
    block: ThumbnailBlock,
    (source_width, source_height): (u32, u32),
) -> Option<RgbaImage> {
    let payload_length = block.length.checked_sub(28)?;
    let data = reader.read_slice(block.position, 28u64)?;
    let word = |offset: usize| -> Option<u32> {
        Some(u32::from_be_bytes(
            data.get(offset..offset + 4)?.try_into().ok()?,
        ))
    };
    let (width, height, row_bytes) = (word(4)?, word(8)?, word(12)?);
    let byte_count = row_bytes.checked_mul(height)?;
    let min_row_bytes = width.checked_mul(3)?;
    let scaled_width = u64::from(width) * u64::from(source_height);
    let scaled_height = u64::from(height) * u64::from(source_width);
    if word(0)? != 0
        || data[24..28] != [0, 24, 0, 1]
        || !(1..=MAX_PREVIEW_EDGE).contains(&width)
        || !(1..=MAX_PREVIEW_EDGE).contains(&height)
        || row_bytes < min_row_bytes
        || row_bytes - min_row_bytes > 3
        || byte_count != word(16)?
        || word(20)? != 0 && word(20)? != byte_count
        || byte_count > payload_length
        || scaled_width.abs_diff(scaled_height) * 20 > scaled_width.max(scaled_height)
    {
        return None;
    }

    let raw = reader.read_slice(block.position + 28, u64::from(byte_count))?;
    let mut rgba = RgbaImage::new(width, height);
    let stride = row_bytes as usize;
    for y in 0..height as usize {
        for x in 0..width as usize {
            let src = y * stride + x * 3;
            rgba.put_pixel(
                x as u32,
                y as u32,
                image::Rgba([raw[src + 2], raw[src + 1], raw[src], 255]),
            );
        }
    }
    Some(rgba)
}

fn merged_thumbnail(source: &Source) -> Option<RgbaImage> {
    let reader = source.open_reader()?;
    decode_composite_scaled(&reader, 512)
}

fn decode_composite_scaled(reader: &Reader, max_edge: u32) -> Option<RgbaImage> {
    let file_size = reader.len();
    let header = reader.read_slice(0, 26)?;
    if header[..4] != *b"8BPS" {
        return None;
    }
    let version = u16::from_be_bytes([header[4], header[5]]);
    let (len_size, max_dim) = match version {
        1 => (4usize, 30_000u32),
        2 => (8usize, 300_000u32),
        _ => return None,
    };
    let channels = u16::from_be_bytes([header[12], header[13]]);
    let height = u32::from_be_bytes(header[14..18].try_into().ok()?);
    let width = u32::from_be_bytes(header[18..22].try_into().ok()?);
    let depth = u16::from_be_bytes([header[22], header[23]]);
    let mode = ColorMode::from_u16(u16::from_be_bytes([header[24], header[25]]));
    if !(1..=max_dim).contains(&width)
        || !(1..=max_dim).contains(&height)
        || !(1..=56).contains(&channels)
        || !matches!(depth, 1 | 8 | 16 | 32)
        || u64::from(width) * u64::from(height) > MAX_COMPOSITE_PIXELS
    {
        return None;
    }

    let color_size = u64::from(u32::from_be_bytes(
        reader.read_slice(26, 4)?[..4].try_into().ok()?,
    ));
    let color_start = 30u64;
    let color_end = color_start.checked_add(color_size)?;
    if color_size > MAX_RESOURCE_BYTES || color_end > file_size {
        return None;
    }
    let color_data = reader.read_slice(color_start, color_size)?;

    let res_len_bytes = reader.read_slice(color_end, 4)?;
    let res_size = u64::from(u32::from_be_bytes(res_len_bytes.try_into().ok()?));
    let res_start = color_end + 4;
    let res_end = res_start.checked_add(res_size)?;
    if res_size > MAX_RESOURCE_BYTES || res_end > file_size {
        return None;
    }
    let res_data = reader.read_slice(res_start, res_size)?;

    let layer_start = res_end;
    let layer_len = read_be_u(reader, layer_start, len_size)?;
    let section_start = layer_start + len_size as u64;
    let section_end = section_start.checked_add(layer_len)?;
    if section_end > file_size {
        return None;
    }

    let mut layer_merged_alpha = false;
    let mut has_layer_info = false;
    if layer_len >= len_size as u64 {
        let info_len = read_be_u(reader, section_start, len_size)?;
        if info_len > 0 {
            let info_end = section_start
                .checked_add(len_size as u64)?
                .checked_add(info_len)?;
            if info_len < 2 || info_end > section_end {
                return None;
            }
            let count = i16::from_be_bytes(
                reader
                    .read_slice(section_start + len_size as u64, 2)?
                    .try_into()
                    .ok()?,
            );
            if count == i16::MIN {
                return None;
            }
            has_layer_info = true;
            layer_merged_alpha = count < 0;
            let color_channels = mode.color_channels().unwrap_or(channels);
            if channels > color_channels && !layer_merged_alpha {
                return None;
            }
        }
    }

    let merged_len = file_size.saturating_sub(section_end);
    if merged_len == 0 || merged_len > MAX_MERGED_BYTES {
        return None;
    }
    let merged_data = reader.read_slice(section_end, merged_len)?;

    let mut minimal = Vec::with_capacity(
        header.len() + 8 + color_data.len() + res_data.len() + len_size + merged_data.len(),
    );
    minimal.extend_from_slice(&header);
    minimal.extend_from_slice(&(color_data.len() as u32).to_be_bytes());
    minimal.extend_from_slice(&color_data);
    minimal.extend_from_slice(&(res_data.len() as u32).to_be_bytes());
    minimal.extend_from_slice(&res_data);
    if len_size == 4 {
        minimal.extend_from_slice(&0u32.to_be_bytes());
    } else {
        minimal.extend_from_slice(&0u64.to_be_bytes());
    }
    minimal.extend_from_slice(&merged_data);
    let mut parsed = rust_motion_psd::PsdFile::from_bytes(&minimal).ok()?;
    if has_layer_info {
        parsed.layer_info = Some(rust_motion_psd::LayerInfo {
            merged_alpha: layer_merged_alpha,
            ..Default::default()
        });
    }
    let composite = parsed.composite_rgba8().ok()?;
    let image = RgbaImage::from_raw(composite.width, composite.height, composite.data)?;
    Some(fit_thumbnail(&image, max_edge))
}

fn read_be_u(reader: &Reader, offset: u64, size: usize) -> Option<u64> {
    let bytes = reader.read_slice(offset, size as u64)?;
    match size {
        4 => Some(u32::from_be_bytes(bytes.try_into().ok()?) as u64),
        8 => Some(u64::from_be_bytes(bytes.try_into().ok()?)),
        _ => None,
    }
}

pub fn fit_thumbnail(img: &RgbaImage, max_edge: u32) -> RgbaImage {
    if max_edge == 0 || img.width().max(img.height()) <= max_edge {
        return img.clone();
    }
    let longest = u64::from(img.width().max(img.height()));
    let fit = |dim: u32| (u64::from(dim) * u64::from(max_edge) / longest).max(1) as u32;
    image::imageops::thumbnail(img, fit(img.width()), fit(img.height()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn jpeg_resource_1036_is_decoded() {
        let thumb = RgbaImage::from_pixel(32, 16, image::Rgba([10, 180, 70, 255]));
        let mut jpeg = Cursor::new(Vec::new());
        image::DynamicImage::ImageRgba8(thumb)
            .write_to(&mut jpeg, image::ImageFormat::Jpeg)
            .unwrap();
        let mut block = Vec::new();
        block.extend_from_slice(&1u32.to_be_bytes());
        block.extend_from_slice(&32u32.to_be_bytes());
        block.extend_from_slice(&16u32.to_be_bytes());
        block.extend_from_slice(&96u32.to_be_bytes());
        block.extend_from_slice(&(32u32 * 16 * 3).to_be_bytes());
        let jpeg_bytes = jpeg.get_ref();
        block.extend_from_slice(&(jpeg_bytes.len() as u32).to_be_bytes());
        block.extend_from_slice(&[0, 24, 0, 1]);
        block.extend_from_slice(jpeg_bytes);
        if block.len() % 2 != 0 {
            block.push(0);
        }
        let mut res_entry = Vec::new();
        res_entry.extend_from_slice(b"8BIM");
        res_entry.extend_from_slice(&ids::THUMBNAIL.to_be_bytes());
        res_entry.push(0);
        res_entry.push(0);
        res_entry.extend_from_slice(&(block.len() as u32 - (block.len() as u32 % 2)).to_be_bytes());
        res_entry.extend_from_slice(&block);

        let mut file = Vec::new();
        file.extend_from_slice(b"8BPS");
        file.extend_from_slice(&1u16.to_be_bytes());
        file.extend_from_slice(&[0; 6]);
        file.extend_from_slice(&3u16.to_be_bytes());
        file.extend_from_slice(&64u32.to_be_bytes());
        file.extend_from_slice(&128u32.to_be_bytes());
        file.extend_from_slice(&8u16.to_be_bytes());
        file.extend_from_slice(&3u16.to_be_bytes());
        file.extend_from_slice(&0u32.to_be_bytes());
        file.extend_from_slice(&(res_entry.len() as u32).to_be_bytes());
        file.extend_from_slice(&res_entry);
        file.extend_from_slice(&0u32.to_be_bytes());

        let path = std::env::temp_dir().join(format!(
            "kv-thumb-psd-test-{}.psd",
            std::process::id()
        ));
        let mut f = std::fs::File::create(&path).unwrap();
        f.write_all(&file).unwrap();
        drop(f);
        let reader = Reader::from_file(&path).unwrap();
        let out = embedded_thumbnail(&reader).expect("embedded psd thumbnail");
        assert_eq!((out.width(), out.height()), (32, 16));
        assert!(out.get_pixel(4, 4).0[1] > 150);
        std::fs::remove_file(&path).ok();
    }
}
