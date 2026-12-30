use base64::Engine as _;
use image::RgbaImage;

use crate::input::Reader;
#[cfg(test)]
use std::io::Cursor;

const MAX_EMBEDDED_BYTES: u64 = 8 * 1024 * 1024;
const AI7_MARKER: &[u8] = b"%AI7_Thumbnail:";
const XMP_MARKER: &[u8] = b"xmpGImg:image>";

pub fn embedded_thumbnail(reader: &Reader) -> Option<RgbaImage> {
    let head_len = reader.len().min(4096);
    let head = reader.read_slice(0, head_len)?;
    let is_pdf_based = head.windows(5).take(1024).any(|w| w == b"%PDF-");

    if !is_pdf_based {
        if let Some(img) = ai7_thumbnail(reader, &head).or_else(|| xmp_thumbnail(reader, &head)) {
            return Some(img);
        }
    }
    None
}

fn xmp_thumbnail(reader: &Reader, _head: &[u8]) -> Option<RgbaImage> {
    let limit = reader.len().min(8 * 1024 * 1024);
    let abs_start = find_in_windows(reader, XMP_MARKER, 0, limit)?;
    let mut tail = reader.read_slice(abs_start, limit - abs_start)?;
    let close = b"</rdf:Description>";
    if let Some(end) = find_subslice(&tail, close) {
        tail.truncate(end);
    }
    let region = tail.as_slice();
    let start = find_subslice(region, XMP_MARKER)? + XMP_MARKER.len();
    let after = &region[start..];
    let end = find_subslice(after, b"</xmpGImg:image>")
        .or_else(|| find_subslice(after, b"</rdf:li>"))
        .or_else(|| find_subslice(after, b"</x:xmpmeta>"))
        .or_else(|| find_subslice(after, b"<?xpacket"))?;
    let payload = &after[..end];

    let mut b64 = Vec::with_capacity(payload.len());
    let mut i = 0;
    while i < payload.len() {
        let b = payload[i];
        if b.is_ascii_alphanumeric() || b == b'+' || b == b'/' || b == b'=' {
            b64.push(b);
            i += 1;
        } else if payload[i..].starts_with(b"&#xA;") || payload[i..].starts_with(b"&#xD;") {
            i += 5;
        } else if payload[i..].starts_with(b"&amp;") {
            b64.push(b'&');
            i += 5;
        } else if b.is_ascii_whitespace() {
            i += 1;
        } else {
            break;
        }
    }
    if b64.len() < 16 || b64.len() as u64 > MAX_EMBEDDED_BYTES * 2 {
        return None;
    }
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(&b64)
        .ok()?;
    if !bytes.starts_with(&[0xFF, 0xD8]) && !bytes.starts_with(b"\x89PNG") {
        return None;
    }
    image::load_from_memory_with_format(&bytes, guess_format(&bytes))
        .ok()
        .map(|img| img.into_rgba8())
}

fn guess_format(bytes: &[u8]) -> image::ImageFormat {
    if bytes.starts_with(b"\x89PNG") {
        image::ImageFormat::Png
    } else {
        image::ImageFormat::Jpeg
    }
}

fn find_in_windows(reader: &Reader, needle: &[u8], from: u64, limit: u64) -> Option<u64> {
    reader.find_bytes(from, limit, needle)
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn parse_ai7_dims(marker_line: &[u8]) -> Option<(u32, u32)> {
    let rest = marker_line.strip_prefix(AI7_MARKER)?;
    let mut parts = rest.split(|b| b.is_ascii_whitespace()).filter(|p| !p.is_empty());
    let w: u32 = std::str::from_utf8(parts.next()?).ok()?.parse().ok()?;
    let h: u32 = std::str::from_utf8(parts.next()?).ok()?.parse().ok()?;
    Some((w, h))
}

fn ai7_thumbnail(reader: &Reader, _head: &[u8]) -> Option<RgbaImage> {
    let search_end = reader.len().min(2 * 1024 * 1024);
    let marker_pos = reader.find_bytes(0, search_end, AI7_MARKER)?;
    let marker_end = find_crlf(reader, marker_pos, search_end)?;
    let block_header = reader.read_slice(marker_pos, marker_end - marker_pos)?;
    let begin_pos = reader.find_bytes(marker_end, search_end, b"%%BeginData")?;
    let header_end = find_crlf(reader, begin_pos, search_end)?;
    let end_marker = reader.find_bytes(header_end, search_end, b"%%EndData")?;
    let block = reader.read_slice(header_end, end_marker - header_end)?;
    if block.len() as u64 > MAX_EMBEDDED_BYTES * 2 {
        return None;
    }

    let mut hex = Vec::with_capacity(block.len() / 2);
    for line in block.split(|&b| b == b'\n' || b == b'\r') {
        let line = trim_ascii(line);
        let body = line.strip_prefix(b"%").unwrap_or(line);
        if body.is_empty() {
            continue;
        }
        if body.iter().all(|b| b.is_ascii_hexdigit()) {
            hex.extend_from_slice(body);
        } else {
            break;
        }
    }
    let (w, h) = parse_ai7_dims(&block_header)?;
    if hex.len() < 1536 {
        return None;
    }
    let mut bytes = Vec::with_capacity(hex.len() / 2);
    for pair in hex.chunks_exact(2) {
        let hi = hex_val(pair[0])?;
        let lo = hex_val(pair[1])?;
        bytes.push((hi << 4) | lo);
    }
    if bytes.len() < 772 || &bytes[768..771] != b"RLE" {
        return None;
    }
    let stream = &bytes[771..];
    let mut out: Vec<u8> = Vec::with_capacity(64 * 1024);
    let mut pos = 0usize;
    let max_pixels = 16 * 1024 * 1024;
    while pos < stream.len() && out.len() <= max_pixels {
        let b = stream[pos];
        if b == 0xFD {
            if pos + 2 >= stream.len() {
                break;
            }
            let count = usize::from(stream[pos + 1]);
            let value = stream[pos + 2];
            out.resize(out.len().saturating_add(count), value);
            pos += 3;
        } else {
            out.push(b);
            pos += 1;
        }
    }
    let palette = &bytes[..768];
    let pixels = &out[..];
    let expected = w as usize * h as usize;
    let usable = pixels.len().min(expected);
    if w == 0 || h == 0 || w > 2048 || h > 2048 || usable < expected / 2 {
        return None;
    }
    let mut rgba = RgbaImage::new(w, h);
    for y in 0..h {
        for x in 0..w {
            let idx_pos = y as usize * w as usize + x as usize;
            if idx_pos >= usable {
                break;
            }
            let idx = usize::from(pixels[idx_pos]);
            rgba.put_pixel(
                x,
                y,
                image::Rgba([palette[idx * 3], palette[idx * 3 + 1], palette[idx * 3 + 2], 255]),
            );
        }
    }
    Some(rgba)
}

fn find_crlf(reader: &Reader, from: u64, limit: u64) -> Option<u64> {
    let lf = reader.find_bytes(from, limit, b"\n");
    let cr = reader.find_bytes(from, limit, b"\r");
    match (lf, cr) {
        (Some(lf), Some(cr)) if cr + 1 == lf => Some(lf + 1),
        (Some(lf), Some(cr)) => Some(lf.min(cr) + 1),
        (Some(lf), None) => Some(lf + 1),
        (None, Some(cr)) => Some(cr + 1),
        (None, None) => None,
    }
}

fn trim_ascii(mut s: &[u8]) -> &[u8] {
    while let Some((first, rest)) = s.split_first()
        && first.is_ascii_whitespace()
    {
        s = rest;
    }
    while let Some((last, rest)) = s.split_last()
        && last.is_ascii_whitespace()
    {
        s = rest;
    }
    s
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn write_temp(bytes: &[u8]) -> std::path::PathBuf {
        let path = std::env::temp_dir().join(format!(
            "kv-thumb-ai-{}-{}.ai",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let mut f = std::fs::File::create(&path).unwrap();
        f.write_all(bytes).unwrap();
        path
    }

    #[test]
    fn ai7_palette_rle_decodes() {
        let mut palette = Vec::with_capacity(768);
        for i in 0..256u16 {
            palette.push((i % 256) as u8);
            palette.push(((i * 2) % 256) as u8);
            palette.push(((i * 3) % 256) as u8);
        }
        let mut stream = Vec::new();
        for _ in 0..128 {
            stream.extend_from_slice(&[0xFD, 64, 7]);
        }
        // 128*64 = 8192 pixels total
        let mut raw = palette;
        raw.extend_from_slice(b"RLE");
        raw.extend_from_slice(&stream);
        let hex: String = raw.iter().map(|b| format!("{b:02X}")).collect();
        let mut file = b"%!PS-Adobe-3.0\n%AI7_Thumbnail: 128 64 8\n%%BeginData: 99999 Hex Bytes\n".to_vec();
        for chunk in hex.as_bytes().chunks(64) {
            file.push(b'%');
            file.extend_from_slice(chunk);
            file.extend_from_slice(b"\r\n");
        }
        file.extend_from_slice(b"%%EndData\n%%EndComments\n");
        let path = write_temp(&file);
        let reader = Reader::from_file(&path).unwrap();
        let img = embedded_thumbnail(&reader).expect("AI7 thumb");
        assert_eq!((img.width(), img.height()), (128, 64));
        let px = img.get_pixel(10, 5).0;
        assert_eq!(px, [7, 14, 21, 255]);
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn xmp_entity_wrapped_jpeg_decodes() {
        let mut jpeg_buf = Cursor::new(Vec::new());
        let img = RgbaImage::from_pixel(16, 12, image::Rgba([200, 100, 50, 255]));
        image::DynamicImage::ImageRgba8(img)
            .write_to(&mut jpeg_buf, image::ImageFormat::Jpeg)
            .unwrap();
        let b64 = base64::engine::general_purpose::STANDARD.encode(jpeg_buf.into_inner());
        let wrapped: String = b64
            .as_bytes()
            .chunks(40)
            .map(|c| format!("{}\n", String::from_utf8_lossy(c)))
            .collect::<String>()
            .replace('\n', "&#xA;");
        let xml = format!(
            "<?xpacket begin=''?>\n<rdf:Description><xmpGImg:image>{wrapped}</xmpGImg:image></rdf:Description>\n"
        );
        let path = write_temp(xml.as_bytes());
        let reader = Reader::from_file(&path).unwrap();
        let out = embedded_thumbnail(&reader).expect("XMP thumb");
        assert_eq!((out.width(), out.height()), (16, 12));
        assert_eq!(out.get_pixel(3, 3).0[0], 200);
        std::fs::remove_file(&path).ok();
    }
}
