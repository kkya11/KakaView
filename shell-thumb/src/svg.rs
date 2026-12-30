use std::sync::{Arc, OnceLock};

use image::RgbaImage;

use crate::input::Source;
use crate::psd::fit_thumbnail;

const MAX_SVG_BYTES: u64 = 16 * 1024 * 1024;
const MAX_RENDER_EDGE: u32 = 1024;
const MAX_RENDER_AREA: f32 = 16_000_000.0;

pub fn thumbnail(source: &Source, edge: u32) -> Option<RgbaImage> {
    let reader = source.open_reader()?;
    let len = reader.len().min(MAX_SVG_BYTES);
    let bytes = reader.read_slice(0, len)?;
    let text = String::from_utf8_lossy(&bytes);
    if !looks_like_svg(&text) {
        return None;
    }
    let opt = resvg::usvg::Options {
        font_family: "Microsoft YaHei".to_string(),
        fontdb: Arc::clone(font_db()),
        ..Default::default()
    };
    let tree = resvg::usvg::Tree::from_str(&text, &opt).ok()?;
    let size = tree.size();
    let (w, h) = (size.width().max(1.0), size.height().max(1.0));
    let target = edge.clamp(16, MAX_RENDER_EDGE) as f32;
    let mut scale = target / w.max(h);
    let area = w * h * scale * scale;
    if area > MAX_RENDER_AREA {
        scale *= (MAX_RENDER_AREA / area).sqrt();
    }
    let pw = ((w * scale).round() as u32).clamp(1, MAX_RENDER_EDGE);
    let ph = ((h * scale).round() as u32).clamp(1, MAX_RENDER_EDGE);
    let mut pixmap = resvg::tiny_skia::Pixmap::new(pw, ph)?;
    resvg::render(
        &tree,
        resvg::tiny_skia::Transform::from_scale(pw as f32 / w, ph as f32 / h),
        &mut pixmap.as_mut(),
    );
    let mut out = RgbaImage::new(pw, ph);
    for (i, px) in pixmap.pixels().iter().enumerate() {
        let c = px.demultiply();
        out.put_pixel(
            i as u32 % pw,
            i as u32 / pw,
            image::Rgba([c.red(), c.green(), c.blue(), c.alpha()]),
        );
    }
    Some(fit_thumbnail(&out, target.round() as u32))
}

fn looks_like_svg(text: &str) -> bool {
    let t = text.trim_start_matches('\u{feff}').trim_start();
    let head: String = t.chars().take(2048).collect::<String>().to_ascii_lowercase();
    head.starts_with("<svg")
        || head.starts_with("<?xml")
        || head.starts_with("<!doctype svg")
        || head.contains("<svg")
}

fn font_db() -> &'static Arc<resvg::usvg::fontdb::Database> {
    static FONT_DB: OnceLock<Arc<resvg::usvg::fontdb::Database>> = OnceLock::new();
    FONT_DB.get_or_init(|| {
        let mut fonts = resvg::usvg::fontdb::Database::new();
        fonts.load_system_fonts();
        Arc::new(fonts)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn svg_renders_to_requested_edge() {
        let dir = std::env::temp_dir().join(format!("kv-thumb-svg-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("sample.svg");
        std::fs::write(
            &path,
            r##"<svg xmlns="http://www.w3.org/2000/svg" width="400" height="200"><rect width="400" height="200" fill="#e02020"/></svg>"##,
        )
        .unwrap();
        let source = Source::Path(path);
        let img = thumbnail(&source, 128).expect("svg thumb");
        assert_eq!((img.width(), img.height()), (128, 64));
        let px = img.get_pixel(64, 32).0;
        assert!(px[0] > 180 && px[1] < 80 && px[2] < 80);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
