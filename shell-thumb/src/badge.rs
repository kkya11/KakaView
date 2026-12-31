use std::path::Path;

use image::RgbaImage;
use windows::Win32::Foundation::{COLORREF, RECT};
use windows::Win32::Graphics::Gdi::{
    ANTIALIASED_QUALITY, BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CLIP_DEFAULT_PRECIS,
    CreateCompatibleDC, CreateDIBSection, CreateFontW, DEFAULT_CHARSET, DEFAULT_PITCH,
    DIB_RGB_COLORS, DT_CENTER, DT_SINGLELINE, DT_VCENTER, DeleteDC, DeleteObject, DrawTextW,
    FF_SWISS, FW_SEMIBOLD, HGDIOBJ, OUT_DEFAULT_PRECIS, SelectObject, SetBkMode, SetTextColor,
    TRANSPARENT,
};
use windows::core::w;

pub fn badge_text_for_ext(ext: &str) -> Option<&'static str> {
    match ext.to_ascii_lowercase().as_str() {
        "psd" => Some("PSD"),
        "psb" => Some("PSB"),
        "ai" => Some("AI"),
        "pdf" => Some("PDF"),
        "eps" => Some("EPS"),
        "svg" => Some("SVG"),
        "tif" | "tiff" => Some("TIFF"),
        _ => None,
    }
}

pub fn badge_text_for_path(path: &Path) -> Option<&'static str> {
    badge_text_for_ext(&path.extension()?.to_string_lossy())
}

fn blend_pixel(px: &mut image::Rgba<u8>, src: [u8; 3], alpha: f32) {
    let sa = alpha.clamp(0.0, 1.0);
    if sa <= 0.0 {
        return;
    }
    let da = f32::from(px.0[3]) / 255.0;
    let out_a = sa + da * (1.0 - sa);
    if out_a <= 0.0 {
        *px = image::Rgba([0, 0, 0, 0]);
        return;
    }
    for i in 0..3 {
        let dc = f32::from(px.0[i]);
        let sc = f32::from(src[i]);
        px.0[i] = ((sc * sa + dc * da * (1.0 - sa)) / out_a).round().clamp(0.0, 255.0) as u8;
    }
    px.0[3] = (out_a * 255.0).round().clamp(0.0, 255.0) as u8;
}

fn badge_color(label: &str) -> [u8; 3] {
    match label {
        "PSD" => [28, 92, 168],
        "PSB" => [82, 68, 178],
        "AI" => [188, 96, 28],
        "PDF" => [192, 44, 44],
        _ => [52, 58, 68],
    }
}

struct GlyphMask {
    w: u32,
    h: u32,
    alpha: Vec<u8>,
    min_x: u32,
    max_x: u32,
    min_y: u32,
    max_y: u32,
}

fn render_glyph_mask(text: &str, font_h: i32, buf_w: u32, buf_h: u32) -> Option<GlyphMask> {
    unsafe {
        let hdc = CreateCompatibleDC(None);
        if hdc.is_invalid() {
            return None;
        }
        let font = CreateFontW(
            font_h,
            0,
            0,
            0,
            FW_SEMIBOLD.0 as i32,
            0,
            0,
            0,
            DEFAULT_CHARSET,
            OUT_DEFAULT_PRECIS,
            CLIP_DEFAULT_PRECIS,
            ANTIALIASED_QUALITY,
            DEFAULT_PITCH.0 as u32 | FF_SWISS.0 as u32,
            w!("Segoe UI"),
        );
        if font.is_invalid() {
            let _ = DeleteDC(hdc);
            return None;
        }
        let old_font = SelectObject(hdc, HGDIOBJ(font.0));

        let mut bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: buf_w as i32,
                biHeight: -(buf_h as i32),
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            bmiColors: [Default::default()],
        };
        let mut bits = std::ptr::null_mut();
        let bmp_res = CreateDIBSection(None, &mut bmi, DIB_RGB_COLORS, &mut bits, None, 0);
        let mut out = None;
        if let Ok(bmp) = bmp_res {
            if !bits.is_null() {
                let old_bmp = SelectObject(hdc, HGDIOBJ(bmp.0));
                let _ = SetBkMode(hdc, TRANSPARENT);
                let _ = SetTextColor(hdc, COLORREF(0x00FF_FFFF));
                let mut utf16: Vec<u16> = text.encode_utf16().collect();
                let mut rect = RECT {
                    left: 0,
                    top: 0,
                    right: buf_w as i32,
                    bottom: buf_h as i32,
                };
                let _ = DrawTextW(
                    hdc,
                    &mut utf16,
                    &mut rect,
                    DT_CENTER | DT_VCENTER | DT_SINGLELINE,
                );
                let len = (buf_w * buf_h) as usize;
                let raw = std::slice::from_raw_parts(bits.cast::<u8>(), len * 4);
                let alpha: Vec<u8> = (0..len).map(|i| raw[i * 4 + 2]).collect();
                let _ = SelectObject(hdc, old_bmp);

                let mut min_x = buf_w;
                let mut min_y = buf_h;
                let mut max_x = 0u32;
                let mut max_y = 0u32;
                for y in 0..buf_h {
                    for x in 0..buf_w {
                        if alpha[(y * buf_w + x) as usize] > 8 {
                            min_x = min_x.min(x);
                            min_y = min_y.min(y);
                            max_x = max_x.max(x);
                            max_y = max_y.max(y);
                        }
                    }
                }
                if max_x >= min_x && max_y >= min_y {
                    out = Some(GlyphMask {
                        w: buf_w,
                        h: buf_h,
                        alpha,
                        min_x,
                        max_x,
                        min_y,
                        max_y,
                    });
                }
            }
            let _ = DeleteObject(HGDIOBJ(bmp.0));
        }
        let _ = SelectObject(hdc, old_font);
        let _ = DeleteObject(HGDIOBJ(font.0));
        let _ = DeleteDC(hdc);
        out
    }
}

pub fn apply_badge(img: &mut RgbaImage, label: &str) {
    let (w, h) = img.dimensions();
    if w < 16 || h < 16 || label.is_empty() {
        return;
    }
    let margin = (w.min(h) / 28).clamp(2, 8);
    let max_pill_w = (w * 3 / 4).max(1).min(w - margin * 2);
    let base_font_h = ((h as f32 * 0.11).round() as i32).clamp(10, 32);

    for font_h in [base_font_h, (base_font_h * 3 / 4).max(8), (base_font_h * 3 / 5).max(8)] {
        let Some(gm) = render_glyph_mask(label, font_h, max_pill_w, 64) else {
            continue;
        };
        let glyph_w = gm.max_x - gm.min_x + 1;
        let glyph_h = gm.max_y - gm.min_y + 1;
        let pad_x = ((font_h / 2).max(4)) as u32;
        let pad_y = ((font_h / 3).max(3)) as u32;
        let pill_w = glyph_w + pad_x * 2;
        let pill_h = (glyph_h + pad_y * 2).min(h - margin * 2);
        if pill_w > max_pill_w || pill_w + margin * 2 > w || pill_h + margin * 2 > h {
            continue;
        }
        let src_cx = (gm.min_x + gm.max_x) as f32 / 2.0;
        let src_cy = (gm.min_y + gm.max_y) as f32 / 2.0;
        let bg = badge_color(label);
        let radius = pill_h as f32 * 0.36;
        let x0 = margin;
        let y0 = h - pill_h - margin;
        for py in 0..pill_h {
            for px in 0..pill_w {
                let fx = px as f32 + 0.5;
                let fy = py as f32 + 0.5;
                let qx = (fx - pill_w as f32 / 2.0).abs() - (pill_w as f32 / 2.0 - radius);
                let qy = (fy - pill_h as f32 / 2.0).abs() - (pill_h as f32 / 2.0 - radius);
                let dist = qx.max(0.0).hypot(qy.max(0.0)) + qx.min(0.0).max(qy.min(0.0)) - radius;
                let cov = (0.5 - dist).clamp(0.0, 1.0);
                let target = img.get_pixel_mut(x0 + px, y0 + py);
                if cov > 0.0 {
                    blend_pixel(target, bg, 0.88 * cov);
                }
                let sx = (px as f32 + 0.5 + (src_cx - pill_w as f32 / 2.0)).floor() as i32;
                let sy = (py as f32 + 0.5 + (src_cy - pill_h as f32 / 2.0)).floor() as i32;
                if sx >= 0 && sy >= 0 && (sx as u32) < gm.w && (sy as u32) < gm.h {
                    let ta = f32::from(gm.alpha[sy as usize * gm.w as usize + sx as usize]) / 255.0;
                    if ta > 0.0 {
                        blend_pixel(target, [255, 255, 255], ta * 0.98);
                    }
                }
            }
        }
        return;
    }
}
