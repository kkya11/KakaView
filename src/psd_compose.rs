//! PSD/PSB 图层树合成器：当合并图缺失或 `hasRealMergedData` 标记为 false 时，按图层回退合成。
//!
//! 设计要点：
//! - 空图层（如调整层、0×0 矢量层）或解码失败的单图层直接跳过，只有取消才中止整次合成。
//! - 普通图层只在其自身包围盒内做整数混合，不为每层分配整幅画布。
//! - 组混合模式为 `Normal`（Photoshop 写入 `lsct` 时组常记为 Normal 表示穿透）或 `PassThrough`
//!   且不透明度为 255 时直接透传到父画布；否则在内容非透明包围盒上隔离合成。
//! - 支持纯色填充形状层（`SoCo` + `vmsk` 矢量路径光栅化，叠加 `-2` 用户蒙版）、线性渐变填充
//!   （`GdFl`）以及剪贴蒙版（`clipping`）链。

use image::RgbaImage;
use rust_motion_psd::descriptor::Value;
use rust_motion_psd::path::VectorMaskBlock;
use rust_motion_psd::tagged::{BlockData, SectionType};
use rust_motion_psd::{BlendMode, LayerRecord, PsdFile, VersionedDescriptor};

const MAX_FILL_PIXELS: u64 = 100_000_000;
const MAX_CHAIN_PIXELS: u64 = 134_000_000;

struct LocalImage {
    img: RgbaImage,
    left: i32,
    top: i32,
}

pub fn compose_layers(
    file: &PsdFile,
    is_wanted: &dyn Fn() -> bool,
) -> Result<RgbaImage, String> {
    compose_layers_bounded(file, None, is_wanted)
}

pub fn compose_layers_bounded(
    file: &PsdFile,
    max_edge: Option<u32>,
    is_wanted: &dyn Fn() -> bool,
) -> Result<RgbaImage, String> {
    if !is_wanted() {
        return Err("已取消当前图片的解码".into());
    }
    let (doc_w, doc_h) = (u32::from(file.header.width), u32::from(file.header.height));
    let (cw, ch) = bounded_dims(doc_w, doc_h, max_edge);
    let scale = cw as f32 / doc_w.max(1) as f32;
    let tree = file.layer_tree_max_depth(64);
    let mut canvas = RgbaImage::new(cw, ch);
    compose_siblings(file, &tree, &mut canvas, scale, is_wanted)?;
    Ok(canvas)
}

pub fn compose_subtree(
    file: &PsdFile,
    root: &rust_motion_psd::LayerNode,
    is_wanted: &dyn Fn() -> bool,
) -> Result<RgbaImage, String> {
    if !is_wanted() {
        return Err("已取消当前图片的解码".into());
    }
    let doc_w = u32::from(file.header.width);
    let doc_h = u32::from(file.header.height);
    let mut canvas = RgbaImage::new(doc_w, doc_h);
    draw_node(file, root, &mut canvas, true, 1.0, is_wanted)?;
    Ok(canvas)
}

pub fn compose_subtree_bounded(
    file: &PsdFile,
    root: &rust_motion_psd::LayerNode,
    max_edge: u32,
    is_wanted: &dyn Fn() -> bool,
) -> Result<RgbaImage, String> {
    if !is_wanted() {
        return Err("已取消当前图片的解码".into());
    }
    let doc_w = u32::from(file.header.width);
    let doc_h = u32::from(file.header.height);
    let (cw, ch) = bounded_dims(doc_w, doc_h, Some(max_edge.max(1)));
    let scale = cw as f32 / doc_w.max(1) as f32;
    let mut canvas = RgbaImage::new(cw, ch);
    draw_node(file, root, &mut canvas, true, scale, is_wanted)?;
    Ok(canvas)
}

pub fn compose_selected_layers(
    file: &PsdFile,
    layer_indices: &[usize],
    max_edge: Option<u32>,
    group_opa: &std::collections::HashMap<usize, f32>,
    is_wanted: &dyn Fn() -> bool,
) -> Result<(RgbaImage, usize), String> {
    if !is_wanted() {
        return Err("已取消当前图片的解码".into());
    }
    let (doc_w, doc_h) = (u32::from(file.header.width), u32::from(file.header.height));
    let (cw, ch) = bounded_dims(doc_w, doc_h, max_edge);
    let scale = cw as f32 / doc_w.max(1) as f32;
    let selected: std::collections::HashSet<usize> = layer_indices.iter().copied().collect();
    let mut canvas = RgbaImage::new(cw, ch);
    let mut painted = 0usize;
    for idx in 0..file.layers().len() {
        if !is_wanted() {
            return Err("已取消当前图片的解码".into());
        }
        if !selected.contains(&idx) || file.layers()[idx].section_type() != SectionType::Other {
            continue;
        }
        if let Some(mut item) = render_layer(file, idx, is_wanted)? {
            let go = group_opa.get(&idx).copied().unwrap_or(1.0);
            for px in item.img.pixels_mut() {
                px[3] = (f32::from(px[3]) * go).round().clamp(0.0, 255.0) as u8;
            }
            let sw = (item.img.width() as f32 * scale).round().max(1.0) as u32;
            let sh = (item.img.height() as f32 * scale).round().max(1.0) as u32;
            if (sw, sh) != (item.img.width(), item.img.height()) {
                item.img = image::imageops::resize(
                    &item.img,
                    sw,
                    sh,
                    image::imageops::FilterType::Triangle,
                );
            }
            let ox = (item.left as f32 * scale).round() as i32;
            let oy = (item.top as f32 * scale).round() as i32;
            let x0 = ox.max(0);
            let y0 = oy.max(0);
            let x1 = (ox + item.img.width() as i32).min(canvas.width() as i32);
            let y1 = (oy + item.img.height() as i32).min(canvas.height() as i32);
            for y in y0..y1 {
                for x in x0..x1 {
                    let src = *item.img.get_pixel((x - ox) as u32, (y - oy) as u32);
                    let sa = f32::from(src[3]) / 255.0;
                    if sa <= 0.0 {
                        continue;
                    }
                    let dst = canvas.get_pixel_mut(x as u32, y as u32);
                    let da = f32::from(dst[3]) / 255.0;
                    let out_a = sa + da * (1.0 - sa);
                    for channel in 0..3 {
                        let value = (f32::from(src[channel]) * sa
                            + f32::from(dst[channel]) * da * (1.0 - sa))
                            / out_a;
                        dst[channel] = value.round().clamp(0.0, 255.0) as u8;
                    }
                    dst[3] = (out_a * 255.0).round().clamp(0.0, 255.0) as u8;
                }
            }
            painted += 1;
        }
    }
    Ok((canvas, painted))
}

fn bounded_dims(w: u32, h: u32, max_edge: Option<u32>) -> (u32, u32) {
    match max_edge.filter(|edge| *edge > 0 && w.max(h) > *edge) {
        Some(edge) => {
            let longest = u64::from(w.max(h));
            (
                (u64::from(w) * u64::from(edge) / longest).max(1) as u32,
                (u64::from(h) * u64::from(edge) / longest).max(1) as u32,
            )
        }
        None => (w, h),
    }
}

fn compose_siblings(
    file: &PsdFile,
    nodes: &[rust_motion_psd::LayerNode],
    dst: &mut RgbaImage,
    scale: f32,
    is_wanted: &dyn Fn() -> bool,
) -> Result<(), String> {
    let mut i = 0usize;
    while i < nodes.len() {
        if !is_wanted() {
            return Err("已取消当前图片的解码".into());
        }
        let rec = &file.layers()[nodes[i].index()];
        if rec.section_type() == SectionType::Other && rec.clipping != 0 {
            if let Some(base_pos) = find_base_index(file, nodes, i) {
                if i == base_pos + 1 {
                    draw_clipping_chain(file, nodes, base_pos, dst, scale, is_wanted)?;
                    while i + 1 < nodes.len() {
                        let next = &file.layers()[nodes[i + 1].index()];
                        if next.section_type() == SectionType::Other && next.clipping != 0 {
                            i += 1;
                        } else {
                            break;
                        }
                    }
                }
            } else {
                draw_node(file, &nodes[i], dst, false, scale, is_wanted)?;
            }
        } else {
            draw_node(file, &nodes[i], dst, false, scale, is_wanted)?;
        }
        i += 1;
    }
    Ok(())
}

fn find_base_index(
    file: &PsdFile,
    nodes: &[rust_motion_psd::LayerNode],
    mut pos: usize,
) -> Option<usize> {
    while pos > 0 {
        pos -= 1;
        let rec = &file.layers()[nodes[pos].index()];
        if rec.section_type() != SectionType::Other {
            return None;
        }
        if rec.clipping == 0 {
            return Some(pos);
        }
    }
    None
}

fn draw_node(
    file: &PsdFile,
    node: &rust_motion_psd::LayerNode,
    dst: &mut RgbaImage,
    selected_root: bool,
    scale: f32,
    is_wanted: &dyn Fn() -> bool,
) -> Result<(), String> {
    if !is_wanted() {
        return Err("已取消当前图片的解码".into());
    }
    let Some(rec) = file.layers().get(node.index()) else {
        return Ok(());
    };
    if rec.section_type() == SectionType::BoundingDivider {
        return Ok(());
    }
    if !selected_root && !rec.is_visible() {
        return Ok(());
    }

    if node.is_group() {
        let mode = group_blend_mode(rec);
        let passthrough = matches!(mode, BlendMode::PassThrough | BlendMode::Normal);
        if rec.opacity == 255 && passthrough {
            return compose_siblings(file, node.children(), dst, scale, is_wanted);
        }
        // 非透传组：先在输出画布分辨率独立渲染子图层树，再裁剪到非透明包围盒叠加。
        let mut group = RgbaImage::new(dst.width(), dst.height());
        compose_siblings(file, node.children(), &mut group, scale, is_wanted)?;
        let (gx, gy, cw, ch) = nonzero_bbox(&group);
        if cw == 0 || ch == 0 {
            return Ok(());
        }
        let cropped = image::imageops::crop_imm(&group, gx, gy, cw, ch).to_image();
        blend_local(
            dst,
            &cropped,
            gx as i32,
            gy as i32,
            rec.opacity,
            mode,
        );
        return Ok(());
    }

    if rec.section_type() != SectionType::Other
        || rec.adjustment(file.header.color_mode).is_some()
    {
        return Ok(());
    }
    if let Some(item) = render_layer(file, node.index(), is_wanted)? {
        blend_scaled_local(
            dst,
            &item.img,
            item.left,
            item.top,
            rec.opacity,
            rec.blend_mode,
            scale,
        );
    }
    Ok(())
}

fn draw_clipping_chain(
    file: &PsdFile,
    nodes: &[rust_motion_psd::LayerNode],
    base_pos: usize,
    dst: &mut RgbaImage,
    scale: f32,
    is_wanted: &dyn Fn() -> bool,
) -> Result<(), String> {
    let base_idx = nodes[base_pos].index();
    if !file.layers()[base_idx].is_visible() {
        return Ok(());
    }
    let mut end = base_pos + 1;
    while end < nodes.len() {
        let rec = &file.layers()[nodes[end].index()];
        if rec.section_type() != SectionType::Other || rec.clipping == 0 {
            break;
        }
        end += 1;
    }

    let Some(base_item) = render_layer(file, base_idx, is_wanted)? else {
        return Ok(());
    };
    let mut min_x = (base_item.left as f32 * scale) as i32;
    let mut min_y = (base_item.top as f32 * scale) as i32;
    let mut max_x = (((base_item.left + base_item.img.width() as i32) as f32) * scale) as i32;
    let mut max_y = (((base_item.top + base_item.img.height() as i32) as f32) * scale) as i32;
    min_x = min_x.clamp(0, dst.width() as i32);
    min_y = min_y.clamp(0, dst.height() as i32);
    max_x = max_x.clamp(0, dst.width() as i32);
    max_y = max_y.clamp(0, dst.height() as i32);
    let mut items: Vec<Option<LocalImage>> = (0..end - base_pos).map(|_| None).collect();
    items[0] = Some(base_item);

    for off in 1..items.len() {
        if !is_wanted() {
            return Err("已取消当前图片的解码".into());
        }
        let idx = nodes[base_pos + off].index();
        if !file.layers()[idx].is_visible() {
            continue;
        }
        if let Some(item) = render_layer(file, idx, is_wanted)? {
            min_x = min_x.min((item.left as f32 * scale) as i32);
            min_y = min_y.min((item.top as f32 * scale) as i32);
            max_x = max_x.max((((item.left + item.img.width() as i32) as f32) * scale) as i32);
            max_y = max_y.max((((item.top + item.img.height() as i32) as f32) * scale) as i32);
            items[off] = Some(item);
        }
    }
    min_x = min_x.clamp(0, dst.width() as i32);
    min_y = min_y.clamp(0, dst.height() as i32);
    max_x = max_x.clamp(min_x, dst.width() as i32);
    max_y = max_y.clamp(min_y, dst.height() as i32);
    if min_x >= max_x || min_y >= max_y {
        return Ok(());
    }
    let (bw, bh) = ((max_x - min_x) as u32, (max_y - min_y) as u32);
    if u64::from(bw) * u64::from(bh) > MAX_CHAIN_PIXELS {
        return Ok(());
    }

    let mut group = RgbaImage::new(bw, bh);
    let mut clip_alpha = vec![0u8; (bw * bh) as usize];
    if let Some(base) = &items[0] {
        blend_scaled_local(
            &mut group,
            &base.img,
            base.left,
            base.top,
            file.layers()[base_idx].opacity,
            file.layers()[base_idx].blend_mode,
            scale,
        );
        for py in 0..bh {
            for px in 0..bw {
                let sx = (((px as i32 + min_x) as f32 - base.left as f32 * scale) / scale) as i32;
                let sy = (((py as i32 + min_y) as f32 - base.top as f32 * scale) / scale) as i32;
                if sx >= 0
                    && sy >= 0
                    && (sx as u32) < base.img.width()
                    && (sy as u32) < base.img.height()
                {
                    clip_alpha[(py * bw + px) as usize] = base.img.get_pixel(sx as u32, sy as u32)[3];
                }
            }
        }
    }

    for (off, item) in items.iter().enumerate().skip(1) {
        let Some(item) = item else { continue };
        let mut lm = item.img.clone();
        let lw = lm.width();
        let scaled_w = (lw as f32 * scale).round().max(1.0) as u32;
        let scaled_h = (lm.height() as f32 * scale).round().max(1.0) as u32;
        if (scaled_w, scaled_h) != (lm.width(), lm.height()) {
            lm = image::imageops::resize(
                &lm,
                scaled_w,
                scaled_h,
                image::imageops::FilterType::Triangle,
            );
        }
        let ix = (item.left as f32 * scale).round() as i32 - min_x;
        let iy = (item.top as f32 * scale).round() as i32 - min_y;
        for (i, px) in lm.pixels_mut().enumerate() {
            let gx = ix + (i as u32 % scaled_w.max(1)) as i32;
            let gy = iy + (i as u32 / scaled_w.max(1)) as i32;
            let cm = if gx >= 0 && gy >= 0 && gx < bw as i32 && gy < bh as i32 {
                clip_alpha[gy as usize * bw as usize + gx as usize]
            } else {
                0
            };
            px[3] = ((u32::from(px[3]) * u32::from(cm)) / 255) as u8;
        }
        let rec = &file.layers()[nodes[base_pos + off].index()];
        blend_local(
            &mut group,
            &lm,
            ix,
            iy,
            rec.opacity,
            rec.blend_mode,
        );
    }
    blend_local(dst, &group, min_x, min_y, 255, BlendMode::Normal);
    Ok(())
}

fn nonzero_bbox(img: &RgbaImage) -> (u32, u32, u32, u32) {
    let (w, h) = (img.width(), img.height());
    let mut min_x = w;
    let mut min_y = h;
    let mut max_x = 0u32;
    let mut max_y = 0u32;
    for y in 0..h {
        for x in 0..w {
            if img.get_pixel(x, y)[3] != 0 {
                min_x = min_x.min(x);
                max_x = max_x.max(x + 1);
                min_y = min_y.min(y);
                max_y = max_y.max(y + 1);
            }
        }
    }
    if max_x <= min_x || max_y <= min_y {
        return (0, 0, 0, 0);
    }
    (min_x, min_y, max_x - min_x, max_y - min_y)
}

fn group_blend_mode(rec: &LayerRecord) -> BlendMode {
    for key in [b"lsct", b"lsdk"] {
        if let Some(block) = rec.block(key)
            && let Some(Ok(BlockData::SectionDivider(sd))) = block.parsed()
            && let Some(mode) = sd.blend_mode
        {
            return mode;
        }
    }
    rec.blend_mode
}

fn render_layer(
    file: &PsdFile,
    idx: usize,
    is_wanted: &dyn Fn() -> bool,
) -> Result<Option<LocalImage>, String> {
    if !is_wanted() {
        return Err("已取消当前图片的解码".into());
    }
    let Some(rec) = file.layers().get(idx) else {
        return Ok(None);
    };
    let (w, h) = rec.rect.size().unwrap_or((0, 0));
    let mut item = if w > 0 && h > 0 {
        let Some(layer) = file.layer(idx) else { return Ok(None) };
        let Ok(lr) = layer.rgba8() else { return Ok(None) };
        if lr.width == 0 || lr.height == 0 {
            None
        } else {
            RgbaImage::from_raw(lr.width, lr.height, lr.data).map(|img| LocalImage {
                img,
                left: lr.left,
                top: lr.top,
            })
        }
    } else {
        None
    };
    if item.is_none() {
        if let Some(s) = solid_fill_layer(file, idx) {
            item = Some(s);
        } else if let Some(g) = gradient_fill_layer(file, idx) {
            item = Some(g);
        }
    }
    if let Some(item) = item.as_mut() {
        apply_user_mask(file, idx, &mut item.img, item.left, item.top);
    }
    Ok(item)
}

fn apply_user_mask(
    file: &PsdFile,
    idx: usize,
    img: &mut RgbaImage,
    left: i32,
    top: i32,
) {
    let rec = &file.layers()[idx];
    let Some(um) = rec.layer_mask() else { return };
    if um.disabled() {
        return;
    }
    let Some(gm) = file.layer(idx).and_then(|l| l.user_mask()).and_then(|r| r.ok()) else {
        return;
    };
    let invert = um.flags & 4 != 0;
    let rel = um.flags & 1 != 0;
    let (lw, lh) = (img.width(), img.height());
    let (gw, gh) = (gm.width as i32, gm.height as i32);
    for y in 0..lh {
        let py = if rel { y as i32 - gm.top } else { top + y as i32 - gm.top };
        for x in 0..lw {
            let px = if rel { x as i32 - gm.left } else { left + x as i32 - gm.left };
            let mut v = if px >= 0 && px < gw && py >= 0 && py < gh {
                gm.data[py as usize * gm.width as usize + px as usize]
            } else {
                gm.default_value
            };
            if invert {
                v = 255 - v;
            }
            let p = img.get_pixel_mut(x, y);
            p[3] = ((u32::from(p[3]) * u32::from(v)) / 255) as u8;
        }
    }
}

#[inline]
fn blend_pixel(dp: &mut [u8], src: &[u8], sa: u32, multiply: bool) {
    if sa == 0 {
        return;
    }
    let da = u32::from(dp[3]);
    let (mut sr, mut sg, mut sb) = (u32::from(src[0]), u32::from(src[1]), u32::from(src[2]));
    if multiply {
        sr = (sr * u32::from(dp[0])) / 255;
        sg = (sg * u32::from(dp[1])) / 255;
        sb = (sb * u32::from(dp[2])) / 255;
    }
    if sa == 255 {
        dp[0] = sr as u8;
        dp[1] = sg as u8;
        dp[2] = sb as u8;
        dp[3] = 255;
        return;
    }
    // Porter-Duff source-over（非预乘），与浮点公式一致：
    // out_a = (sa*255 + da*(255-sa)) / 255，out_c = (Cs*sa*255 + Cb*da*(255-sa)) / out_a_num
    let out_a_num = sa * 255 + da * (255 - sa);
    if out_a_num == 0 {
        return;
    }
    let num_r = u64::from(sr) * u64::from(sa) * 255 + u64::from(dp[0]) * u64::from(da * (255 - sa));
    let num_g = u64::from(sg) * u64::from(sa) * 255 + u64::from(dp[1]) * u64::from(da * (255 - sa));
    let num_b = u64::from(sb) * u64::from(sa) * 255 + u64::from(dp[2]) * u64::from(da * (255 - sa));
    let denom = u64::from(out_a_num);
    let half = denom / 2;
    dp[0] = ((num_r + half) / denom).min(255) as u8;
    dp[1] = ((num_g + half) / denom).min(255) as u8;
    dp[2] = ((num_b + half) / denom).min(255) as u8;
    dp[3] = ((out_a_num + 127) / 255) as u8;
}

fn blend_scaled_local(
    dst: &mut RgbaImage,
    src: &RgbaImage,
    left: i32,
    top: i32,
    opacity: u8,
    blend: BlendMode,
    scale: f32,
) {
    if (scale - 1.0).abs() < 1e-4 {
        blend_local(dst, src, left, top, opacity, blend);
        return;
    }
    let sw = (src.width() as f32 * scale).round().max(1.0) as u32;
    let sh = (src.height() as f32 * scale).round().max(1.0) as u32;
    let resized = image::imageops::resize(src, sw, sh, image::imageops::FilterType::Triangle);
    blend_local(
        dst,
        &resized,
        (left as f32 * scale).round() as i32,
        (top as f32 * scale).round() as i32,
        opacity,
        blend,
    );
}

fn blend_local(
    dst: &mut RgbaImage,
    src: &RgbaImage,
    ox: i32,
    oy: i32,
    opacity: u8,
    blend: BlendMode,
) {
    let (dw, dh) = (dst.width() as i32, dst.height() as i32);
    let (sw, sh) = (src.width() as i32, src.height() as i32);
    let x0 = ox.max(0);
    let y0 = oy.max(0);
    let x1 = (i64::from(ox) + i64::from(sw)).clamp(0, i64::from(dw)) as i32;
    let y1 = (i64::from(oy) + i64::from(sh)).clamp(0, i64::from(dh)) as i32;
    if x1 <= x0 || y1 <= y0 || src.width() == 0 {
        return;
    }
    let multiply = blend == BlendMode::Multiply;
    let opa = u32::from(opacity);
    let dst_raw = dst.as_mut();
    let src_raw = src.as_raw();
    let w = (x1 - x0) as usize;
    for y in y0..y1 {
        let srow = ((y - oy) as usize * sw as usize + (x0 - ox) as usize) * 4;
        let drow = (y as usize * dw as usize + x0 as usize) * 4;
        for k in 0..w {
            let sp = &src_raw[srow + k * 4..srow + k * 4 + 4];
            let sa = (u32::from(sp[3]) * opa) / 255;
            if sa == 0 {
                continue;
            }
            blend_pixel(&mut dst_raw[drow + k * 4..drow + k * 4 + 4], sp, sa, multiply);
        }
    }
}

fn descriptor_double(d: &rust_motion_psd::Descriptor, key: &str) -> Option<f64> {
    match d.get(key)? {
        Value::Double(v) | Value::UnitFloat { value: v, .. } => Some(*v),
        Value::Integer(v) => Some(*v as f64),
        _ => None,
    }
}

fn as_descriptor(v: &Value) -> Option<&rust_motion_psd::Descriptor> {
    match v {
        Value::Descriptor(d) | Value::GlobalObject(d) => Some(d),
        _ => None,
    }
}

fn fill_color(rec: &LayerRecord) -> Option<[u8; 3]> {
    let b = rec.block(b"SoCo")?;
    let vd = VersionedDescriptor::from_bytes(&b.data).ok()?;
    let clr = as_descriptor(vd.descriptor.get("Clr ")?)?;
    let r = descriptor_double(clr, "Rd  ")?.round().clamp(0.0, 255.0) as u8;
    let g = descriptor_double(clr, "Grn ")?.round().clamp(0.0, 255.0) as u8;
    let bl = descriptor_double(clr, "Bl  ")?.round().clamp(0.0, 255.0) as u8;
    Some([r, g, bl])
}

fn solid_fill_layer(file: &PsdFile, idx: usize) -> Option<LocalImage> {
    let rec = &file.layers()[idx];
    let color = fill_color(rec)?;
    let mask = rec.block(b"vmsk").or_else(|| rec.block(b"vsms"))?;
    let vm = VectorMaskBlock::from_bytes(&mask.data).ok()?;
    let (dw, dh) = (f64::from(file.header.width), f64::from(file.header.height));
    let mut min_x = f64::MAX;
    let mut min_y = f64::MAX;
    let mut max_x = f64::MIN;
    let mut max_y = f64::MIN;
    let subpaths: Vec<Vec<(f64, f64)>> = vm
        .path
        .subpaths()
        .iter()
        .map(|s| {
            s.knots
                .iter()
                .map(|k| {
                    let x = k.anchor.0 * dw;
                    let y = k.anchor.1 * dh;
                    min_x = min_x.min(x);
                    max_x = max_x.max(x);
                    min_y = min_y.min(y);
                    max_y = max_y.max(y);
                    (x, y)
                })
                .collect()
        })
        .collect();
    if !min_x.is_finite() || max_x <= min_x || max_y <= min_y {
        return None;
    }
    let x0 = min_x.floor() as i32;
    let y0 = min_y.floor() as i32;
    let w = ((max_x.ceil() as i32 - x0).max(1)) as u32;
    let h = ((max_y.ceil() as i32 - y0).max(1)) as u32;
    if u64::from(w) * u64::from(h) > MAX_FILL_PIXELS {
        return None;
    }
    let mut alpha = vec![0u8; (w * h) as usize];
    for yy in 0..h {
        let py = f64::from(y0) + f64::from(yy) + 0.5;
        let mut xs = Vec::new();
        for s in &subpaths {
            let n = s.len();
            if n < 2 {
                continue;
            }
            for i in 0..n {
                let (x1, y1) = s[i];
                let (x2, y2) = s[(i + 1) % n];
                if (y1 <= py && y2 > py) || (y2 <= py && y1 > py) {
                    xs.push(x1 + (py - y1) * (x2 - x1) / (y2 - y1));
                }
            }
        }
        xs.sort_by(|a, b| a.partial_cmp(b).unwrap());
        for pair in xs.chunks_exact(2) {
            let xa = (pair[0] - f64::from(x0)).round().clamp(0.0, f64::from(w)) as u32;
            let xb = (pair[1] - f64::from(x0)).round().clamp(0.0, f64::from(w)) as u32;
            for xx in xa.min(xb)..xb.max(xa) {
                alpha[(yy * w + xx) as usize] = 255;
            }
        }
    }
    let mut img = RgbaImage::new(w, h);
    for (px, &a) in img.pixels_mut().zip(&alpha) {
        *px = image::Rgba([color[0], color[1], color[2], a]);
    }
    Some(LocalImage { img, left: x0, top: y0 })
}

fn gradient_fill_layer(file: &PsdFile, idx: usize) -> Option<LocalImage> {
    let rec = &file.layers()[idx];
    let b = rec.block(b"GdFl")?;
    let vd = VersionedDescriptor::from_bytes(&b.data).ok()?;
    let grad = as_descriptor(vd.descriptor.get("Grad")?)?;
    let Value::List(clrs) = grad.get("Clrs")? else { return None };
    let mut stops = Vec::new();
    for c in clrs {
        let cd = as_descriptor(c)?;
        let clr = as_descriptor(cd.get("Clr ")?)?;
        let r = descriptor_double(clr, "Rd  ")? as f32;
        let g = descriptor_double(clr, "Grn ")? as f32;
        let bl = descriptor_double(clr, "Bl  ")? as f32;
        let loc = match cd.get("Lctn") {
            Some(Value::Integer(v)) => *v as f32 / 4096.0,
            _ => 0.0,
        };
        stops.push((loc, [r, g, bl]));
    }
    if stops.len() < 2 {
        return None;
    }
    let angle = match vd.descriptor.get("Angl") {
        Some(Value::UnitFloat { value, .. } | Value::Double(value)) => *value as f32,
        _ => 90.0,
    };
    let mut min_x = 0.0f64;
    let mut min_y = 0.0f64;
    let mut max_x = f64::from(file.header.width);
    let mut max_y = f64::from(file.header.height);
    if let Some(vm) = rec.block(b"vmsk").or_else(|| rec.block(b"vsms")) {
        if let Ok(v) = VectorMaskBlock::from_bytes(&vm.data) {
            let mut found = false;
            for s in v.path.subpaths() {
                for k in s.knots {
                    let x = k.anchor.0 * f64::from(file.header.width);
                    let y = k.anchor.1 * f64::from(file.header.height);
                    if !found {
                        min_x = x;
                        max_x = x;
                        min_y = y;
                        max_y = y;
                        found = true;
                    } else {
                        min_x = min_x.min(x);
                        max_x = max_x.max(x);
                        min_y = min_y.min(y);
                        max_y = max_y.max(y);
                    }
                }
            }
            if found {
                min_x = min_x.floor();
                max_x = max_x.ceil();
                min_y = min_y.floor();
                max_y = max_y.ceil();
            }
        }
    }
    let w = ((max_x - min_x).max(1.0)) as u32;
    let h = ((max_y - min_y).max(1.0)) as u32;
    if u64::from(w) * u64::from(h) > MAX_FILL_PIXELS {
        return None;
    }
    let cx = w as f32 / 2.0;
    let cy = h as f32 / 2.0;
    let rad = angle.to_radians();
    let dx = rad.cos();
    let dy = -rad.sin();
    let half_proj = (cx * dx.abs() + cy * dy.abs()).max(1.0);
    let mut img = RgbaImage::new(w, h);
    for y in 0..h {
        for x in 0..w {
            let t = (((x as f32 + 0.5 - cx) * dx + (y as f32 + 0.5 - cy) * dy) / (2.0 * half_proj) + 0.5)
                .clamp(0.0, 1.0);
            let mut col = stops.last().unwrap().1;
            for s in stops.windows(2) {
                let (t0, c0) = s[0];
                let (t1, c1) = s[1];
                if t >= t0 && t <= t1.max(t0 + 1e-6) {
                    let u = ((t - t0) / (t1 - t0).max(1e-6)).clamp(0.0, 1.0);
                    col = [
                        c0[0] + (c1[0] - c0[0]) * u,
                        c0[1] + (c1[1] - c0[1]) * u,
                        c0[2] + (c1[2] - c0[2]) * u,
                    ];
                    break;
                }
            }
            img.put_pixel(x, y, image::Rgba([col[0] as u8, col[1] as u8, col[2] as u8, 255]));
        }
    }
    Some(LocalImage { img, left: min_x as i32, top: min_y as i32 })
}


#[cfg(test)]
mod tests {
    use super::*;
    use rust_motion_psd::builder::{LayerSpec, MaskSpec, PixelData};
    use rust_motion_psd::path::{PathData, PsdKnot, PsdSubpath};
    use rust_motion_psd::{ColorMode, Compression, Descriptor, PsdBuilder, Rect, TaggedBlock};

    fn solid_px(w: u32, h: u32, rgba: [u8; 4]) -> PixelData {
        let mut v = Vec::with_capacity((w * h * 4) as usize);
        for _ in 0..w * h {
            v.extend_from_slice(&rgba);
        }
        PixelData::Rgba8(v)
    }

    fn write_fixture(name: &str, builder: &PsdBuilder) -> std::path::PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let p = std::env::temp_dir()
            .join(format!("kv-psd-comp-{name}-{}-{nanos}.psd", std::process::id()));
        std::fs::write(&p, builder.to_bytes().unwrap()).unwrap();
        p
    }

    fn rect_path(l: f64, t: f64, r: f64, b: f64) -> PathData {
        let knot = |x, y| PsdKnot { linked: false, pre: (x, y), anchor: (x, y), post: (x, y) };
        PathData::from_subpaths(
            &[PsdSubpath {
                closed: true,
                operation: 1,
                knots: vec![knot(l, t), knot(r, t), knot(r, b), knot(l, b)],
            }],
            false,
        )
    }

    fn soco_block(color: [u8; 3]) -> TaggedBlock {
        let clr = Descriptor::new("RGBC")
            .with("Rd  ", Value::Double(f64::from(color[0])))
            .with("Grn ", Value::Double(f64::from(color[1])))
            .with("Bl  ", Value::Double(f64::from(color[2])));
        let desc = Descriptor::new("null").with("Clr ", Value::Descriptor(clr));
        TaggedBlock::new(*b"SoCo", VersionedDescriptor::new(desc).to_bytes())
    }

    fn vector_mask_block(l: f64, t: f64, r: f64, b: f64) -> TaggedBlock {
        let vm = VectorMaskBlock { version: 3, flags: 0, path: rect_path(l, t, r, b) };
        TaggedBlock::new(*b"vmsk", vm.to_bytes())
    }

    #[test]
    fn empty_vector_layer_does_not_abort_and_soco_shape_is_drawn() {
        let mut b = PsdBuilder::new(64, 64).compression(Compression::Rle);
        b.push_layer(LayerSpec::new("empty", 0, 0, 0, 0, PixelData::Rgba8(vec![])));
        let mut shape = LayerSpec::new("shape", 0, 0, 0, 0, PixelData::Rgba8(vec![]));
        shape.extra_blocks.push(soco_block([200, 40, 60]));
        shape.extra_blocks.push(vector_mask_block(0.0, 0.0, 0.5, 0.5));
        b.push_layer(shape);
        let path = write_fixture("soco", &b);
        crate::psd_layer_cache::clear_cache();

        let full = crate::decode::decode_psd_cancellable_with_limit(&path, true, Some(256), || true).unwrap();
        assert_eq!(full.rgba.get_pixel(8, 8).0, [200, 40, 60, 255]);
        assert_eq!(full.rgba.get_pixel(40, 8).0[3], 0);

        // Also verify via decode_psd_cancellable_with_limit with max_edge limit.
        let scaled = crate::decode::decode_psd_cancellable_with_limit(&path, false, Some(32), || true).unwrap();
        assert_eq!(scaled.rgba.width(), 32);
        assert_eq!(scaled.rgba.get_pixel(4, 4).0, [200, 40, 60, 255]);

        crate::psd_layer_cache::clear_cache();
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn clipping_multiply_mask_and_group_opacity() {
        let mut b = PsdBuilder::new(64, 64).compression(Compression::Rle);
        b.push_layer(LayerSpec::new("base", 0, 0, 64, 64, solid_px(64, 64, [100, 100, 100, 255])));
        let mut mult = LayerSpec::new("mult", 0, 0, 0, 0, PixelData::Rgba8(vec![]));
        mult.blend_mode = BlendMode::Multiply;
        mult.opacity = 128;
        mult.extra_blocks.push(soco_block([0, 0, 0]));
        mult.extra_blocks.push(vector_mask_block(0.0, 0.0, 0.5, 1.0));
        b.push_layer(mult);

        b.push_layer(LayerSpec::new("clipbase", 32, 32, 16, 16, solid_px(16, 16, [0, 0, 200, 255])));
        let mut clip = LayerSpec::new("clip", 24, 24, 32, 32, solid_px(32, 32, [255, 0, 0, 255]));
        clip.clipping = true;
        b.push_layer(clip);

        let mut g = rust_motion_psd::GroupSpec::new("iso");
        g.blend_mode = BlendMode::Normal;
        g.opacity = 128;
        b.begin_group(g);
        b.push_layer(LayerSpec::new("inside", 0, 32, 8, 8, solid_px(8, 8, [0, 255, 0, 255])));
        b.end_group().unwrap();

        let path = write_fixture("clip", &b);
        crate::psd_layer_cache::clear_cache();
        let f = rust_motion_psd::PsdFile::from_bytes(&std::fs::read(&path).unwrap()).unwrap();
        let img = compose_layers(&f, &|| true).unwrap();

        assert!(img.get_pixel(8, 8).0[0].abs_diff(50) <= 2, "got {:?}", img.get_pixel(8, 8).0);
        assert_eq!(img.get_pixel(60, 4).0, [100, 100, 100, 255]);

        let gp = img.get_pixel(2, 34).0;
        assert_eq!(gp[3], 255);
        assert!(gp[1] > 150, "green channel should be high: {gp:?}");
        // 背景先被左侧 Multiply 压暗到 ~50，再叠 alpha=128/255 的绿色：红通道 ≈ 50*(127/255) ≈ 25。
        assert!(gp[0].abs_diff(25) <= 2, "group opacity not applied on red: {gp:?}");

        assert_ne!(img.get_pixel(26, 36).0, [255, 0, 0, 255], "clipped layer escaped base");
        assert_eq!(img.get_pixel(36, 36).0[0], 255);
        assert!(img.get_pixel(36, 36).0[2] < 20);

        crate::psd_layer_cache::clear_cache();
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn cancellation_aborts() {
        let mut b = PsdBuilder::new(16, 16).compression(Compression::Rle);
        b.push_layer(LayerSpec::new("l", 0, 0, 16, 16, solid_px(16, 16, [10, 20, 30, 255])));
        let path = write_fixture("cancel", &b);
        let f = rust_motion_psd::PsdFile::from_bytes(&std::fs::read(&path).unwrap()).unwrap();
        assert!(compose_layers(&f, &|| false).is_err());
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn blend_local_matches_float_source_over() {
        for sa in [0u32, 1, 50, 128, 200, 254, 255] {
            for da in [0u32, 1, 50, 128, 200, 254, 255] {
                let mut dst = RgbaImage::from_pixel(1, 1, image::Rgba([40, 90, 170, da as u8]));
                let src = RgbaImage::from_pixel(1, 1, image::Rgba([210, 60, 30, sa as u8]));
                blend_local(&mut dst, &src, 0, 0, 255, BlendMode::Normal);
                let saf = sa as f32 / 255.0;
                let daf = da as f32 / 255.0;
                let out_a = saf + daf * (1.0 - saf);
                let got = dst.get_pixel(0, 0).0;
                assert!((f32::from(got[3]) - out_a * 255.0).abs() <= 1.0);
                if out_a > 0.0 {
                    for (c, (s, b)) in [(210.0f32, 40.0f32), (60.0, 90.0), (30.0, 170.0)].into_iter().enumerate() {
                        let want = (s * saf + b * daf * (1.0 - saf)) / out_a;
                        assert!((f32::from(got[c]) - want).abs() <= 1.5);
                    }
                }
            }
        }
    }

    #[test]
    fn user_mask_scales_layer_alpha() {
        let mut b = PsdBuilder::new(16, 16).color_mode(ColorMode::Grayscale).compression(Compression::Rle);
        let mut l = LayerSpec::new(
            "g",
            0,
            0,
            16,
            16,
            PixelData::GrayA8((0..256).flat_map(|_| [128u8, 255]).collect()),
        );
        l.mask = Some(MaskSpec {
            rect: Rect::from_xywh(0, 0, 8, 16),
            data: vec![255; 128],
            default_color: 0,
            disabled: false,
        });
        b.push_layer(l);
        let path = write_fixture("graymask", &b);
        let f = rust_motion_psd::PsdFile::from_bytes(&std::fs::read(&path).unwrap()).unwrap();
        let img = compose_layers(&f, &|| true).unwrap();
        assert_eq!(img.get_pixel(4, 4).0, [128, 128, 128, 255]);
        assert_eq!(img.get_pixel(12, 4).0[3], 0);
        let _ = std::fs::remove_file(path);
    }
}
