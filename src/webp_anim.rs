use std::io::BufReader;
use std::path::Path;
use std::sync::Arc;

use image::AnimationDecoder;
use image::codecs::webp::WebPDecoder;

use crate::decode::GifFrame;

const MAX_ANIM_FRAMES: usize = 200;
const MAX_ANIM_BYTES: usize = 96 * 1024 * 1024;

pub fn decode_webp_animation(path: &Path) -> Option<Vec<GifFrame>> {
    let file = std::fs::File::open(path).ok()?;
    let reader = BufReader::new(file);
    let decoder = WebPDecoder::new(reader).ok()?;
    if !decoder.has_animation() {
        return None;
    }
    let mut out = Vec::new();
    let mut total_bytes = 0usize;
    for frame in decoder.into_frames() {
        if out.len() >= MAX_ANIM_FRAMES {
            break;
        }
        let fr = match frame {
            Ok(fr) => fr,
            Err(_) => {
                if out.len() >= 2 {
                    break;
                }
                return None;
            }
        };
        let (numer, denom) = fr.delay().numer_denom_ms();
        let delay_ms = if denom == 0 {
            100
        } else {
            (u32::from(numer) / u32::from(denom)).max(20)
        };
        let img = fr.into_buffer();
        let frame_bytes = img.as_raw().len();
        if frame_bytes > MAX_ANIM_BYTES || total_bytes.saturating_add(frame_bytes) > MAX_ANIM_BYTES {
            break;
        }
        total_bytes += frame_bytes;
        out.push(GifFrame {
            image: Arc::new(img),
            delay_ms,
        });
    }
    if out.len() > 1 { Some(out) } else { None }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn static_or_invalid_webp_returns_none() {
        let dir = std::env::temp_dir().join(format!("kv-webp-anim-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();

        let static_path = dir.join("static.webp");
        let img = image::RgbaImage::from_pixel(16, 16, image::Rgba([200, 30, 40, 255]));
        img.save(&static_path).unwrap();
        assert!(decode_webp_animation(&static_path).is_none());

        let invalid_path = dir.join("invalid.webp");
        std::fs::write(&invalid_path, b"RIFF\x04\x00\x00\x00WEBP").unwrap();
        assert!(decode_webp_animation(&invalid_path).is_none());

        let missing_path = dir.join("missing.webp");
        assert!(decode_webp_animation(&missing_path).is_none());

        std::fs::remove_dir_all(&dir).ok();
    }
}
