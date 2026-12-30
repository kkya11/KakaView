use std::io::{BufReader, Read, Seek, SeekFrom};

use image::{ImageFormat, ImageReader, RgbaImage};

use crate::input::{Reader, Source};
use crate::psd::fit_thumbnail;

const MAX_IMAGE_EDGE: u32 = 30_000;
const MAX_ALLOC_BYTES: u64 = 512 * 1024 * 1024;

pub fn tiff_thumbnail(source: &Source, edge: u32) -> Option<RgbaImage> {
    let reader = source.open_reader()?;
    let mut image_reader =
        ImageReader::with_format(BufReader::new(ReaderCursor::new(reader)), ImageFormat::Tiff);
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_IMAGE_EDGE);
    limits.max_image_height = Some(MAX_IMAGE_EDGE);
    limits.max_alloc = Some(MAX_ALLOC_BYTES);
    image_reader.limits(limits);
    let img = image_reader.decode().ok()?.into_rgba8();
    Some(fit_thumbnail(&img, edge))
}

/// 把按偏移读取的 `Reader` 适配成 `image` 解码器需要的 `Read + Seek`。
struct ReaderCursor {
    reader: Reader,
    pos: u64,
}

impl ReaderCursor {
    fn new(reader: Reader) -> Self {
        Self { reader, pos: 0 }
    }
}

impl Read for ReaderCursor {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let len = self.reader.len();
        if self.pos >= len || buf.is_empty() {
            return Ok(0);
        }
        let want = (buf.len() as u64).min(len - self.pos) as usize;
        if !self.reader.read_at(self.pos, &mut buf[..want]) {
            return Err(std::io::Error::other("TIFF 读取失败"));
        }
        self.pos += want as u64;
        Ok(want)
    }
}

impl Seek for ReaderCursor {
    fn seek(&mut self, from: SeekFrom) -> std::io::Result<u64> {
        let len = self.reader.len() as i128;
        let next = match from {
            SeekFrom::Start(v) => v as i128,
            SeekFrom::Current(d) => self.pos as i128 + d as i128,
            SeekFrom::End(d) => len + d as i128,
        };
        if next < 0 || next > len {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "seek out of range",
            ));
        }
        self.pos = next as u64;
        Ok(self.pos)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tiff_decodes_and_fits_edge() {
        let dir = std::env::temp_dir().join(format!("kv-thumb-tiff-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("sample.tif");
        let img = RgbaImage::from_pixel(300, 150, image::Rgba([20, 60, 220, 255]));
        image::DynamicImage::ImageRgba8(img)
            .save_with_format(&path, ImageFormat::Tiff)
            .unwrap();
        let out = tiff_thumbnail(&Source::Path(path), 128).expect("tiff thumb");
        assert_eq!((out.width(), out.height()), (128, 64));
        assert_eq!(out.get_pixel(20, 20).0, [20, 60, 220, 255]);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
