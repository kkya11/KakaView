use std::path::{Path, PathBuf};

use kakaview_core::decode::FileKind;
use kakaview_core::icons::{self, Icon};
use kakaview_core::state::{ThumbKey, ThumbStripMode};
use kakaview_core::{platform, theme, widgets};

use eframe::egui::{
    self, Align2, Color32, CornerRadius, CursorIcon, FontId, Frame, Id, Margin, Rect, Sense,
    Stroke, StrokeKind, TextureHandle, Ui, pos2, vec2,
};

const DRAWER_RADIUS: u8 = 12;
const ROW_H: f32 = 62.0;
const THUMB_SIZE: egui::Vec2 = vec2(72.0, 50.0);
const THUMB_PREFETCH_MARGIN: f32 = 4.0 * (ROW_H + 4.0);

fn thumb_in_prefetch_range(ui: &Ui, row: Rect) -> bool {
    ui.clip_rect()
        .expand2(vec2(0.0, THUMB_PREFETCH_MARGIN))
        .intersects(row)
}

fn drawer_tooltip(resp: egui::Response, text: &str, shortcut: &str) -> egui::Response {
    if egui::Popup::is_any_open(&resp.ctx) || widgets::menu_keyboard_active(&resp.ctx) {
        return resp;
    }
    widgets::tooltip(resp, text, shortcut)
}

fn cover_uv(img_w: f32, img_h: f32, dst_w: f32, dst_h: f32) -> egui::Rect {
    if img_w <= 0.0 || img_h <= 0.0 || dst_w <= 0.0 || dst_h <= 0.0 {
        return egui::Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0));
    }
    let img_aspect = img_w / img_h;
    let dst_aspect = dst_w / dst_h;
    if img_aspect > dst_aspect {
        let u = dst_aspect / img_aspect;
        egui::Rect::from_min_max(pos2((1.0 - u) * 0.5, 0.0), pos2(1.0 - (1.0 - u) * 0.5, 1.0))
    } else {
        let v = img_aspect / dst_aspect;
        egui::Rect::from_min_max(pos2(0.0, (1.0 - v) * 0.5), pos2(1.0, 1.0 - (1.0 - v) * 0.5))
    }
}

fn paint_thumb_box(
    painter: &egui::Painter,
    rect: Rect,
    tex: Option<&TextureHandle>,
    failed: bool,
    hovered: bool,
    pal: &kakaview_core::theme::Palette,
) {
    if tex.is_none() && failed {
        let bg = if hovered {
            pal.surface_hover
        } else {
            pal.chip_bg
        };
        painter.rect_filled(rect, CornerRadius::same(5), bg);
        painter.rect_stroke(
            rect,
            CornerRadius::same(5),
            Stroke::new(1.0, pal.border.gamma_multiply(0.6)),
            StrokeKind::Inside,
        );
        icons::draw(
            painter,
            Icon::Info,
            rect.center(),
            16.0,
            if hovered { pal.muted } else { pal.faint },
        );
        return;
    }
    painter.rect_filled(rect, CornerRadius::same(5), pal.thumb_placeholder);
    if let Some(tex) = tex {
        let ts = tex.size_vec2();
        let uv = cover_uv(ts.x, ts.y, rect.width(), rect.height());
        let p = painter.with_clip_rect(rect);
        p.image(tex.id(), rect, uv, Color32::WHITE);
    } else {
        icons::draw(painter, Icon::Image, rect.center(), 18.0, pal.faint);
    }
}

fn paint_selection_rect(
    painter: &egui::Painter,
    rect: Rect,
    alpha: f32,
    pal: &kakaview_core::theme::Palette,
) {
    if alpha <= 0.01 {
        return;
    }
    painter.rect_filled(
        rect,
        CornerRadius::same(9),
        pal.surface_active.gamma_multiply(alpha),
    );
    painter.rect_stroke(
        rect,
        CornerRadius::same(9),
        Stroke::new(1.0, pal.glass_stroke.gamma_multiply(alpha)),
        StrokeKind::Inside,
    );
}

fn paint_row_bg(
    painter: &egui::Painter,
    rect: Rect,
    selected: bool,
    hovered: bool,
    pal: &kakaview_core::theme::Palette,
) {
    if selected {
        paint_selection_rect(painter, rect, 1.0, pal);
    } else if hovered {
        painter.rect_filled(rect, CornerRadius::same(9), pal.surface_hover);
    }
}

fn close_button(
    ui: &mut Ui,
    rect: Rect,
    tip_text: &str,
    shortcut: &str,
    pal: &kakaview_core::theme::Palette,
) -> bool {
    let resp = ui.interact(
        rect,
        Id::new(("overlay-drawer-close", tip_text)),
        Sense::click(),
    );
    if resp.hovered() {
        ui.painter()
            .rect_filled(rect, CornerRadius::same(8), pal.surface_hover);
    }
    icons::draw(
        ui.painter(),
        Icon::Close,
        rect.center(),
        15.0,
        if resp.hovered() { pal.ink } else { pal.muted },
    );
    let _ = drawer_tooltip(resp.clone(), tip_text, shortcut);
    resp.clicked()
}

fn ellipsize_middle(painter: &egui::Painter, text: &str, font: FontId, max_w: f32) -> String {
    let text_w = |s: &str| {
        painter
            .layout_no_wrap(s.to_owned(), font.clone(), Color32::PLACEHOLDER)
            .size()
            .x
    };
    if text_w(text) <= max_w {
        return text.to_owned();
    }
    let chars: Vec<char> = text.chars().collect();
    let len = chars.len();
    if len <= 6 || max_w < 28.0 {
        return super::ellipsize_text(painter, text, font, max_w);
    }
    let head_budget = (len * 55 / 100).max(1);
    let tail_budget = (len * 35 / 100).max(1).min(len.saturating_sub(2));
    let (mut head, mut tail) = (head_budget.min(len - 2), tail_budget);
    while head + tail >= 2
        && text_w(&format!(
            "{}…{}",
            chars[..head].iter().collect::<String>(),
            chars[len - tail..].iter().collect::<String>()
        )) > max_w
    {
        if head > tail {
            head -= 1;
        } else {
            tail -= 1;
        }
    }
    while head > 0
        && text_w(&format!(
            "{}…{}",
            chars[..head].iter().collect::<String>(),
            chars[len - tail..].iter().collect::<String>()
        )) > max_w
    {
        head -= 1;
    }
    let head_str: String = chars[..head].iter().collect();
    let tail_str: String = chars[len - tail..].iter().collect();
    let candidate = format!("{head_str}…{tail_str}");
    if text_w(&candidate) <= max_w {
        candidate
    } else {
        super::ellipsize_text(painter, text, font, max_w)
    }
}

fn draw_empty_list_hint(
    ui: &mut Ui,
    rect: Rect,
    icon: Icon,
    message: &str,
    clear_id: Option<Id>,
) -> bool {
    let pal = theme::active_palette();
    let mut top = rect.min.y + (rect.height() - 96.0).max(12.0) * 0.5;
    icons::draw(
        ui.painter(),
        icon,
        pos2(rect.center().x, top + 14.0),
        26.0,
        pal.faint,
    );
    top += 40.0;
    let msg_font = theme::font_regular(11.5);
    let msg_short = super::ellipsize_text(
        ui.painter(),
        message,
        msg_font.clone(),
        (rect.width() - 16.0).max(40.0),
    );
    ui.painter().text(
        pos2(rect.center().x, top + 8.0),
        Align2::CENTER_CENTER,
        msg_short,
        msg_font,
        pal.muted,
    );
    if let Some(btn_id) = clear_id {
        let mut btn_ui = ui.new_child(egui::UiBuilder::new().max_rect(Rect::from_center_size(
            pos2(rect.center().x, top + 52.0),
            vec2(120.0, 28.0),
        )));
        let mut clicked = false;
        btn_ui.with_layout(
            egui::Layout::top_down_justified(egui::Align::Center),
            |ui| {
                let b = widgets::Button::new("清除筛选")
                    .variant(widgets::ButtonVariant::Secondary)
                    .size(widgets::ButtonSize::Sm)
                    .full_width(true)
                    .show(ui, btn_id);
                if b.clicked() {
                    clicked = true;
                }
            },
        );
        return clicked;
    }
    false
}

fn draw_fav_filter_button(
    ui: &mut Ui,
    id: Id,
    fav: &mut bool,
    pal: &kakaview_core::theme::Palette,
) -> bool {
    let width = 64.0;
    let (rect, _) = ui.allocate_exact_size(vec2(width, 26.0), Sense::hover());
    let press = widgets::pressable(ui, id, rect, CornerRadius::same(8));
    let bg = if *fav {
        pal.accent_soft
    } else {
        pal.surface_muted
    };
    ui.painter().rect_filled(rect, CornerRadius::same(8), bg);
    ui.painter().rect_stroke(
        rect,
        CornerRadius::same(8),
        Stroke::new(
            1.0,
            if *fav {
                pal.accent.gamma_multiply(0.4)
            } else {
                pal.border.gamma_multiply(0.7)
            },
        ),
        StrokeKind::Inside,
    );
    let icon_color = if *fav { pal.ink } else { pal.muted };
    icons::draw(
        ui.painter(),
        if *fav { Icon::StarFilled } else { Icon::Star },
        pos2(rect.min.x + 15.0, rect.center().y),
        13.0,
        icon_color,
    );
    ui.painter().text(
        pos2(rect.min.x + 25.0, rect.center().y),
        Align2::LEFT_CENTER,
        "收藏",
        theme::font_medium(11.0),
        if *fav { pal.ink } else { pal.muted },
    );
    let clicked = press.response.clicked();
    let _ = drawer_tooltip(
        press.response,
        if *fav {
            "取消仅看收藏"
        } else {
            "仅看收藏"
        },
        "",
    );
    if clicked {
        *fav = !*fav;
    }
    clicked
}

fn smooth_value(ctx: &egui::Context, id: Id, target: f32, reset: bool, max_dist: f32) -> f32 {
    let now = ctx.input(|i| i.time);
    let dur = theme::Motion::Base.secs() as f64;
    let eval = |st: (f32, f32, f64)| -> f32 {
        if theme::reduce_motion() {
            return st.1;
        }
        let p = ((now - st.2) / dur).clamp(0.0, 1.0) as f32;
        let e = 1.0 - (1.0 - p).powi(3);
        st.0 + (st.1 - st.0) * e
    };
    let prev: Option<(f32, f32, f64)> = ctx.data(|d| d.get_temp(id));
    let st = match prev {
        Some(st) if !reset && !theme::reduce_motion() && (target - st.1).abs() <= max_dist => {
            if (st.1 - target).abs() > 1e-4 {
                (eval(st), target, now)
            } else {
                st
            }
        }
        _ => (target, target, now),
    };
    let value = eval(st);
    if (value - target).abs() > 1e-4 {
        ctx.request_repaint();
    }
    ctx.data_mut(|d| d.insert_temp(id, st));
    value
}

fn selection_scroll_offset(
    ctx: &egui::Context,
    sa_id: egui::Id,
    selected_idx: Option<usize>,
    row_h: f32,
    row_step: f32,
    top_pad: f32,
    view_h: f32,
) -> Option<f32> {
    let idx = selected_idx?;
    let cur = egui::scroll_area::State::load(ctx, sa_id)
        .map(|s| s.offset.y)
        .unwrap_or(0.0);
    let item_top = top_pad + idx as f32 * row_step;
    let item_bottom = item_top + row_h;
    let next = if item_top < cur {
        (item_top - top_pad).max(0.0)
    } else if item_bottom > cur + view_h {
        item_bottom - view_h
    } else {
        return None;
    };
    Some(next.max(0.0))
}

fn highlight_content_y(
    ctx: &egui::Context,
    id: Id,
    target_idx: Option<usize>,
    item_count: usize,
    row_step: f32,
    view_h: f32,
    reset: bool,
) -> Option<f32> {
    let Some(idx) = target_idx.filter(|i| *i < item_count) else {
        ctx.data_mut(|d| d.remove_temp::<(f32, f32, f64)>(id));
        return None;
    };
    let target = 2.0 + idx as f32 * row_step;
    Some(smooth_value(ctx, id, target, reset, view_h.max(80.0)))
}

#[allow(clippy::too_many_arguments)]
fn draw_list_card(
    ui: &mut Ui,
    row: Rect,
    hovered: bool,
    tex: Option<&TextureHandle>,
    failed: bool,
    title: &str,
    subtitle: &str,
    subtitle_num: bool,
    selected: bool,
    skip_bg: bool,
    pal: &kakaview_core::theme::Palette,
) {
    if !skip_bg {
        paint_row_bg(ui.painter(), row, selected, hovered, pal);
    } else if !selected && hovered {
        ui.painter()
            .rect_filled(row, CornerRadius::same(9), pal.surface_hover);
    }
    let thumb = Rect::from_center_size(
        pos2(row.min.x + 5.0 + THUMB_SIZE.x * 0.5, row.center().y),
        THUMB_SIZE,
    );
    let failed_only = failed && tex.is_none();
    paint_thumb_box(ui.painter(), thumb, tex, failed_only, hovered, pal);

    let text_x = thumb.max.x + 10.0;
    let text_w = (row.max.x - 7.0 - text_x).max(20.0);
    let name_font = if selected {
        theme::font_medium(11.5)
    } else {
        theme::font_regular(11.5)
    };
    let name_short = ellipsize_middle(ui.painter(), title, name_font.clone(), text_w);
    let cy = row.center().y;
    ui.painter().text(
        pos2(text_x, cy - 10.0),
        Align2::LEFT_CENTER,
        name_short,
        name_font,
        if selected { pal.ink } else { pal.ink_soft },
    );

    let effective_sub = if failed_only {
        "点击重试"
    } else {
        subtitle
    };
    let sub_font = if subtitle_num && !failed_only {
        theme::font_number(11.0)
    } else {
        theme::font_caption()
    };
    let sub_short = super::ellipsize_text(ui.painter(), effective_sub, sub_font.clone(), text_w);
    ui.painter().text(
        pos2(text_x, cy + 12.0),
        Align2::LEFT_CENTER,
        sub_short,
        sub_font,
        pal.muted,
    );
}

impl super::KakaViewApp {
    pub fn draw_overlay_thumb_drawer(
        &mut self,
        ui: &mut egui::Ui,
        win_rect: egui::Rect,
        top_offset: f32,
        bottom_offset: f32,
    ) {
        ui.ctx().data_mut(|d| {
            d.insert_temp(Id::new("kv-drawer-left-rect"), None::<egui::Rect>);
            d.insert_temp(Id::new("kv-drawer-rects"), Vec::<egui::Rect>::new());
        });
        let open =
            self.st.thumb_open && self.st.has_files() && !self.clean_mode && !self.fullscreen;
        let progress = if self.fullscreen {
            0.0
        } else {
            theme::anim_bool(
                ui.ctx(),
                Id::new("overlay-thumb-drawer"),
                open,
                theme::Motion::Base,
            )
        };
        if progress <= 0.005 || !self.st.has_files() || self.clean_mode || self.fullscreen {
            return;
        }
        let pal = theme::active_palette();
        let w = if win_rect.width() < 480.0 {
            (win_rect.width() - 28.0).max(160.0)
        } else {
            theme::DRAWER_W
        };
        let left = win_rect.min.x + 14.0;
        let top = win_rect.min.y + top_offset;
        let bottom = win_rect.max.y - bottom_offset;
        if bottom - top < 160.0 {
            return;
        }

        let slide = (1.0 - progress) * -24.0;
        let drawer_rect =
            Rect::from_min_max(pos2(left + slide, top), pos2(left + slide + w, bottom));
        ui.ctx().data_mut(|d| {
            d.insert_temp(Id::new("kv-drawer-left-rect"), Some(drawer_rect));
            let mut rects = d
                .get_temp::<Vec<egui::Rect>>(Id::new("kv-drawer-rects"))
                .unwrap_or_default();
            rects.push(drawer_rect);
            d.insert_temp(Id::new("kv-drawer-rects"), rects);
        });
        if self.st.thumb_mode == ThumbStripMode::Pages && self.st.page_count <= 1 {
            self.st.thumb_mode = ThumbStripMode::Files;
        }
        let mode = self.st.thumb_mode;
        let files_filtered = self.st.is_browse_filtered();
        let (title, count_txt) = match mode {
            ThumbStripMode::Files if files_filtered => (
                "缩略图",
                format!("{}/{}", self.st.files.len(), self.st.all_files.len()),
            ),
            ThumbStripMode::Files => ("缩略图", self.st.files.len().to_string()),
            ThumbStripMode::Pages => ("页码", self.st.page_count.to_string()),
            ThumbStripMode::Layers => (
                "图层",
                self.st
                    .layers
                    .iter()
                    .filter(|l| !l.is_group)
                    .count()
                    .to_string(),
            ),
        };

        egui::Area::new(Id::new("overlay-thumb-drawer-area"))
            .order(egui::Order::Middle)
            .fixed_pos(drawer_rect.min)
            .show(ui.ctx(), |ui| {
                ui.expand_to_include_rect(drawer_rect);
                let mut sh = pal.shadow_panel;
                sh.color = sh.color.gamma_multiply(progress);
                ui.painter()
                    .add(sh.as_shape(drawer_rect, CornerRadius::same(DRAWER_RADIUS)));
                ui.painter().rect_filled(
                    drawer_rect,
                    CornerRadius::same(DRAWER_RADIUS),
                    pal.surface.gamma_multiply(progress),
                );
                ui.painter().rect_stroke(
                    drawer_rect,
                    CornerRadius::same(DRAWER_RADIUS),
                    Stroke::new(1.0, pal.border.gamma_multiply(progress)),
                    StrokeKind::Inside,
                );
                let mut panel = ui.new_child(egui::UiBuilder::new().max_rect(drawer_rect));
                panel.set_opacity(progress);
                panel.set_clip_rect(drawer_rect.shrink(1.0));

                let pad_x = 14.0;
                let head_cy = drawer_rect.min.y + 22.0;
                let title_font = theme::font_semibold(12.0);
                panel.painter().text(
                    pos2(drawer_rect.min.x + pad_x, head_cy),
                    Align2::LEFT_CENTER,
                    title,
                    title_font.clone(),
                    pal.ink,
                );
                let title_w = panel
                    .painter()
                    .layout_no_wrap(title.to_string(), title_font, pal.ink)
                    .size()
                    .x;
                let count_font = theme::font_number(11.0);
                let count_w = panel
                    .painter()
                    .layout_no_wrap(count_txt.clone(), count_font.clone(), pal.muted)
                    .size()
                    .x;
                let chip_w = count_w + 12.0;
                let chip = Rect::from_center_size(
                    pos2(
                        drawer_rect.min.x + pad_x + title_w + 8.0 + chip_w * 0.5,
                        head_cy,
                    ),
                    vec2(chip_w, 18.0),
                );
                panel
                    .painter()
                    .rect_filled(chip, theme::radius_pill(18.0), pal.chip_bg);
                panel.painter().text(
                    chip.center(),
                    Align2::CENTER_CENTER,
                    &count_txt,
                    count_font,
                    pal.muted,
                );

                let close_rect = Rect::from_center_size(
                    pos2(drawer_rect.max.x - pad_x - 14.0, head_cy),
                    vec2(28.0, 28.0),
                );
                if close_button(&mut panel, close_rect, "收起缩略图", "B", &pal) {
                    self.st.set_thumb_panel(false, win_rect.width());
                }

                let mut body_top = drawer_rect.min.y + 44.0;
                panel.painter().line_segment(
                    [
                        pos2(drawer_rect.min.x + 12.0, body_top),
                        pos2(drawer_rect.max.x - 12.0, body_top),
                    ],
                    Stroke::new(1.0, pal.border.gamma_multiply(0.6)),
                );

                let has_pages = self.st.page_count > 1;
                let has_layers = !self.st.layers.is_empty();
                let is_psd_file = matches!(self.st.kind, Some(FileKind::Psd));
                let show_layer_tab = has_layers || is_psd_file;
                if has_pages || show_layer_tab {
                    let mut tabs: Vec<(ThumbStripMode, &str)> =
                        vec![(ThumbStripMode::Files, "图片")];
                    if has_pages {
                        tabs.push((ThumbStripMode::Pages, "页码"));
                    }
                    if show_layer_tab {
                        tabs.push((ThumbStripMode::Layers, "图层"));
                    }
                    let track = Rect::from_min_size(
                        pos2(drawer_rect.min.x + 12.0, body_top + 8.0),
                        vec2(w - 24.0, 28.0),
                    );
                    panel
                        .painter()
                        .rect_filled(track, CornerRadius::same(8), pal.chip_bg);
                    let inset = 3.0;
                    let seg_w = (track.width() - inset * 2.0) / tabs.len() as f32;
                    let selected_idx = tabs
                        .iter()
                        .position(|(m, _)| *m == mode)
                        .unwrap_or(0);
                    let tab_sig_id = Id::new("thumb-seg-tab-sig");
                    let prev_tab_sig: Option<(usize, usize)> =
                        panel.ctx().data(|d| d.get_temp(tab_sig_id));
                    let tab_sig = (tabs.len(), selected_idx);
                    let pos = smooth_value(
                        ui.ctx(),
                        Id::new("thumb-seg-slider-idx"),
                        selected_idx as f32,
                        prev_tab_sig.map(|(c, _)| c != tabs.len()).unwrap_or(true),
                        1.2,
                    )
                    .clamp(0.0, tabs.len().saturating_sub(1) as f32);
                    panel.ctx().data_mut(|d| d.insert_temp(tab_sig_id, tab_sig));

                    let thumb_rect = Rect::from_min_size(
                        pos2(track.min.x + inset + pos * seg_w, track.min.y + inset),
                        vec2(seg_w, track.height() - inset * 2.0),
                    );
                    let mut hovered: Vec<(usize, Rect)> = Vec::new();
                    for (i, (m, _)) in tabs.iter().enumerate() {
                        let r = Rect::from_min_size(
                            pos2(track.min.x + inset + i as f32 * seg_w, track.min.y + inset),
                            vec2(seg_w, track.height() - inset * 2.0),
                        );
                        let resp = panel.interact(r, Id::new(("overlay-thumb-tab", i)), Sense::click());
                        if resp.hovered() && *m != mode {
                            hovered.push((i, r));
                        }
                        if resp.clicked() {
                            self.st.thumb_mode = *m;
                        }
                    }
                    for (_, r) in hovered {
                        panel.painter().rect_filled(
                            r.shrink2(vec2(1.0, 0.0)),
                            CornerRadius::same(6),
                            pal.surface_hover,
                        );
                    }
                    panel.painter().rect_filled(thumb_rect, CornerRadius::same(6), pal.surface);
                    panel.painter().rect_stroke(
                        thumb_rect,
                        CornerRadius::same(6),
                        Stroke::new(1.0, pal.glass_stroke),
                        StrokeKind::Inside,
                    );
                    panel.ctx().data_mut(|d| d.remove_temp::<usize>(Id::new("thumb-seg-hover")));
                    for (i, (m, label)) in tabs.iter().enumerate() {
                        let r = Rect::from_min_size(
                            pos2(track.min.x + inset + i as f32 * seg_w, track.min.y + inset),
                            vec2(seg_w, track.height() - inset * 2.0),
                        );
                        let sel = i == selected_idx;
                        let layer_empty = *m == ThumbStripMode::Layers && !has_layers;
                        panel.painter().text(
                            r.center(),
                            Align2::CENTER_CENTER,
                            *label,
                            if sel {
                                theme::font_medium(11.0)
                            } else {
                                theme::font_regular(11.0)
                            },
                            if layer_empty && !sel {
                                pal.faint
                            } else if sel {
                                pal.ink
                            } else {
                                pal.muted
                            },
                        );
                    }

                    body_top = track.max.y + 8.0;
                    panel.painter().line_segment(
                        [
                            pos2(drawer_rect.min.x + 12.0, body_top),
                            pos2(drawer_rect.max.x - 12.0, body_top),
                        ],
                        Stroke::new(1.0, pal.border.gamma_multiply(0.6)),
                    );
                    body_top += 4.0;
                }

                if mode == ThumbStripMode::Files
                    && (self.st.all_files.len() > 1 || self.st.focus_thumb_search)
                {
                    body_top = self.thumb_filter_bar(&mut panel, drawer_rect, body_top, &pal);
                }

                let footer_h = 32.0;
                let footer_top = drawer_rect.max.y - footer_h;
                panel.painter().line_segment(
                    [
                        pos2(drawer_rect.min.x + 12.0, footer_top),
                        pos2(drawer_rect.max.x - 12.0, footer_top),
                    ],
                    Stroke::new(1.0, pal.border.gamma_multiply(0.6)),
                );
                let (folder_label, folder_tip) = if self.st.all_files.is_empty() {
                    ("当前文件夹".to_string(), None)
                } else {
                    let first_parent = self.st.all_files[0].parent();
                    let same_dir = first_parent.is_some()
                        && self
                            .st
                            .all_files
                            .iter()
                            .all(|p| p.parent() == first_parent);
                    if same_dir {
                        if let Some(dir) = first_parent {
                            let name = dir
                                .file_name()
                                .map(|s| s.to_string_lossy().to_string())
                                .filter(|s| !s.is_empty())
                                .unwrap_or_else(|| dir.to_string_lossy().to_string());
                            (name, Some(dir.to_string_lossy().to_string()))
                        } else {
                            ("外部文件 (N)".replace('N', &self.st.all_files.len().to_string()), None)
                        }
                    } else {
                        (format!("外部文件 ({})", self.st.all_files.len()), None)
                    }
                };
                let close_hint = "按 B 收起";
                let caption_font = theme::font_caption();
                let hint_w = panel
                    .painter()
                    .layout_no_wrap(close_hint.to_string(), caption_font.clone(), pal.muted)
                    .size()
                    .x;
                let label_max_w =
                    (drawer_rect.width() - pad_x * 2.0 - hint_w - 22.0).max(36.0);
                let label_short = super::ellipsize_text(
                    panel.painter(),
                    &folder_label,
                    caption_font.clone(),
                    label_max_w,
                );
                let label_rect = Rect::from_min_max(
                    pos2(drawer_rect.min.x + pad_x - 4.0, footer_top),
                    pos2(drawer_rect.min.x + pad_x + label_max_w + 4.0, footer_top + footer_h),
                );
                let label_resp = panel.interact(
                    label_rect,
                    Id::new("overlay-thumb-folder-label"),
                    Sense::hover(),
                );
                panel.painter().text(
                    pos2(drawer_rect.min.x + pad_x, footer_top + footer_h * 0.5),
                    Align2::LEFT_CENTER,
                    label_short,
                    caption_font.clone(),
                    pal.muted,
                );
                if let Some(full) = &folder_tip {
                    let _ = drawer_tooltip(label_resp, full, "");
                }
                let close_hint_rect = Rect::from_min_max(
                    pos2(drawer_rect.max.x - pad_x - hint_w - 8.0, footer_top),
                    pos2(drawer_rect.max.x - pad_x + 4.0, footer_top + footer_h),
                );
                let close_hint_resp = panel.interact(
                    close_hint_rect,
                    Id::new("overlay-thumb-footer-close"),
                    Sense::click(),
                );
                if close_hint_resp.hovered() {
                    panel.painter().rect_filled(
                        close_hint_rect.shrink2(vec2(0.0, 7.0)),
                        CornerRadius::same(5),
                        pal.surface_hover,
                    );
                }
                panel.painter().text(
                    pos2(drawer_rect.max.x - pad_x, footer_top + footer_h * 0.5),
                    Align2::RIGHT_CENTER,
                    close_hint,
                    caption_font,
                    if close_hint_resp.hovered() { pal.ink } else { pal.muted },
                );
                let close_hint_resp = drawer_tooltip(close_hint_resp, "收起缩略图面板", "B");
                if close_hint_resp.clicked() {
                    self.st.set_thumb_panel(false, win_rect.width());
                }

                let multi_sel_len = self.st.multi_selected.len();
                if mode == ThumbStripMode::Files && multi_sel_len >= 2 {
                    let banner = Rect::from_min_max(
                        pos2(drawer_rect.min.x + 12.0, body_top + 2.0),
                        pos2(drawer_rect.max.x - 12.0, body_top + 28.0),
                    );
                    panel
                        .painter()
                        .rect_filled(banner, CornerRadius::same(6), pal.surface_muted);
                    panel.painter().text(
                        pos2(banner.min.x + 8.0, banner.center().y),
                        Align2::LEFT_CENTER,
                        &ellipsize_middle(
                            panel.painter(),
                            &format!("已选 {multi_sel_len} 项（Ctrl 多选 / Shift 连选）"),
                            theme::font_regular(11.0),
                            (banner.width() - 56.0).max(40.0),
                        ),
                        theme::font_regular(11.0),
                        pal.ink_soft,
                    );
                    let clr_rect = Rect::from_center_size(
                        pos2(banner.max.x - 20.0, banner.center().y),
                        vec2(36.0, 22.0),
                    );
                    let clr_resp = panel.interact(
                        clr_rect,
                        Id::new("thumb-multi-clear-btn"),
                        Sense::click(),
                    );
                    if clr_resp.hovered() {
                        panel
                            .painter()
                            .rect_filled(clr_rect, CornerRadius::same(5), pal.surface_hover);
                    }
                    panel.painter().text(
                        clr_rect.center(),
                        Align2::CENTER_CENTER,
                        "清除",
                        theme::font_medium(11.0),
                        if clr_resp.hovered() { pal.ink } else { pal.muted },
                    );
                    if clr_resp.clicked() {
                        self.st.clear_multi_selection();
                    }
                    body_top = banner.max.y + 4.0;
                }

                let list_rect = Rect::from_min_max(
                    pos2(drawer_rect.min.x + 10.0, body_top),
                    pos2(drawer_rect.max.x - 10.0, footer_top - 2.0),
                );
                if list_rect.height() < 40.0 {
                    return;
                }
                let mut body = panel.new_child(egui::UiBuilder::new().max_rect(list_rect));
                body.set_clip_rect(list_rect);
                body.spacing_mut().scroll.bar_width = 4.0;
                body.spacing_mut().scroll.bar_inner_margin = 1.0;
                body.spacing_mut().scroll.bar_outer_margin = 1.0;

                let sel_pos = match mode {
                    ThumbStripMode::Files => self.st.current_idx,
                    ThumbStripMode::Pages => Some(self.st.page),
                    ThumbStripMode::Layers => Some(self.st.selected_layer.map(|l| l + 1).unwrap_or(0)),
                };
                let mode_tag = match mode {
                    ThumbStripMode::Files => 0u8,
                    ThumbStripMode::Pages => 1u8,
                    ThumbStripMode::Layers => 2u8,
                };
                let sel_key = (mode_tag, sel_pos, self.st.current_path().map(|p| p.to_path_buf()));
                let sel_id = Id::new("overlay-thumb-sel-key");
                let prev_sel: Option<(u8, Option<usize>, Option<PathBuf>)> =
                    ui.ctx().data(|d| d.get_temp(sel_id));
                let sel_changed = prev_sel != Some(sel_key.clone());
                ui.ctx().data_mut(|d| d.insert_temp(sel_id, sel_key));
                let hl_scope_id = Id::new("thumb-hl-scope-key");
                let hl_scope = (mode_tag, self.st.current_path().map(|p| p.to_path_buf()));
                let prev_scope: Option<(u8, Option<PathBuf>)> =
                    ui.ctx().data(|d| d.get_temp(hl_scope_id));
                let scope_reset = prev_scope.as_ref() != Some(&hl_scope);
                ui.ctx().data_mut(|d| d.insert_temp(hl_scope_id, hl_scope));
                let row_step = ROW_H + 4.0;
                let hl_view_h = list_rect.height();

                match mode {
                    ThumbStripMode::Files => {
                        let prov = self
                            .st
                            .view
                            .as_ref()
                            .map(|v| v.provisional)
                            .unwrap_or(false);
                        let cur_dims = if !prov && self.st.meta.width > 0 && self.st.meta.height > 0
                        {
                            Some((self.st.meta.width, self.st.meta.height))
                        } else {
                            None
                        };
                        let file_count = self.st.files.len();
                        let target_sel = self.st.current_idx;
                        let multi_set: Option<std::collections::HashSet<String>> =
                            if self.st.multi_selected.is_empty() {
                                None
                            } else {
                                Some(
                                    self.st
                                        .multi_selected
                                        .iter()
                                        .map(|p| kakaview_core::state::norm_key(p))
                                        .collect(),
                                )
                            };
                        if file_count == 0 {
                            let clear_filtered = self.st.is_browse_filtered();
                            let clicked = draw_empty_list_hint(
                                &mut body,
                                list_rect,
                                if clear_filtered { Icon::Search } else { Icon::Image },
                                if clear_filtered { "没有符合条件的图片" } else { "列表为空" },
                                if clear_filtered {
                                    Some(Id::new("overlay-thumb-empty-clear"))
                                } else {
                                    None
                                },
                            );
                            if clicked {
                                self.st.clear_browse_filters();
                            }
                        } else {
                            let sa_id = body.make_persistent_id("overlay-thumb-files");
                            let scroll_to = if sel_changed {
                                selection_scroll_offset(
                                    ui.ctx(),
                                    sa_id,
                                    target_sel,
                                    ROW_H,
                                    row_step,
                                    2.0,
                                    list_rect.height(),
                                )
                            } else {
                                None
                            };
                            let mut sa = egui::ScrollArea::vertical()
                                .id_salt("overlay-thumb-files")
                                .auto_shrink([false, false]);
                            if let Some(off) = scroll_to {
                                sa = sa.vertical_scroll_offset(off);
                            }
                            sa.show(&mut body, |ui| {
                                    ui.spacing_mut().item_spacing = vec2(0.0, 4.0);
                                    ui.add_space(2.0);
                                    let clip = ui.clip_rect().expand2(vec2(0.0, ROW_H + 4.0));
                                    let content_top = ui.min_rect().top();
                                    if let Some(cy) = highlight_content_y(
                                        ui.ctx(),
                                        Id::new("thumb-hl-content-files"),
                                        target_sel,
                                        file_count,
                                        row_step,
                                        hl_view_h,
                                        scope_reset,
                                    ) {
                                        let hl_rect = Rect::from_min_size(
                                            pos2(list_rect.min.x, content_top + cy),
                                            vec2(ui.available_width(), ROW_H),
                                        );
                                        paint_selection_rect(ui.painter(), hl_rect, 1.0, &pal);
                                    }
                                let thumb_rect_for = |row: Rect| {
                                    Rect::from_center_size(
                                        pos2(
                                            row.min.x + 5.0 + THUMB_SIZE.x * 0.5,
                                            row.center().y,
                                        ),
                                        THUMB_SIZE,
                                    )
                                };
                                for idx in 0..file_count {
                                    let selected = self.st.current_idx == Some(idx);
                                    let (row, _) = ui.allocate_exact_size(
                                        vec2(ui.available_width(), ROW_H),
                                        Sense::hover(),
                                    );
                                    let prefetch = thumb_in_prefetch_range(ui, row);
                                    let draw_row = ui.is_rect_visible(row);
                                    if !prefetch && !draw_row {
                                        continue;
                                    }
                                    let Some(path) = self.st.files.get(idx).cloned() else {
                                        continue;
                                    };
                                    let failed = self.st.thumb_failed(&path, 0);
                                    let tex = self.st.thumb_for_path(&path).cloned();
                                    if prefetch {
                                        if tex.is_some() {
                                            self.st.touch_thumb(&path, 0);
                                        } else if !failed {
                                            self.st.submit_thumb_job(
                                                &path,
                                                0,
                                                if selected { 1 } else { 3 },
                                            );
                                        }
                                    }
                                    if !clip.intersects(row) {
                                        continue;
                                    }
                                    let multi_checked = multi_set.as_ref().is_some_and(|set| {
                                        set.contains(&kakaview_core::state::norm_key(&path))
                                    });
                                    let resp = ui.interact(
                                        row,
                                        Id::new(("overlay-thumb-file", idx)),
                                        Sense::click_and_drag(),
                                    );
                                    let thumb = thumb_rect_for(row);
                                    if draw_row {
                                        let pal_row = theme::active_palette();
                                        if multi_checked {
                                            ui.painter().rect_filled(
                                                row,
                                                CornerRadius::same(9),
                                                pal_row.accent_soft,
                                            );
                                            ui.painter().rect_stroke(
                                                row.shrink(0.5),
                                                CornerRadius::same(9),
                                                Stroke::new(1.0, pal_row.accent.gamma_multiply(0.35)),
                                                StrokeKind::Inside,
                                            );
                                        } else if !selected {
                                            paint_row_bg(
                                                ui.painter(),
                                                row,
                                                false,
                                                resp.hovered(),
                                                &pal_row,
                                            );
                                        }
                                        paint_thumb_box(
                                            ui.painter(),
                                            thumb,
                                            tex.as_ref(),
                                            failed,
                                            resp.hovered(),
                                            &pal_row,
                                        );
                                        let tag_hint = if !selected && failed {
                                            None
                                        } else {
                                            let tags = self.st.config.tags_for(&path);
                                            tags.first().map(|t| t.clone())
                                        };
                                        let ext = path
                                            .extension()
                                            .and_then(|s| s.to_str())
                                            .unwrap_or("IMG")
                                            .to_uppercase();
                                        let subtitle = if failed && tex.is_none() {
                                            "点击重试".to_string()
                                        } else if selected {
                                            cur_dims
                                                .map(|(dw, dh)| format!("{} × {}", dw, dh))
                                                .unwrap_or_else(|| ext.clone())
                                        } else if let Some(tag) = tag_hint {
                                            format!("{ext} · {tag}")
                                        } else {
                                            ext
                                        };
                                        let subtitle_num = subtitle.contains('×');
                                        let name = path
                                            .file_name()
                                            .unwrap_or_default()
                                            .to_string_lossy()
                                            .to_string();
                                        let text_x = thumb.max.x + 10.0;
                                        let right_pad = if failed && tex.is_none() {
                                            56.0
                                        } else {
                                            7.0
                                        };
                                        let text_w = (row.max.x - right_pad - text_x).max(20.0);
                                        let name_font = if selected {
                                            theme::font_medium(11.5)
                                        } else {
                                            theme::font_regular(11.5)
                                        };
                                        let name_short = ellipsize_middle(
                                            ui.painter(),
                                            &name,
                                            name_font.clone(),
                                            text_w,
                                        );
                                        ui.painter().text(
                                            pos2(text_x, row.center().y - 10.0),
                                            Align2::LEFT_CENTER,
                                            name_short,
                                            name_font,
                                            if selected {
                                                pal_row.ink
                                            } else {
                                                pal_row.ink_soft
                                            },
                                        );
                                        let failed_now = failed && tex.is_none();
                                        let sub_font = if subtitle_num {
                                            theme::font_number(11.0)
                                        } else {
                                            theme::font_caption()
                                        };
                                        let sub_short = super::ellipsize_text(
                                            ui.painter(),
                                            &subtitle,
                                            sub_font.clone(),
                                            text_w,
                                        );
                                        ui.painter().text(
                                            pos2(text_x, row.center().y + 12.0),
                                            Align2::LEFT_CENTER,
                                            sub_short,
                                            sub_font,
                                            if failed_now && resp.hovered() {
                                                pal_row.accent_text
                                            } else {
                                                pal_row.muted
                                            },
                                        );

                                        if failed_now && row.width() > 190.0 {
                                            let retry_rect = Rect::from_center_size(
                                                pos2(row.max.x - 34.0, row.center().y),
                                                vec2(44.0, 20.0),
                                            );
                                            if resp.hovered() {
                                                ui.painter().rect_filled(
                                                    retry_rect,
                                                    CornerRadius::same(5),
                                                    pal_row.surface_hover,
                                                );
                                            }
                                            ui.painter().text(
                                                retry_rect.center(),
                                                Align2::CENTER_CENTER,
                                                "重试",
                                                theme::font_medium(10.0),
                                                pal_row.muted,
                                            );
                                        }
                                    }
                                    if resp.hovered()
                                        && !egui::Popup::is_any_open(&ui.ctx())
                                        && !widgets::menu_keyboard_active(&ui.ctx())
                                    {
                                        let full_name = path
                                            .file_name()
                                            .map(|s| s.to_string_lossy().to_string())
                                            .unwrap_or_default();
                                        let tip = if failed && tex.is_none() {
                                            format!(
                                                "{full_name}\n{}\n缩略图加载失败，点击缩略图或重试按钮立即重新加载",
                                                path.display()
                                            )
                                        } else {
                                            format!("{full_name}\n{}", path.display())
                                        };
                                        let _ = drawer_tooltip(resp.clone(), &tip, "");
                                    }
                                    if resp.clicked() {
                                        let clicked_thumb = ui
                                            .input(|i| i.pointer.interact_pos())
                                            .is_some_and(|p| thumb.contains(p));
                                        if failed && tex.is_none()
                                            && (clicked_thumb
                                                || ui
                                                    .input(|i| i.pointer.interact_pos())
                                                    .is_some_and(|p| p.x > row.max.x - 60.0))
                                        {
                                            self.st.retry_thumb_job(&path, 0);
                                            ui.ctx().request_repaint();
                                        } else {
                                            let (ctrl, shift) =
                                                ui.input(|i| (i.modifiers.ctrl, i.modifiers.shift));
                                            self.st.select_thumb_path(idx, ctrl, shift);
                                        }
                                    }
                                    if resp.dragged()
                                        && ui.input(|i| i.pointer.primary_down())
                                        && !self.st.suppress_drag_until_release
                                        && resp.total_drag_delta().unwrap_or_default().length()
                                            > 10.0
                                    {
                                        let result = self.st.trigger_thumb_drag(&path, 0, None);
                                        self.finish_drag(ui.ctx(), result);
                                    }
                                    enum RowMenuAction {
                                        DeleteSelected,
                                        ToggleFavoriteBatch,
                                        Open(PathBuf),
                                        Rename,
                                        OpenInPs,
                                        DeleteOne,
                                    }
                                    let mut menu_action: Option<RowMenuAction> = None;
                                    let p_menu = path.clone();
                                    let is_cur_row = selected;
                                    let in_multi_menu = multi_checked && multi_sel_len > 1;
                                    let new_win_target = p_menu.clone();
                                    resp.context_menu(|ui| {
                                        ui.set_width(224.0);
                                        if in_multi_menu {
                                            if widgets::menu_item(
                                                ui,
                                                Some(Icon::Trash),
                                                &format!("移入回收站（所选 {multi_sel_len} 项）…"),
                                                "",
                                                true,
                                            )
                                            .clicked()
                                            {
                                                menu_action = Some(RowMenuAction::DeleteSelected);
                                                ui.close();
                                            }
                                            if widgets::menu_item(
                                                ui,
                                                Some(Icon::Star),
                                                &format!("收藏/取消收藏所选 ({multi_sel_len})"),
                                                "",
                                                false,
                                            )
                                            .clicked()
                                            {
                                                menu_action = Some(RowMenuAction::ToggleFavoriteBatch);
                                                ui.close();
                                            }
                                            ui.separator();
                                        }
                                        if widgets::menu_item(
                                            ui,
                                            Some(Icon::FolderOpen),
                                            "单独打开此文件",
                                            "",
                                            false,
                                        )
                                        .clicked()
                                        {
                                            menu_action = Some(RowMenuAction::Open(p_menu.clone()));
                                            ui.close();
                                        }
                                        if widgets::menu_item(
                                            ui,
                                            Some(Icon::External),
                                            "在新窗口中打开",
                                            "",
                                            false,
                                        )
                                        .clicked()
                                        {
                                            widgets::close_all_menus(ui.ctx());
                                            if let Ok(exe) = std::env::current_exe() {
                                                let _ = std::process::Command::new(exe)
                                                    .arg("--new-window")
                                                    .arg(&new_win_target)
                                                    .spawn();
                                            }
                                            ui.close();
                                        }
                                        if widgets::menu_item(
                                            ui,
                                            Some(Icon::Edit),
                                            "重命名此文件…",
                                            "F2",
                                            false,
                                        )
                                        .clicked()
                                        {
                                            menu_action = Some(RowMenuAction::Rename);
                                            ui.close();
                                        }
                                        if widgets::menu_item(
                                            ui,
                                            Some(Icon::Ps),
                                            "在 Photoshop 中打开",
                                            "P",
                                            false,
                                        )
                                        .clicked()
                                        {
                                            menu_action = Some(RowMenuAction::OpenInPs);
                                            ui.close();
                                        }
                                        ui.separator();
                                        if widgets::menu_item(
                                            ui,
                                            Some(Icon::Folder),
                                            "在文件夹中显示",
                                            "",
                                            false,
                                        )
                                        .clicked()
                                        {
                                            platform::reveal_in_folder(&p_menu);
                                            ui.close();
                                        }
                                        if widgets::menu_item(
                                            ui,
                                            Some(Icon::Trash),
                                            "移入回收站…",
                                            "Del",
                                            true,
                                        )
                                        .clicked()
                                        {
                                            menu_action = Some(RowMenuAction::DeleteOne);
                                            ui.close();
                                        }
                                    });
                                    match menu_action {
                                        Some(RowMenuAction::DeleteSelected) => {
                                            self.st.delete_selected_files();
                                        }
                                        Some(RowMenuAction::ToggleFavoriteBatch) => {
                                            self.st.toggle_favorite_batch();
                                        }
                                        Some(RowMenuAction::Open(p)) => {
                                            self.st.open_target(&p);
                                        }
                                        Some(RowMenuAction::Rename) => {
                                            if !is_cur_row {
                                                self.st.open_target(&p_menu);
                                            }
                                            self.st.start_rename_current();
                                        }
                                        Some(RowMenuAction::OpenInPs) => self.st.open_in_ps(&p_menu),
                                        Some(RowMenuAction::DeleteOne) => {
                                            self.st.request_delete_path(&p_menu);
                                        }
                                        None => {}
                                    }
                                }
                            });
                        }
                    }
                    ThumbStripMode::Pages => {
                        let cur_path = self.st.current_path().map(Path::to_path_buf);
                        let n = self.st.page_count;
                        if cur_path.is_none() || n == 0 {
                            draw_empty_list_hint(
                                &mut body,
                                list_rect,
                                Icon::Page,
                                "没有可显示的页面",
                                None,
                            );
                        } else if let Some(path) = cur_path {
                            let sa_id = body.make_persistent_id("overlay-thumb-pages");
                            let scroll_to = if sel_changed {
                                selection_scroll_offset(
                                    ui.ctx(),
                                    sa_id,
                                    Some(self.st.page),
                                    ROW_H,
                                    row_step,
                                    2.0,
                                    list_rect.height(),
                                )
                            } else {
                                None
                            };
                            let mut sa = egui::ScrollArea::vertical()
                                .id_salt("overlay-thumb-pages")
                                .auto_shrink([false, false]);
                            if let Some(off) = scroll_to {
                                sa = sa.vertical_scroll_offset(off);
                            }
                            sa.show(&mut body, |ui| {
                                    ui.spacing_mut().item_spacing = vec2(0.0, 4.0);
                                    ui.add_space(2.0);
                                    let content_top = ui.min_rect().top();
                                    if let Some(cy) = highlight_content_y(
                                        ui.ctx(),
                                        Id::new("thumb-hl-content-pages"),
                                        Some(self.st.page),
                                        n,
                                        row_step,
                                        hl_view_h,
                                        scope_reset,
                                    ) {
                                        let hl_rect = Rect::from_min_size(
                                            pos2(list_rect.min.x, content_top + cy),
                                            vec2(ui.available_width(), ROW_H),
                                        );
                                        paint_selection_rect(ui.painter(), hl_rect, 1.0, &pal);
                                    }
                                    for page in 0..n {
                                        let selected = self.st.page == page;
                                        let (row, _) = ui.allocate_exact_size(
                                            vec2(ui.available_width(), ROW_H),
                                            Sense::hover(),
                                        );
                                        let tex = self
                                            .st
                                            .thumb_textures
                                            .get(&ThumbKey {
                                                path: path.clone(),
                                                page,
                                            })
                                            .and_then(|x| x.as_ref())
                                            .cloned();
                                        if thumb_in_prefetch_range(ui, row) {
                                            if tex.is_some() {
                                                self.st.touch_thumb(&path, page);
                                            } else {
                                                self.st.submit_thumb_job(
                                                    &path,
                                                    page,
                                                    if selected { 1 } else { 3 },
                                                );
                                            }
                                        }
                                        let resp = ui.interact(
                                            row,
                                            Id::new(("overlay-thumb-page", page)),
                                            Sense::click(),
                                        );
                                        if !ui.is_rect_visible(row) {
                                            continue;
                                        }
                                        let title = format!("第 {} 页", page + 1);
                                        let subtitle = format!("{} / {}", page + 1, n);
                                        draw_list_card(
                                            ui,
                                            row,
                                            resp.hovered(),
                                            tex.as_ref(),
                                            false,
                                            &title,
                                            &subtitle,
                                            true,
                                            selected,
                                            true,
                                            &pal,
                                        );
                                        let _ = drawer_tooltip(
                                            resp.clone(),
                                            &format!("第 {} 页（{subtitle}）", page + 1),
                                            "",
                                        );
                                        if resp.clicked() {
                                            self.st.select_page(page, 0.0);
                                        }
                                    }
                                });
                        }
                    }
                    ThumbStripMode::Layers => {
                        self.st.ensure_psd_collapse_initialized();
                        let cur_path = self
                            .st
                            .current_path()
                            .map(Path::to_path_buf)
                            .unwrap_or_default();
                        struct LayerRowItem {
                            index: usize,
                            name: String,
                            depth: usize,
                            visible: bool,
                            is_group: bool,
                            collapsed: bool,
                            checked: bool,
                            partial: bool,
                            group_total: usize,
                            group_checked: usize,
                        }
                        let has_groups = self.st.layers.iter().any(|l| l.is_group);
                        let layer_items: Vec<LayerRowItem> = {
                            let layers = &self.st.layers;
                            let mut skip_depths: Vec<usize> = Vec::new();
                            let mut items = Vec::with_capacity(layers.len());
                            for l in layers {
                                while skip_depths.last().is_some_and(|&d| l.depth <= d) {
                                    skip_depths.pop();
                                }
                                if !skip_depths.is_empty() {
                                    continue;
                                }
                                let is_collapsed = l.is_group
                                    && self.st.psd_collapsed_groups.contains(&l.index);
                                if is_collapsed {
                                    skip_depths.push(l.depth);
                                }
                                if l.is_group {
                                    let desc = kakaview_core::decode::psd_group_pixel_descendants(
                                        layers, l.index,
                                    );
                                    let total = desc.len();
                                    let gc = desc
                                        .iter()
                                        .filter(|idx| {
                                            self.st.psd_checked_layers.contains(idx)
                                        })
                                        .count();
                                    items.push(LayerRowItem {
                                        index: l.index,
                                        name: l.name.clone(),
                                        depth: l.depth,
                                        visible: l.visible,
                                        is_group: true,
                                        collapsed: is_collapsed,
                                        checked: total > 0 && gc == total,
                                        partial: gc > 0 && gc < total,
                                        group_total: total,
                                        group_checked: gc,
                                    });
                                } else {
                                    let c = self.st.psd_checked_layers.contains(&l.index);
                                    items.push(LayerRowItem {
                                        index: l.index,
                                        name: l.name.clone(),
                                        depth: l.depth,
                                        visible: l.visible,
                                        is_group: false,
                                        collapsed: false,
                                        checked: c,
                                        partial: false,
                                        group_total: 0,
                                        group_checked: usize::from(c),
                                    });
                                }
                            }
                            items
                        };
                        let toolbar_h = 30.0;
                        let bar = Rect::from_min_max(
                            pos2(drawer_rect.min.x + 12.0, body_top + 2.0),
                            pos2(drawer_rect.max.x - 12.0, body_top + 2.0 + toolbar_h),
                        );
                        panel.painter().text(
                            pos2(bar.min.x + 2.0, bar.center().y),
                            Align2::LEFT_CENTER,
                            "点眼睛叠加图层",
                            theme::font_regular(11.0),
                            pal.muted,
                        );
                        let reset_rect = Rect::from_center_size(
                            pos2(bar.max.x - 32.0, bar.center().y),
                            vec2(56.0, 24.0),
                        );
                        let all_rect = Rect::from_center_size(
                            pos2(bar.max.x - 82.0, bar.center().y),
                            vec2(34.0, 24.0),
                        );
                        let fold_all_rect = Rect::from_center_size(
                            pos2(bar.max.x - 131.0, bar.center().y),
                            vec2(52.0, 24.0),
                        );
                        let reset_resp = panel.interact(
                            reset_rect,
                            Id::new("layer-toolbar-reset"),
                            Sense::click(),
                        );
                        let all_resp = panel.interact(
                            all_rect,
                            Id::new("layer-toolbar-all"),
                            Sense::click(),
                        );
                        let fold_all_resp = if has_groups {
                            Some(panel.interact(
                                fold_all_rect,
                                Id::new("layer-toolbar-fold-all"),
                                Sense::click(),
                            ))
                        } else {
                            None
                        };
                        if all_resp.hovered() {
                            panel
                                .painter()
                                .rect_filled(all_rect, CornerRadius::same(5), pal.surface_hover);
                        }
                        if reset_resp.hovered() {
                            panel
                                .painter()
                                .rect_filled(reset_rect, CornerRadius::same(5), pal.surface_hover);
                        }
                        panel.painter().text(
                            all_rect.center(),
                            Align2::CENTER_CENTER,
                            "全选",
                            theme::font_medium(11.0),
                            if all_resp.hovered() { pal.ink } else { pal.muted },
                        );
                        panel.painter().text(
                            reset_rect.center(),
                            Align2::CENTER_CENTER,
                            "重置合成",
                            theme::font_medium(11.0),
                            if reset_resp.hovered() { pal.ink } else { pal.muted },
                        );
                        let all_groups_collapsed = self.st.psd_all_groups_collapsed();
                        if let Some(resp) = &fold_all_resp {
                            if resp.hovered() {
                                panel.painter().rect_filled(
                                    fold_all_rect,
                                    CornerRadius::same(5),
                                    pal.surface_hover,
                                );
                            }
                            panel.painter().text(
                                fold_all_rect.center(),
                                Align2::CENTER_CENTER,
                                if all_groups_collapsed { "全部展开" } else { "全部收起" },
                                theme::font_medium(11.0),
                                if resp.hovered() { pal.ink } else { pal.muted },
                            );
                        }
                        if all_resp.clicked() {
                            self.st.set_all_layers_checked(true);
                        }
                        if reset_resp.clicked() {
                            self.st.set_all_layers_checked(false);
                            self.st.select_psd_layer(None);
                        }
                        if let Some(resp) = &fold_all_resp {
                            if resp.clicked() {
                                self.st.set_all_psd_groups_collapsed(!all_groups_collapsed);
                            }
                        }

                        let layer_list_rect = Rect::from_min_max(
                            pos2(list_rect.min.x, bar.max.y + 4.0),
                            list_rect.max,
                        );
                        if layer_items.is_empty() {
                            let is_psd = matches!(self.st.kind, Some(FileKind::Psd));
                            let msg = if self.st.loading && is_psd {
                                "正在读取图层…"
                            } else if is_psd {
                                "快速预览未读取图层（≥256MB 或超 1600 万像素）"
                            } else {
                                "当前格式不支持图层预览"
                            };
                            draw_empty_list_hint(&mut body, layer_list_rect, Icon::Layers, msg, None);
                        } else {
                            let mut layer_body = panel.new_child(
                                egui::UiBuilder::new().max_rect(layer_list_rect),
                            );
                            layer_body.set_clip_rect(layer_list_rect);
                            layer_body.spacing_mut().scroll.bar_width = 4.0;
                            layer_body.spacing_mut().scroll.bar_inner_margin = 1.0;
                            layer_body.spacing_mut().scroll.bar_outer_margin = 1.0;
                            let layer_total = layer_items.len() + 1;
                            egui::ScrollArea::vertical()
                                .id_salt("overlay-thumb-layers")
                                .auto_shrink([false, false])
                                .show(&mut layer_body, |ui| {
                                    ui.spacing_mut().item_spacing = vec2(0.0, 4.0);
                                    ui.add_space(2.0);
                                    let overlay_on = self.st.psd_overlay_layers.is_some();
                                    let selected_layer = self.st.selected_layer;
                                    let layer_row_h = 56.0;
                                    for idx in 0..layer_total {
                                        let item = if idx == 0 {
                                            None
                                        } else {
                                            layer_items.get(idx - 1)
                                        };
                                        let row_selected = if let Some(it) = item {
                                            selected_layer == Some(it.index) && !overlay_on
                                        } else {
                                            selected_layer.is_none() && !overlay_on
                                        };
                                        let (row, _) = ui.allocate_exact_size(
                                            vec2(ui.available_width(), layer_row_h),
                                            Sense::hover(),
                                        );
                                        if !ui.is_rect_visible(row) {
                                            continue;
                                        }
                                        let li = item.map(|it| it.index);
                                        let checked = item.map(|it| it.checked).unwrap_or(false);
                                        let is_group = item.map(|it| it.is_group).unwrap_or(false);
                                        let depth_indent = item
                                            .map(|it| (it.depth.min(4) as f32 * 12.0).min(48.0))
                                            .unwrap_or(0.0);
                                        let thumb_left = if li.is_some() {
                                            25.0 + depth_indent
                                        } else {
                                            5.0
                                        };
                                        let thumb = Rect::from_center_size(
                                            pos2(
                                                row.min.x + thumb_left + 26.0,
                                                row.center().y,
                                            ),
                                            vec2(52.0, 42.0),
                                        );
                                        let row_id = if let Some(it) = item {
                                            Id::new(("overlay-thumb-layer", it.index))
                                        } else {
                                            Id::new("overlay-thumb-layer-merged")
                                        };
                                        let row_resp = ui.interact(row, row_id, Sense::click());

                                        if row_selected {
                                            paint_selection_rect(
                                                ui.painter(),
                                                row,
                                                1.0,
                                                &pal,
                                            );
                                        } else if row_resp.hovered() {
                                            ui.painter().rect_filled(
                                                row,
                                                CornerRadius::same(9),
                                                pal.surface_hover,
                                            );
                                        }

                                        if let Some(lidx) = li {
                                            if let Some(it) = item {
                                                let eye_rect = Rect::from_center_size(
                                                    pos2(row.min.x + 13.0, row.center().y),
                                                    vec2(22.0, 28.0),
                                                );
                                                let eye_resp = ui.interact(
                                                    eye_rect,
                                                    Id::new(("overlay-thumb-layer-eye", lidx)),
                                                    Sense::click(),
                                                );
                                                let fold_rect = Rect::from_min_max(
                                                    pos2(thumb.min.x, row.min.y),
                                                    pos2(thumb.max.x + 18.0, row.max.y),
                                                );
                                                let fold_resp = if is_group {
                                                    Some(ui.interact(
                                                        fold_rect,
                                                        Id::new((
                                                            "overlay-thumb-layer-fold",
                                                            lidx,
                                                        )),
                                                        Sense::click(),
                                                    ))
                                                } else {
                                                    None
                                                };
                                                if eye_resp.hovered() {
                                                    ui.painter().rect_filled(
                                                        eye_rect,
                                                        CornerRadius::same(6),
                                                        pal.surface_hover,
                                                    );
                                                }
                                                let eye_on = checked || it.partial;
                                                icons::draw(
                                                    ui.painter(),
                                                    if eye_on {
                                                        Icon::Eye
                                                    } else {
                                                        Icon::EyeOff
                                                    },
                                                    eye_rect.center(),
                                                    15.0,
                                                    if checked {
                                                        pal.ink
                                                    } else {
                                                        pal.muted
                                                    },
                                                );
                                                if eye_resp.hovered() {
                                                    ui.ctx().set_cursor_icon(
                                                        CursorIcon::PointingHand,
                                                    );
                                                }
                                                let eye_tip = if is_group {
                                                    format!(
                                                        "整组参与叠加（当前已勾 {} / {} 层）",
                                                        it.group_checked, it.group_total
                                                    )
                                                } else {
                                                    "勾选参与多图层叠加合成".to_string()
                                                };
                                                let _ = drawer_tooltip(
                                                    eye_resp.clone(),
                                                    &eye_tip,
                                                    "",
                                                );
                                                if eye_resp.clicked() {
                                                    if is_group {
                                                        self.st.toggle_psd_group_checked(lidx);
                                                    } else {
                                                        self.st.toggle_layer_checked(lidx);
                                                    }
                                                }

                                                if is_group {
                                                    if let Some(fresp) = &fold_resp {
                                                        if fresp.hovered() {
                                                            ui.painter().rect_filled(
                                                                fold_rect,
                                                                CornerRadius::same(6),
                                                                pal.surface_hover,
                                                            );
                                                        }
                                                    }
                                                    ui.painter().rect_filled(
                                                        thumb,
                                                        CornerRadius::same(5),
                                                        pal.thumb_placeholder,
                                                    );
                                                    icons::draw(
                                                        ui.painter(),
                                                        if it.collapsed {
                                                            Icon::Folder
                                                        } else {
                                                            Icon::FolderOpen
                                                        },
                                                        thumb.center(),
                                                        23.0,
                                                        if it.visible { pal.muted } else { pal.faint },
                                                    );
                                                    icons::draw(
                                                        ui.painter(),
                                                        if it.collapsed {
                                                            Icon::ChevronRight
                                                        } else {
                                                            Icon::ChevronDown
                                                        },
                                                        pos2(thumb.max.x + 10.0, row.center().y),
                                                        12.0,
                                                        pal.muted,
                                                    );
                                                    if let Some(fresp) = fold_resp {
                                                        if fresp.hovered() {
                                                            ui.ctx().set_cursor_icon(
                                                                CursorIcon::PointingHand,
                                                            );
                                                        }
                                                        let _ = drawer_tooltip(
                                                            fresp.clone(),
                                                            if it.collapsed {
                                                                "展开这个图层组（单击组名只看这一组）"
                                                            } else {
                                                                "收起这个图层组（单击组名只看这一组）"
                                                            },
                                                            "",
                                                        );
                                                        if fresp.clicked() {
                                                            self.st.toggle_psd_group_collapsed(lidx);
                                                        }
                                                    }
                                                } else {
                                                    let tex =
                                                        self.st.layer_thumb_texture(&cur_path, lidx);
                                                    paint_thumb_box(
                                                        ui.painter(),
                                                        thumb,
                                                        tex.as_ref(),
                                                        false,
                                                        row_resp.hovered(),
                                                        &pal,
                                                    );
                                                }
                                            }
                                        }

                                        let (label, subtitle, text_x) = if let Some(it) = item {
                                            let sub = if it.is_group {
                                                if it.visible {
                                                    format!(
                                                        "图层组 · 已勾 {}/{} 层",
                                                        it.group_checked, it.group_total
                                                    )
                                                } else {
                                                    format!(
                                                        "组已隐藏 · 已勾 {}/{} 层",
                                                        it.group_checked, it.group_total
                                                    )
                                                }
                                            } else if !it.visible {
                                                "隐藏层 · 点眼睛可叠加".to_string()
                                            } else {
                                                "单击单看 · 眼睛可叠加".to_string()
                                            };
                                            let tx = thumb.max.x
                                                + if it.is_group { 20.0 } else { 8.0 };
                                            (it.name.clone(), sub, tx)
                                        } else {
                                            (
                                                "原图合成".to_string(),
                                                "显示完整合成图".to_string(),
                                                thumb.max.x + 8.0,
                                            )
                                        };
                                        if idx == 0 {
                                            let tex = self.st.composite_thumb_texture();
                                            paint_thumb_box(
                                                ui.painter(),
                                                thumb,
                                                tex.as_ref(),
                                                false,
                                                row_resp.hovered(),
                                                &pal,
                                            );
                                        }
                                        let text_w = (row.max.x - 8.0 - text_x).max(20.0);
                                        let text_col = if item.map(|it| it.visible).unwrap_or(true)
                                        {
                                            pal.ink
                                        } else {
                                            pal.muted
                                        };
                                        ui.painter().text(
                                            pos2(text_x, row.center().y - 9.0),
                                            Align2::LEFT_CENTER,
                                            ellipsize_middle(
                                                ui.painter(),
                                                &label,
                                                theme::font_regular(11.5),
                                                text_w,
                                            ),
                                            if row_selected || checked {
                                                theme::font_medium(11.5)
                                            } else {
                                                theme::font_regular(11.5)
                                            },
                                            text_col,
                                        );
                                        ui.painter().text(
                                            pos2(text_x, row.center().y + 11.0),
                                            Align2::LEFT_CENTER,
                                            ellipsize_middle(
                                                ui.painter(),
                                                &subtitle,
                                                theme::font_caption(),
                                                text_w,
                                            ),
                                            theme::font_caption(),
                                            pal.muted,
                                        );

                                        let row_tip = if is_group {
                                            format!(
                                                "{label}\n单击单独查看这一组；点眼睛叠加整组；点文件夹或箭头展开/收起"
                                            )
                                        } else {
                                            format!(
                                                "{label}\n单击单独查看此图层；点左侧眼睛图标可自由组合多个图层叠加显示"
                                            )
                                        };
                                        let _ = drawer_tooltip(
                                            row_resp.clone(),
                                            &row_tip,
                                            "",
                                        );
                                        if row_resp.clicked() {
                                            self.st.select_psd_layer(li);
                                        }
                                    }
                                });
                        }
                    }
                }
            });
    }

    fn thumb_filter_bar(
        &mut self,
        panel: &mut Ui,
        drawer_rect: Rect,
        body_top: f32,
        pal: &kakaview_core::theme::Palette,
    ) -> f32 {
        let bar_rect = Rect::from_min_max(
            pos2(drawer_rect.min.x + 10.0, body_top + 2.0),
            pos2(drawer_rect.max.x - 10.0, body_top + 62.0),
        );
        let mut bar_ui = panel.new_child(egui::UiBuilder::new().max_rect(bar_rect));
        bar_ui.spacing_mut().item_spacing = vec2(4.0, 4.0);
        bar_ui.spacing_mut().button_padding = vec2(6.0, 2.0);
        bar_ui.spacing_mut().interact_size.y = 22.0;

        let search_frame = Frame::new()
            .fill(pal.surface_muted)
            .stroke(Stroke::new(1.0, pal.border.gamma_multiply(0.5)))
            .corner_radius(CornerRadius::same(6))
            .inner_margin(Margin {
                left: 7,
                right: 7,
                top: 2,
                bottom: 2,
            });
        let mut q = self.st.search_query.clone();
        let search_resp = bar_ui.add_sized(
            vec2(bar_rect.width(), 28.0),
            egui::TextEdit::singleline(&mut q)
                .id(egui::Id::new("thumb_search_input"))
                .hint_text(
                    egui::RichText::new("搜索文件名…")
                        .font(theme::font_regular(11.0))
                        .color(pal.faint),
                )
                .font(theme::font_regular(11.0))
                .frame(search_frame)
                .desired_width(bar_rect.width() - 14.0),
        );
        if self.st.focus_thumb_search {
            search_resp.request_focus();
            self.st.focus_thumb_search = false;
        }
        if search_resp.changed() {
            self.st.set_search_query(q);
        }

        bar_ui.add_space(2.0);
        let (filter_row, _) = bar_ui.allocate_exact_size(vec2(bar_rect.width(), 26.0), Sense::hover());
        let mut row_ui = bar_ui.new_child(
            egui::UiBuilder::new().max_rect(filter_row).layout(
                egui::Layout::left_to_right(egui::Align::Center).with_main_wrap(false),
            ),
        );
        row_ui.spacing_mut().item_spacing.x = 4.0;

        let mut fav = self.st.browse_filter.favorites_only;
        if draw_fav_filter_button(&mut row_ui, Id::new("thumb-filter-fav"), &mut fav, pal) {
            self.st.browse_filter.favorites_only = fav;
            self.st.refresh_browse_view();
        }

        let cur_ext = self.st.browse_filter.format_ext.clone().unwrap_or_default();
        let ext_label = if cur_ext.is_empty() {
            "全部格式".to_string()
        } else {
            format!(".{cur_ext}")
        };
        let mut exts: Vec<String> = self
            .st
            .all_files
            .iter()
            .filter_map(|p| p.extension().map(|e| e.to_string_lossy().to_lowercase()))
            .collect();
        exts.sort();
        exts.dedup();
        let all_tags = self.st.config.all_tags();
        let has_tags = !all_tags.is_empty();
        let show_clear = self.st.is_browse_filtered();
        let reserve = 64.0
            + 4.0
            + if has_tags { 4.0 + 68.0 } else { 0.0 }
            + if show_clear { 4.0 + 22.0 } else { 0.0 };
        let ext_w = (filter_row.width() - reserve).clamp(56.0, 96.0);
        widgets::dropdown(
            &mut row_ui,
            Id::new("thumb-filter-ext"),
            &ext_label,
            ext_w,
            |ui| {
                ui.set_min_width(192.0);
                ui.set_max_width(192.0);
                ui.spacing_mut().item_spacing = vec2(0.0, 1.0);
                if widgets::menu_item(
                    ui,
                    cur_ext.is_empty().then_some(Icon::Check),
                    "全部格式",
                    "",
                    false,
                )
                .clicked()
                {
                    self.st.browse_filter.format_ext = None;
                    self.st.refresh_browse_view();
                }
                for e in &exts {
                    let label = format!(".{e}");
                    if widgets::menu_item(
                        ui,
                        (cur_ext == *e).then_some(Icon::Check),
                        &label,
                        "",
                        false,
                    )
                    .clicked()
                    {
                        self.st.browse_filter.format_ext = Some(e.clone());
                        self.st.refresh_browse_view();
                    }
                }
            },
        );

        if has_tags {
            let cur_tag = self.st.browse_filter.tag.clone().unwrap_or_default();
            let tag_label = if cur_tag.is_empty() {
                "标签".to_string()
            } else {
                ellipsize_middle(row_ui.painter(), &cur_tag, theme::font_regular(11.0), 42.0)
            };
            widgets::dropdown(
                &mut row_ui,
                Id::new("thumb-filter-tag"),
                &tag_label,
                68.0,
                |ui| {
                    ui.set_min_width(192.0);
                    ui.set_max_width(192.0);
                    ui.spacing_mut().item_spacing = vec2(0.0, 1.0);
                    if widgets::menu_item(
                        ui,
                        cur_tag.is_empty().then_some(Icon::Check),
                        "全部标签",
                        "",
                        false,
                    )
                    .clicked()
                    {
                        self.st.browse_filter.tag = None;
                        self.st.refresh_browse_view();
                    }
                    for t in &all_tags {
                        let sel = cur_tag.to_lowercase() == t.to_lowercase();
                        if widgets::menu_item(ui, sel.then_some(Icon::Check), t, "", false).clicked()
                        {
                            self.st.browse_filter.tag = Some(t.clone());
                            self.st.refresh_browse_view();
                        }
                    }
                },
            );
        }

        if show_clear {
            let (clear_rect, clear_resp) = row_ui.allocate_exact_size(
                vec2(row_ui.available_width().max(22.0), 22.0),
                Sense::click(),
            );
            if clear_resp.hovered() {
                row_ui.painter().rect_filled(
                    clear_rect,
                    CornerRadius::same(6),
                    pal.surface_hover,
                );
            }
            icons::draw(
                row_ui.painter(),
                Icon::Close,
                pos2(clear_rect.max.x - 11.0, clear_rect.center().y),
                11.0,
                if clear_resp.hovered() { pal.ink } else { pal.muted },
            );
            let clear_resp = drawer_tooltip(clear_resp, "清除搜索与全部筛选", "");
            if clear_resp.clicked() {
                self.st.clear_browse_filters();
            }
        }
        bar_rect.max.y + 4.0
    }

    pub fn draw_overlay_info_drawer(
        &mut self,
        ui: &mut egui::Ui,
        win_rect: egui::Rect,
        top_offset: f32,
        bottom_offset: f32,
    ) {
        ui.ctx().data_mut(|d| {
            d.insert_temp(Id::new("kv-drawer-right-rect"), None::<egui::Rect>);
        });
        let open =
            self.st.info_open && self.st.has_files() && !self.clean_mode && !self.fullscreen;
        let progress = if self.fullscreen {
            0.0
        } else {
            theme::anim_bool(
                ui.ctx(),
                Id::new("overlay-info-drawer"),
                open,
                theme::Motion::Base,
            )
        };
        if progress <= 0.005 || self.clean_mode || self.fullscreen {
            return;
        }
        let Some(path) = self.st.current_path().map(Path::to_path_buf) else {
            return;
        };

        let w = if win_rect.width() < 340.0 {
            (win_rect.width() - 28.0)
                .max(220.0)
                .min(win_rect.width() - 20.0)
        } else {
            theme::DRAWER_W
        };
        let right = win_rect.max.x - 14.0;
        let top = win_rect.min.y + top_offset;
        let bottom = win_rect.max.y - bottom_offset;
        if bottom - top < 160.0 {
            return;
        }

        let slide = (1.0 - progress) * 24.0;
        let drawer_rect =
            Rect::from_min_max(pos2(right - w + slide, top), pos2(right + slide, bottom));
        ui.ctx().data_mut(|d| {
            d.insert_temp(Id::new("kv-drawer-right-rect"), Some(drawer_rect));
            let mut rects = d
                .get_temp::<Vec<egui::Rect>>(Id::new("kv-drawer-rects"))
                .unwrap_or_default();
            rects.push(drawer_rect);
            d.insert_temp(Id::new("kv-drawer-rects"), rects);
        });
        let pal = theme::active_palette();

        let fname = path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .to_string();
        let ext = path
            .extension()
            .and_then(|s| s.to_str())
            .unwrap_or("IMG")
            .to_uppercase();
        let dir_str = path
            .parent()
            .map(|d| d.to_string_lossy().to_string())
            .unwrap_or_default();
        let (file_size, mtime) = self.file_meta(&path);
        let mtime_short: String = mtime.chars().take(16).collect();
        let exif = self.exif_for(&path);
        let erows = exif.as_ref().map(|e| e.rows()).unwrap_or_default();
        let loc = exif.as_ref().and_then(|e| e.location.clone());
        let has_exif = !erows.is_empty() || loc.is_some();

        let prov = self
            .st
            .view
            .as_ref()
            .map(|v| v.provisional)
            .unwrap_or(false);
        let dims = if self.st.meta.width > 0 && self.st.meta.height > 0 && !prov {
            Some((self.st.meta.width, self.st.meta.height))
        } else {
            None
        };
        let ratio_text = dims.map(|(dw, dh)| theme::aspect_label(dw, dh));
        let dim_text = dims.map(|(dw, dh)| format!("{} × {}", dw, dh));
        let color_mode = self.st.meta.color_mode.clone();
        let bit_depth = self.st.meta.bit_depth.clone();
        let dpi = self.st.meta.dpi.clone();
        let page_count = self.st.page_count;
        let extra_note = {
            let s = self.st.meta.extra.trim();
            if s.is_empty() {
                None
            } else {
                Some(s.to_string())
            }
        };
        let page = self.st.page;
        let layer_count = self.st.layers.iter().filter(|l| !l.is_group).count();
        let group_count = self.st.layers.iter().filter(|l| l.is_group).count();
        let tags = self.st.config.tags_for(&path);

        egui::Area::new(Id::new("overlay-info-drawer-area"))
            .order(egui::Order::Middle)
            .fixed_pos(drawer_rect.min)
            .show(ui.ctx(), |ui| {
                ui.expand_to_include_rect(drawer_rect);
                let mut sh = pal.shadow_panel;
                sh.color = sh.color.gamma_multiply(progress);
                ui.painter()
                    .add(sh.as_shape(drawer_rect, CornerRadius::same(DRAWER_RADIUS)));
                ui.painter().rect_filled(
                    drawer_rect,
                    CornerRadius::same(DRAWER_RADIUS),
                    pal.surface.gamma_multiply(progress),
                );
                ui.painter().rect_stroke(
                    drawer_rect,
                    CornerRadius::same(DRAWER_RADIUS),
                    Stroke::new(1.0, pal.border.gamma_multiply(progress)),
                    StrokeKind::Inside,
                );
                let mut panel = ui.new_child(egui::UiBuilder::new().max_rect(drawer_rect));
                panel.set_opacity(progress);
                panel.set_clip_rect(drawer_rect.shrink(1.0));

                let head_cy = drawer_rect.min.y + 22.0;
                panel.painter().text(
                    pos2(drawer_rect.min.x + 16.0, head_cy),
                    Align2::LEFT_CENTER,
                    "信息",
                    theme::font_semibold(12.0),
                    pal.ink,
                );
                let close_rect = Rect::from_center_size(
                    pos2(drawer_rect.max.x - 16.0 - 14.0, head_cy),
                    vec2(28.0, 28.0),
                );
                if close_button(&mut panel, close_rect, "收起信息面板", "I", &pal) {
                    self.st.set_info_panel(false, win_rect.width());
                }
                panel.painter().line_segment(
                    [
                        pos2(drawer_rect.min.x + 12.0, drawer_rect.min.y + 44.0),
                        pos2(drawer_rect.max.x - 12.0, drawer_rect.min.y + 44.0),
                    ],
                    Stroke::new(1.0, pal.border.gamma_multiply(0.6)),
                );

                let footer_h = 62.0;
                let body_rect = Rect::from_min_max(
                    pos2(drawer_rect.min.x + 16.0, drawer_rect.min.y + 44.0),
                    pos2(drawer_rect.max.x - 16.0, drawer_rect.max.y - footer_h),
                );
                let mut body = panel.new_child(egui::UiBuilder::new().max_rect(body_rect));
                body.set_clip_rect(body_rect);
                body.spacing_mut().scroll.bar_width = 4.0;
                body.spacing_mut().scroll.bar_inner_margin = 1.0;
                body.spacing_mut().scroll.bar_outer_margin = 1.0;

                let _scroll_out = egui::ScrollArea::vertical()
                    .id_salt("overlay-info-scroll")
                    .auto_shrink([false, false])
                    .max_height(body_rect.height())
                    .show(&mut body, |ui| {
                        ui.spacing_mut().item_spacing = vec2(0.0, 0.0);
                        ui.add_space(10.0);

                        let card_w = ui.available_width();
                        let (card_rect, _) =
                            ui.allocate_exact_size(vec2(card_w, 74.0), Sense::hover());
                        ui.painter()
                            .rect_filled(card_rect, theme::RADIUS_CARD, pal.info_card_bg);
                        ui.painter().rect_stroke(
                            card_rect,
                            theme::RADIUS_CARD,
                            Stroke::new(1.0, pal.border.gamma_multiply(0.7)),
                            StrokeKind::Inside,
                        );
                        let inner = card_rect.shrink(12.0);
                        let mut card_ui =
                            ui.new_child(egui::UiBuilder::new().max_rect(inner).layout(
                                egui::Layout::top_down(egui::Align::Min).with_main_wrap(false),
                            ));
                        card_ui.set_clip_rect(inner);
                        card_ui.spacing_mut().item_spacing = vec2(0.0, 0.0);
                        let title_resp = card_ui.add(
                            egui::Label::new(
                                egui::RichText::new(&fname)
                                    .font(theme::font_semibold(14.0))
                                    .color(pal.ink),
                            )
                            .wrap_mode(egui::TextWrapMode::Truncate)
                            .selectable(false)
                            .show_tooltip_when_elided(false),
                        );
                        if title_resp.hovered()
                            && !egui::Popup::is_any_open(&ui.ctx())
                            && !widgets::menu_keyboard_active(&ui.ctx())
                        {
                            let _ = title_resp.clone().on_hover_text(&fname);
                        }
                        card_ui.add_space(8.0);
                        card_ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing = vec2(5.0, 5.0);
                            info_chip_on_card(ui, &ext, false);
                            if let Some(r) = &ratio_text {
                                info_chip_on_card(ui, r, true);
                            }
                            if let Some(d) = &dim_text {
                                info_chip_on_card(ui, d, true);
                            }
                        });

                        if has_exif {
                            sec_divider(ui);
                            sec_label(ui, "拍摄参数");
                            for (k, v) in &erows {
                                let label = if *k == "拍摄" { "时间" } else { k };
                                kv_row(ui, label, v);
                            }
                            if let Some(l) = &loc {
                                kv_row(ui, "地点", l);
                            }
                        }

                        sec_divider(ui);
                        sec_label(ui, "文件");
                        kv_row(ui, "大小", &theme::format_bytes(file_size));
                        if !mtime_short.is_empty() {
                            kv_row(ui, "修改时间", &mtime_short);
                        }
                        if !color_mode.is_empty() || !bit_depth.is_empty() {
                            let color_text = if !color_mode.is_empty() && !bit_depth.is_empty() {
                                if color_mode.contains(&bit_depth) {
                                    color_mode.clone()
                                } else {
                                    format!("{} · {}", color_mode, bit_depth)
                                }
                            } else if !color_mode.is_empty() {
                                color_mode.clone()
                            } else {
                                bit_depth.clone()
                            };
                            kv_row(ui, "色彩", &color_text);
                        }
                        if !dpi.is_empty() {
                            kv_row(ui, "分辨率", &dpi);
                        }
                        if page_count > 1 {
                            kv_row(ui, "页码", &format!("第 {} / {} 页", page + 1, page_count));
                        }
                        if layer_count > 0 {
                            if group_count > 0 {
                                kv_row(
                                    ui,
                                    "图层",
                                    &format!("{} 层 · {} 组", layer_count, group_count),
                                );
                            } else {
                                kv_row(ui, "图层", &format!("{} 个", layer_count));
                            }
                        }
                        if let Some(note) = &extra_note {
                            kv_row(ui, "说明", note);
                        }
                        if location_row(ui, &path, &dir_str) {
                            self.st.toast_accent("已复制文件路径");
                        }

                        let add_path_id = Id::new("info-tag-add-path");
                        let add_draft_id = Id::new("info-tag-add-draft");
                        let focus_once_id = Id::new("info-tag-add-focus-once");
                        let add_active_path: Option<PathBuf> =
                            ui.ctx().data(|d| d.get_temp(add_path_id)).flatten();
                        let mut adding_this = add_active_path.as_ref() == Some(&path);
                        if let Some(open_path) = &add_active_path {
                            if open_path != &path {
                                adding_this = false;
                                ui.ctx().data_mut(|d| {
                                    d.insert_temp(add_path_id, None::<PathBuf>);
                                    d.insert_temp(add_draft_id, String::new());
                                    d.insert_temp(focus_once_id, false);
                                });
                            }
                        }

                        sec_divider(ui);
                        let (tag_head, _) = ui
                            .allocate_exact_size(vec2(ui.available_width(), 22.0), Sense::hover());
                        ui.painter().text(
                            pos2(tag_head.min.x, tag_head.center().y),
                            Align2::LEFT_CENTER,
                            "标签",
                            theme::font_semibold(11.0),
                            pal.muted,
                        );
                        let plus_rect = Rect::from_center_size(
                            pos2(tag_head.max.x - 11.0, tag_head.center().y),
                            vec2(22.0, 22.0),
                        );
                        let pencil_rect = Rect::from_center_size(
                            pos2(tag_head.max.x - 35.0, tag_head.center().y),
                            vec2(22.0, 22.0),
                        );
                        let pencil = ui.interact(
                            pencil_rect,
                            Id::new("overlay-info-tag-edit"),
                            Sense::click(),
                        );
                        if pencil.hovered() {
                            ui.painter().rect_filled(
                                pencil_rect,
                                CornerRadius::same(6),
                                pal.surface_hover,
                            );
                        }
                        icons::draw(
                            ui.painter(),
                            Icon::Edit,
                            pencil_rect.center(),
                            12.5,
                            if pencil.hovered() { pal.ink } else { pal.faint },
                        );
                        let _ = drawer_tooltip(pencil.clone(), "批量编辑标签（逗号分隔）", "");
                        if pencil.clicked() {
                            self.tag_edit_path = Some(path.clone());
                            self.tag_edit_text = self.st.config.tags_for(&path).join(", ");
                            ui.ctx().data_mut(|d| {
                                d.insert_temp(add_path_id, None::<PathBuf>);
                                d.insert_temp(add_draft_id, String::new());
                                d.insert_temp(focus_once_id, false);
                            });
                        }

                        let plus = ui.interact(
                            plus_rect,
                            Id::new("overlay-info-tag-plus"),
                            Sense::click(),
                        );
                        if plus.hovered() || adding_this {
                            ui.painter().rect_filled(
                                plus_rect,
                                CornerRadius::same(6),
                                pal.surface_hover,
                            );
                        }
                        icons::draw(
                            ui.painter(),
                            Icon::Plus,
                            plus_rect.center(),
                            13.0,
                            if plus.hovered() || adding_this {
                                pal.ink
                            } else {
                                pal.faint
                            },
                        );
                        let _ = drawer_tooltip(plus.clone(), "添加标签", "");
                        if plus.clicked() {
                            if adding_this {
                                ui.ctx().data_mut(|d| {
                                    d.insert_temp(add_path_id, None::<PathBuf>);
                                    d.insert_temp(add_draft_id, String::new());
                                    d.insert_temp(focus_once_id, false);
                                });
                                ui.ctx().memory_mut(|m| m.stop_text_input());
                            } else {
                                self.tag_edit_path = None;
                                ui.ctx().data_mut(|d| {
                                    d.insert_temp(add_path_id, Some(path.clone()));
                                    d.insert_temp(add_draft_id, String::new());
                                    d.insert_temp(focus_once_id, false);
                                });
                            }
                        }

                        ui.add_space(6.0);
                        let editing_this = self
                            .tag_edit_path
                            .as_ref()
                            .map(|p| p == &path)
                            .unwrap_or(false);
                        if editing_this {
                            let resp = ui.add(
                                egui::TextEdit::singleline(&mut self.tag_edit_text)
                                    .id(Id::new("info-tag-batch-input"))
                                    .hint_text("逗号分隔，回车保存")
                                    .desired_width(ui.available_width()),
                            );
                            let batch_focus_id = Id::new("info-tag-batch-focused");
                            let batch_focused_once: bool = ui
                                .ctx()
                                .data(|d| d.get_temp(batch_focus_id))
                                .unwrap_or(false);
                            if !batch_focused_once {
                                resp.request_focus();
                                ui.ctx().data_mut(|d| d.insert_temp(batch_focus_id, true));
                            }
                            let enter =
                                ui.input(|i| i.key_pressed(egui::Key::Enter)) && resp.has_focus();
                            if resp.lost_focus() || enter {
                                let parsed: Vec<String> = self
                                    .tag_edit_text
                                    .split([',', '，'])
                                    .map(|s| s.trim().to_string())
                                    .collect();
                                self.st.config.set_tags(&path, parsed);
                                self.st.save_config_async();
                                self.tag_edit_path = None;
                                ui.ctx().data_mut(|d| d.insert_temp(batch_focus_id, false));
                            }
                        } else {
                            if !tags.is_empty() {
                                let mut removed_tag: Option<String> = None;
                                ui.horizontal_wrapped(|ui| {
                                    ui.spacing_mut().item_spacing = vec2(5.0, 6.0);
                                    for (ti, tag) in tags.iter().enumerate() {
                                        if let Some(removed) = tag_chip(ui, tag, ti) {
                                            removed_tag = Some(removed);
                                        }
                                    }
                                });
                                if let Some(tag_to_remove) = removed_tag {
                                    let remaining: Vec<String> = self
                                        .st
                                        .config
                                        .tags_for(&path)
                                        .into_iter()
                                        .filter(|t| t != &tag_to_remove)
                                        .collect();
                                    self.st.config.set_tags(&path, remaining);
                                    self.st.save_config_async();
                                }
                            }
                            if adding_this {
                                let mut draft: String = ui
                                    .ctx()
                                    .data(|d| d.get_temp(add_draft_id))
                                    .unwrap_or_default();
                                let add_row_w = ui.available_width();
                                let (add_row, _) =
                                    ui.allocate_exact_size(vec2(add_row_w, 28.0), Sense::hover());
                                let close_rect = Rect::from_center_size(
                                    pos2(add_row.max.x - 12.0, add_row.center().y),
                                    vec2(22.0, 22.0),
                                );
                                let edit_rect = Rect::from_min_max(
                                    add_row.min,
                                    pos2(add_row.max.x - 26.0, add_row.max.y),
                                );
                                let mut edit_ui = ui.new_child(
                                    egui::UiBuilder::new()
                                        .max_rect(edit_rect)
                                        .layout(egui::Layout::left_to_right(egui::Align::Center)),
                                );
                                edit_ui.set_clip_rect(edit_rect);
                                let edit = edit_ui.add_sized(
                                    edit_rect.size(),
                                    egui::TextEdit::singleline(&mut draft)
                                        .id(Id::new("info-tag-add-input"))
                                        .hint_text("输入标签，回车添加")
                                        .font(theme::font_regular(11.5))
                                        .desired_width(edit_rect.width()),
                                );
                                let already_focused_once: bool = ui
                                    .ctx()
                                    .data(|d| d.get_temp(focus_once_id))
                                    .unwrap_or(false);
                                if !already_focused_once {
                                    edit.request_focus();
                                    ui.ctx().data_mut(|d| d.insert_temp(focus_once_id, true));
                                }
                                let enter_pressed = (edit.has_focus() || edit.lost_focus())
                                    && ui.input(|i| i.key_pressed(egui::Key::Enter));
                                let esc_pressed = (edit.has_focus() || edit.lost_focus())
                                    && ui.input(|i| i.key_pressed(egui::Key::Escape));
                                if enter_pressed {
                                    let trimmed = draft.trim();
                                    if !trimmed.is_empty() && trimmed.chars().count() <= 24 {
                                        let mut next_tags = self.st.config.tags_for(&path);
                                        next_tags.push(trimmed.to_string());
                                        self.st.config.set_tags(&path, next_tags);
                                        self.st.save_config_async();
                                    }
                                    draft.clear();
                                    edit.request_focus();
                                } else if esc_pressed {
                                    draft.clear();
                                    ui.ctx().data_mut(|d| {
                                        d.insert_temp(add_path_id, None::<PathBuf>);
                                        d.insert_temp(focus_once_id, false);
                                    });
                                    ui.ctx().memory_mut(|m| m.stop_text_input());
                                } else if already_focused_once && edit.lost_focus() {
                                    let clicked_outside = ui.input(|i| {
                                        i.pointer.any_click()
                                            && i.pointer.interact_pos().is_some_and(|p| {
                                                !edit_rect.contains(p) && !close_rect.contains(p)
                                            })
                                    });
                                    if clicked_outside {
                                        draft.clear();
                                        ui.ctx().data_mut(|d| {
                                            d.insert_temp(add_path_id, None::<PathBuf>);
                                            d.insert_temp(focus_once_id, false);
                                        });
                                    } else {
                                        edit.request_focus();
                                    }
                                }

                                ui.ctx().data_mut(|d| d.insert_temp(add_draft_id, draft));
                                let close_resp = ui.interact(
                                    close_rect,
                                    Id::new("info-tag-add-close"),
                                    Sense::click(),
                                );
                                if close_resp.hovered() {
                                    ui.painter().rect_filled(
                                        close_rect,
                                        CornerRadius::same(6),
                                        pal.surface_hover,
                                    );
                                }
                                icons::draw(
                                    ui.painter(),
                                    Icon::Close,
                                    close_rect.center(),
                                    10.0,
                                    if close_resp.hovered() {
                                        pal.ink
                                    } else {
                                        pal.muted
                                    },
                                );
                                let close_resp = drawer_tooltip(close_resp, "完成添加", "");
                                if close_resp.clicked() {
                                    ui.ctx().data_mut(|d| {
                                        d.insert_temp(add_path_id, None::<PathBuf>);
                                        d.insert_temp(add_draft_id, String::new());
                                        d.insert_temp(focus_once_id, false);
                                    });
                                    ui.ctx().memory_mut(|m| m.stop_text_input());
                                }
                            } else if tags.is_empty() {
                                ui.horizontal(|ui| {
                                    ui.spacing_mut().item_spacing.x = 8.0;
                                    let (r, _) = ui.allocate_exact_size(
                                        vec2(62.0, 24.0),
                                        Sense::hover(),
                                    );
                                    ui.painter().text(
                                        pos2(r.min.x, r.center().y),
                                        Align2::LEFT_CENTER,
                                        "未添加标签",
                                        theme::font_regular(11.0),
                                        pal.muted,
                                    );
                                    let add_btn = widgets::Button::new("+ 添加标签")
                                        .variant(widgets::ButtonVariant::Secondary)
                                        .size(widgets::ButtonSize::Sm)
                                        .show(
                                            ui,
                                            Id::new("info-tag-empty-add-btn"),
                                        );
                                    if add_btn.clicked() {
                                        self.tag_edit_path = None;
                                        ui.ctx().data_mut(|d| {
                                            d.insert_temp(add_path_id, Some(path.clone()));
                                            d.insert_temp(add_draft_id, String::new());
                                            d.insert_temp(focus_once_id, false);
                                        });
                                    }
                                });
                            }
                        }
                    });

                // 固定底部操作栏：不随元数据滚动，任何 DPI / 窗口高度下都完整可见
                let footer_top = drawer_rect.max.y - footer_h;
                let mut foot =
                    panel.new_child(egui::UiBuilder::new().max_rect(Rect::from_min_max(
                        pos2(drawer_rect.min.x + 14.0, footer_top),
                        pos2(drawer_rect.max.x - 14.0, drawer_rect.max.y),
                    )));
                foot.set_clip_rect(foot.max_rect());
                foot.spacing_mut().item_spacing = vec2(8.0, 0.0);
                foot.painter().line_segment(
                    [
                        pos2(drawer_rect.min.x + 12.0, footer_top + 1.0),
                        pos2(drawer_rect.max.x - 12.0, footer_top + 1.0),
                    ],
                    Stroke::new(1.0, pal.border.gamma_multiply(0.6)),
                );
                foot.add_space(14.0);
                let (foot_row, _) =
                    foot.allocate_exact_size(vec2(foot.available_width(), 32.0), Sense::hover());
                let half_w = ((foot_row.width() - 8.0) * 0.5).max(60.0);
                let left_ui_rect = Rect::from_min_size(foot_row.min, vec2(half_w, 32.0));
                let right_ui_rect = Rect::from_min_size(
                    pos2(foot_row.min.x + half_w + 8.0, foot_row.min.y),
                    vec2(half_w, 32.0),
                );
                let mut left_ui =
                    foot.new_child(egui::UiBuilder::new().max_rect(left_ui_rect).layout(
                        egui::Layout::left_to_right(egui::Align::Center).with_main_wrap(false),
                    ));
                left_ui.set_clip_rect(left_ui_rect);
                let copy_btn = widgets::Button::new("复制图片")
                    .icon(Icon::Copy)
                    .variant(widgets::ButtonVariant::Secondary)
                    .size(widgets::ButtonSize::Md)
                    .full_width(true)
                    .show(&mut left_ui, Id::new("overlay-act-copy"));
                if drawer_tooltip(copy_btn, "复制图片到剪贴板", "Ctrl+C").clicked() {
                    self.st.copy_image_async();
                }

                let mut right_ui =
                    foot.new_child(egui::UiBuilder::new().max_rect(right_ui_rect).layout(
                        egui::Layout::left_to_right(egui::Align::Center).with_main_wrap(false),
                    ));
                right_ui.set_clip_rect(right_ui_rect);
                let ps_btn = widgets::Button::new("在 PS 中打开")
                    .icon(Icon::Ps)
                    .variant(widgets::ButtonVariant::Secondary)
                    .size(widgets::ButtonSize::Md)
                    .full_width(true)
                    .show(&mut right_ui, Id::new("overlay-act-ps"));
                if drawer_tooltip(ps_btn, "在 Photoshop 中打开", "P").clicked() {
                    self.st.open_in_ps(&path);
                }
            });
    }
}

fn info_chip_on_card(ui: &mut Ui, text: &str, numeric: bool) {
    let pal = theme::active_palette();
    let font = if numeric {
        theme::font_number(11.0)
    } else {
        theme::font_medium(11.0)
    };
    let tw = ui
        .painter()
        .layout_no_wrap(text.to_string(), font.clone(), pal.muted)
        .size()
        .x;
    let w = tw + 12.0;
    let (rect, _) = ui.allocate_exact_size(vec2(w, 20.0), Sense::hover());
    ui.painter()
        .rect_filled(rect, CornerRadius::same(5), pal.surface);
    ui.painter().rect_stroke(
        rect,
        CornerRadius::same(5),
        Stroke::new(1.0, pal.border.gamma_multiply(0.7)),
        StrokeKind::Inside,
    );
    ui.painter()
        .text(rect.center(), Align2::CENTER_CENTER, text, font, pal.muted);
}

fn tag_chip(ui: &mut Ui, tag: &str, idx: usize) -> Option<String> {
    let pal = theme::active_palette();
    let font = theme::font_medium(11.0);
    let label = ellipsize_middle(ui.painter(), tag, font.clone(), 138.0);
    let tw = ui
        .painter()
        .layout_no_wrap(label.clone(), font.clone(), pal.ink_soft)
        .size()
        .x;
    let w = (tw + 30.0).min(168.0).max(38.0);
    let (rect, _) = ui.allocate_exact_size(vec2(w, 22.0), Sense::hover());
    let chip_resp = ui.interact(rect, Id::new(("info-tag-chip", idx, tag)), Sense::hover());
    let close_rect = Rect::from_min_max(pos2(rect.max.x - 20.0, rect.min.y), rect.max);
    let close_resp = ui.interact(
        close_rect,
        Id::new(("info-tag-chip-del", idx, tag)),
        Sense::click(),
    );
    let bg = if close_resp.hovered() || chip_resp.hovered() {
        pal.surface_hover
    } else {
        pal.chip_bg
    };
    ui.painter().rect_filled(rect, CornerRadius::same(6), bg);
    ui.painter().rect_stroke(
        rect,
        CornerRadius::same(6),
        Stroke::new(1.0, pal.border.gamma_multiply(0.6)),
        StrokeKind::Inside,
    );
    ui.painter().text(
        pos2(rect.min.x + 8.0, rect.center().y),
        Align2::LEFT_CENTER,
        &label,
        font,
        pal.ink_soft,
    );
    icons::draw(
        ui.painter(),
        Icon::Close,
        pos2(rect.max.x - 10.0, rect.center().y),
        9.0,
        if close_resp.hovered() {
            pal.ink
        } else {
            pal.muted
        },
    );
    if close_resp.hovered() {
        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
    }
    let _ = drawer_tooltip(close_resp.clone(), "删除标签", "");
    if close_resp.clicked() {
        Some(tag.to_string())
    } else {
        None
    }
}

fn sec_divider(ui: &mut Ui) {
    let pal = theme::active_palette();
    ui.add_space(8.0);
    let (r, _) = ui.allocate_exact_size(vec2(ui.available_width(), 1.0), Sense::hover());
    ui.painter()
        .rect_filled(r, 0.0, pal.border.gamma_multiply(0.6));
    ui.add_space(8.0);
}

fn sec_label(ui: &mut Ui, text: &str) {
    let pal = theme::active_palette();
    ui.add_space(2.0);
    let (r, _) = ui.allocate_exact_size(vec2(ui.available_width(), 18.0), Sense::hover());
    ui.painter().text(
        pos2(r.min.x, r.center().y),
        Align2::LEFT_CENTER,
        text,
        theme::font_semibold(11.0),
        pal.muted,
    );
    ui.add_space(4.0);
}

fn kv_row(ui: &mut Ui, key: &str, value: &str) {
    let pal = theme::active_palette();
    let font_k = theme::font_regular(11.5);
    let font_v = theme::font_regular(11.5);
    let row_w = ui.available_width();
    let kw = ui
        .painter()
        .layout_no_wrap(key.to_string(), font_k.clone(), pal.muted)
        .size()
        .x;
    let max_vw = (row_w - kw - 14.0).max(36.0);
    let (rect, _) = ui.allocate_exact_size(vec2(row_w, 23.0), Sense::hover());
    ui.painter().text(
        pos2(rect.min.x, rect.center().y),
        Align2::LEFT_CENTER,
        key,
        font_k,
        pal.muted,
    );
    let val_rect = Rect::from_min_max(pos2(rect.min.x + kw + 10.0, rect.min.y), rect.max);
    let galley = val_ui_layout_galley(ui, value, font_v.clone(), pal.ink, max_vw);
    let gw = galley.size().x.min(max_vw).max(10.0);
    let line_rect = Rect::from_min_max(
        pos2(val_rect.max.x - gw - 2.0, rect.min.y),
        pos2(val_rect.max.x, rect.max.y),
    );
    let mut label_ui = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(line_rect)
            .layout(egui::Layout::left_to_right(egui::Align::Center).with_main_wrap(false)),
    );
    label_ui.set_clip_rect(val_rect);
    label_ui.add(
        egui::Label::new(egui::RichText::new(value).font(font_v).color(pal.ink))
            .wrap_mode(egui::TextWrapMode::Truncate)
            .selectable(true),
    );
}

fn val_ui_layout_galley(
    ui: &Ui,
    value: &str,
    font: FontId,
    color: Color32,
    max_w: f32,
) -> std::sync::Arc<egui::Galley> {
    let mut job = egui::text::LayoutJob::single_section(
        value.to_owned(),
        egui::TextFormat::simple(font, color),
    );
    job.wrap.max_width = max_w;
    job.wrap.max_rows = 1;
    job.wrap.break_anywhere = true;
    ui.fonts_mut(|f| f.layout_job(job))
}

fn location_row(ui: &mut Ui, path: &Path, dir_str: &str) -> bool {
    let pal = theme::active_palette();
    let font_k = theme::font_regular(11.5);
    let font_v = theme::font_regular(11.5);
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 26.0), Sense::hover());
    let resp = ui.interact(rect, Id::new("overlay-info-loc"), Sense::click());
    let kw = ui
        .painter()
        .layout_no_wrap("位置".to_string(), font_k.clone(), pal.muted)
        .size()
        .x;
    let cy = rect.center().y;

    let loc_btn_rect = Rect::from_center_size(pos2(rect.max.x - 25.0, cy), vec2(50.0, 22.0));
    let copy_rect = Rect::from_center_size(pos2(rect.max.x - 60.0, cy), vec2(22.0, 22.0));
    let copy_resp = ui.interact(copy_rect, Id::new("overlay-info-loc-copy"), Sense::click());
    let loc_btn_resp = ui.interact(
        loc_btn_rect,
        Id::new("overlay-info-loc-open-btn"),
        Sense::click(),
    );
    let hovered_any = resp.hovered() || copy_resp.hovered() || loc_btn_resp.hovered();
    let t = theme::anim_bool(
        ui.ctx(),
        Id::new("overlay-info-loc-actions"),
        hovered_any,
        theme::Motion::Fast,
    );

    let icon_x = rect.min.x + kw + 10.0;
    let max_tw = (rect.width() - kw - 30.0).max(40.0);
    if t < 0.99 {
        let short = ellipsize_middle(ui.painter(), dir_str, font_v.clone(), max_tw);
        icons::draw(
            ui.painter(),
            Icon::Folder,
            pos2(icon_x, cy),
            12.5,
            pal.faint.gamma_multiply(1.0 - t),
        );
        ui.painter().text(
            pos2(icon_x + 15.0, cy),
            Align2::LEFT_CENTER,
            short,
            font_v,
            pal.muted.gamma_multiply(1.0 - t),
        );
    }

    if t > 0.01 {
        ui.painter().rect_filled(
            loc_btn_rect,
            CornerRadius::same(6),
            pal.surface.gamma_multiply(t),
        );
        ui.painter().rect_stroke(
            loc_btn_rect,
            CornerRadius::same(6),
            Stroke::new(1.0, pal.border.gamma_multiply(t)),
            StrokeKind::Inside,
        );
        if loc_btn_resp.hovered() {
            ui.painter().rect_filled(
                loc_btn_rect,
                CornerRadius::same(6),
                pal.surface_hover.gamma_multiply(t),
            );
        }
        let loc_font = theme::font_medium(11.0);
        let loc_tw = ui
            .painter()
            .layout_no_wrap("定位".to_string(), loc_font.clone(), pal.ink)
            .size()
            .x;
        let icon_cx = loc_btn_rect.center().x - (loc_tw + 13.0) * 0.5 + 6.0;
        icons::draw(
            ui.painter(),
            Icon::External,
            pos2(icon_cx, cy),
            11.0,
            pal.ink.gamma_multiply(t),
        );
        ui.painter().text(
            pos2(icon_cx + 8.0, cy),
            Align2::LEFT_CENTER,
            "定位",
            loc_font,
            pal.ink.gamma_multiply(t),
        );

        if copy_resp.hovered() {
            ui.painter().rect_filled(
                copy_rect,
                CornerRadius::same(6),
                pal.surface_hover.gamma_multiply(t),
            );
        } else {
            ui.painter().rect_filled(
                copy_rect,
                CornerRadius::same(6),
                pal.surface.gamma_multiply(t),
            );
        }
        icons::draw(
            ui.painter(),
            Icon::Copy,
            copy_rect.center(),
            11.0,
            pal.ink.gamma_multiply(t),
        );
    }

    if t > 0.5 {
        let _ = drawer_tooltip(copy_resp.clone(), "复制路径", "");
        let _ = drawer_tooltip(loc_btn_resp.clone(), "在文件夹中显示", "");
    } else if resp.hovered() {
        let _ = drawer_tooltip(resp.clone(), dir_str, "");
    }
    let copied = copy_resp.clicked();
    if copied {
        ui.ctx().copy_text(path.to_string_lossy().to_string());
    }
    if loc_btn_resp.clicked() || (resp.clicked() && !copy_resp.clicked()) {
        platform::reveal_in_folder(path);
    }
    copied
}

#[cfg(test)]
mod tests {
    use super::*;
    use kakaview_core::state::ViewerState;

    #[test]
    fn ui_thumb_panel_rapid_click_stress() {
        let dir = std::env::temp_dir().join(format!("kv-ui-thumb-stress-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let mut files = Vec::new();
        for i in 0..30 {
            let p = dir.join(format!("img_{i:02}.png"));
            image::RgbImage::from_pixel(1600 + i * 30, 1200, image::Rgb([i as u8 * 7, 80, 160]))
                .save(&p)
                .unwrap();
            files.push(p);
        }
        let ctx = egui::Context::default();
        kakaview_core::theme::install_fonts(&ctx);
        let _ = ctx.run_ui(
            egui::RawInput { max_texture_side: Some(16384), ..Default::default() },
            |_| {},
        );
        let mut st = ViewerState::new(kakaview_core::config::AppConfig::default());
        st.thumb_open = true;
        st.set_files(files, 0);
        let mut app = super::super::KakaViewApp {
            st,
            hwnd: None,
            ambient: kakaview_core::ambient::AmbientBg::new(),
            brand_tex: None,
            fullscreen: false,
            maximized: false,
            last_canvas_rect: Rect::from_min_size(pos2(0.0, 0.0), vec2(1280.0, 800.0)),
            fit_factor: 1.0,
            drop_active: false,
            ipc_rx: std::sync::mpsc::channel().1,
            assoc_open: false,
            settings_open: false,
            about_open: false,
            assoc_confirm_unreg: false,
            assoc_stats_cache: None,
            raw_press_pos: None,
            pan_last_pos: None,
            toolbar_active_until: 0.0,
            toolbar_hovered_last: false,
            toolbar_wait_for_pointer_move: false,
            toolbar_wait_pointer_pos: None,
            toolbar_last_path: None,
            rbtn_press_pos: None,
            rbtn_press_window_pos: None,
            rbtn_moved: false,
            rbtn_max_dist: 0.0,
            canvas_ctx_menu_open: false,
            ctx_menu_pos: pos2(0.0, 0.0),
            thumb_scroll_x: 0.0,
            cached_file_meta: None,
            cached_exif: None,
            recents_probe: None,
            tag_edit_path: None,
            tag_edit_text: String::new(),
            last_time_s: 0.0,
            clean_mode: false,
            isolated: true,
            last_saved_rect: None,
            last_saved_at: std::time::Instant::now(),
            space_press_start: None,
            last_wheel_nav: None,
            space_used_for_pan: false,
            window_on_top: false,
            last_window_title: String::new(),
            applied_window_on_top: true,
            last_fullscreen_for_level: false,
            ui_frames_drawn: 1,
            pending_dblclick: None,
            loading_press_track: None,
            last_pointer_move_time: std::time::Instant::now(),
            cursor_hidden_by_app: false,
            update: kakaview_core::updater::UpdateUi::new(),
            update_notified: false,
            qa: None,
        };
        let screen = Rect::from_min_size(pos2(0.0, 0.0), vec2(1280.0, 800.0));
        let mut time = 0.0f64;
        let mut rng: u64 = 99;
        let mut run_frame = |app: &mut super::super::KakaViewApp, events: Vec<egui::Event>| {
            time += 0.016;
            app.st.tick_hi_res_rerender(&ctx);
            app.st.drain_results(&ctx);
            let raw = egui::RawInput {
                screen_rect: Some(screen),
                time: Some(time),
                events,
                max_texture_side: Some(16384),
                ..Default::default()
            };
            let _ = ctx.run_ui(raw, |root| {
                egui::CentralPanel::default().show(root, |ui| {
                    app.draw_overlay_thumb_drawer(ui, screen, 54.0, 84.0);
                    if let Some(view) = &app.st.view {
                        let tex = view.texture.clone();
                        let key = view.key.clone();
                        app.st.draw_canvas_image(ui, screen, &tex, 0.016);
                        let _ = key;
                    } else if app.st.engine.is_key_active_for_current() {
                        let tex = ctx.load_texture("fallback", egui::ColorImage::new([1, 1], vec![Color32::WHITE]), egui::TextureOptions::LINEAR);
                        app.st.draw_canvas_image(ui, screen, &tex, 0.016);
                    }
                });
            });
        };
        for frame in 0..1200u32 {
            rng = rng.wrapping_mul(6364136223846793005).wrapping_add(1);
            let y = 160.0 + ((rng >> 8) % 8) as f32 * 66.0;
            let x = 60.0 + (rng % 220) as f32;
            let p = pos2(x, y);
            let mut evs = vec![egui::Event::PointerMoved(p)];
            match frame % 11 {
                0 | 2 | 4 => {
                    evs.push(egui::Event::PointerButton {
                        pos: p,
                        button: egui::PointerButton::Primary,
                        pressed: true,
                        modifiers: egui::Modifiers::NONE,
                    });
                    evs.push(egui::Event::PointerButton {
                        pos: p,
                        button: egui::PointerButton::Primary,
                        pressed: false,
                        modifiers: egui::Modifiers::NONE,
                    });
                }
                1 => {
                    evs.push(egui::Event::PointerButton {
                        pos: p,
                        button: egui::PointerButton::Primary,
                        pressed: true,
                        modifiers: egui::Modifiers::NONE,
                    });
                }
                3 => {
                    evs.push(egui::Event::PointerButton {
                        pos: p,
                        button: egui::PointerButton::Primary,
                        pressed: false,
                        modifiers: egui::Modifiers::NONE,
                    });
                }
                5 => {
                    if frame % 55 == 5 {
                        app.st.set_search_query("img_1".into());
                    } else {
                        app.st.clear_browse_filters();
                    }
                }
                _ => {}
            }
            if frame % 7 == 0 {
                app.st.target_angle_deg = ((frame % 4) as f32) * 90.0;
            }
            if frame % 5 == 0 {
                app.st.target_zoom = if frame % 10 == 0 { 0.35 } else { 1.0 };
                app.st.fit_mode = app.st.target_zoom < 0.5;
            }
            run_frame(&mut app, evs);
        }
        assert!(app.st.current_idx.is_none_or(|i| i < app.st.files.len()));
        app.st.clear_browse_filters();
        assert!(app.st.files.len() >= 30);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
