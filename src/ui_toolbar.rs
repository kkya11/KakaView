use std::path::{Path, PathBuf};

use eframe::egui::{self, Align2, Color32, Id, Rect, Sense, Stroke, Ui, pos2, vec2};
use kakaview_core::icons::{self, Icon};
use kakaview_core::{platform, theme, widgets};

use super::{KakaViewApp, lerp_color, menu_frame};

const BAR_H: f32 = 44.0;
const BTN_H: f32 = 34.0;
const PAD_X: f32 = 8.0;
const SEP_SLOT: f32 = 9.0;

#[allow(clippy::too_many_arguments)]
fn tb_btn(
    ui: &mut Ui,
    icon: Icon,
    enabled: bool,
    tip: &str,
    shortcut: &str,
    action: &'static str,
    x: &mut f32,
    cy: f32,
    item_w: f32,
    accent_tint: bool,
    icon_color: Option<Color32>,
    do_action: &mut Option<&'static str>,
) -> egui::Response {
    let pal = theme::active_palette();
    let r = Rect::from_center_size(pos2(*x + item_w * 0.5, cy), vec2(item_w, BTN_H));
    let radius = theme::RADIUS_CONTROL;
    let id = Id::new(("ftb", action));
    if enabled && accent_tint {
        let on_t = theme::anim_bool(ui.ctx(), id.with("on"), accent_tint, theme::Motion::Fast);
        if on_t > 0.01 {
            ui.painter()
                .rect_filled(r, radius, pal.surface_active.gamma_multiply(on_t));
        }
    }

    let (resp, hover_t, press_t) = if enabled {
        let press = widgets::pressable(ui, id, r, radius);
        (press.response, press.hover_t, press.press_t)
    } else {
        (ui.interact(r, id, Sense::hover()), 0.0, 0.0)
    };

    let col = if !enabled {
        pal.faint
    } else if let Some(custom) = icon_color {
        custom
    } else if accent_tint {
        pal.ink
    } else {
        lerp_color(pal.ink_soft, pal.ink, hover_t)
    };
    let scale = 1.0 - 0.08 * press_t;
    icons::draw(ui.painter(), icon, r.center(), 17.0 * scale, col);
    let _ = widgets::tooltip(resp.clone(), tip, shortcut);
    if enabled && resp.clicked() {
        *do_action = Some(action);
    }
    *x += item_w;
    resp
}

fn draw_sep(ui: &mut Ui, x: &mut f32, cy: f32) {
    let pal = theme::active_palette();
    let sx = *x + SEP_SLOT * 0.5;
    ui.painter().line_segment(
        [pos2(sx, cy - 9.0), pos2(sx, cy + 9.0)],
        Stroke::new(1.0, pal.border),
    );
    *x += SEP_SLOT;
}

#[derive(Clone, Copy)]
struct BarFlags {
    show_flip_h: bool,
    show_rot_ccw: bool,
    show_fav: bool,
    show_panels: bool,
    show_pin: bool,
}

fn measure_width(item_w: f32, pager_w: f32, pct_w: f32, flags: BarFlags) -> f32 {
    let n_items = 6.0
        + if flags.show_flip_h { 1.0 } else { 0.0 }
        + if flags.show_rot_ccw { 1.0 } else { 0.0 }
        + if flags.show_fav { 1.0 } else { 0.0 }
        + if flags.show_panels { 2.0 } else { 0.0 }
        + if flags.show_pin { 1.0 } else { 0.0 };
    PAD_X * 2.0 + pager_w + SEP_SLOT * 3.0 + item_w * n_items + pct_w
}

pub fn draw_toolbar(app: &mut KakaViewApp, ui: &mut Ui, _canvas_rect: Rect) {
    app.st.toolbar_reserve = 0.0;
    if app.clean_mode || app.fullscreen || !app.st.has_files() {
        app.toolbar_hovered_last = false;
        ui.ctx().data_mut(|d| {
            d.remove::<Rect>(Id::new("kv-toolbar-rect"));
            if app.fullscreen {
                d.remove::<Rect>(Id::new("kv-topbar-controls-rect"));
                d.remove::<Rect>(Id::new("kv-file-pill-rect"));
            }
        });
        return;
    }

    let now = ui.ctx().input(|i| i.time as f64);
    app.last_time_s = now;

    let selected_path = app.st.current_path().map(|p| p.to_path_buf());
    if selected_path != app.toolbar_last_path {
        app.toolbar_last_path = selected_path;
        app.toolbar_active_until = now + 1.6;
        app.toolbar_hovered_last = false;
        app.toolbar_wait_for_pointer_move = false;
        app.toolbar_wait_pointer_pos = None;
    }

    let pal = theme::active_palette();
    let win_rect = ui.max_rect();
    let pointer_pos = ui.input(|i| i.pointer.hover_pos());

    let avail_w = (win_rect.width() - 24.0).max(1.0);
    let full_flags = BarFlags {
        show_flip_h: true,
        show_rot_ccw: true,
        show_fav: true,
        show_panels: true,
        show_pin: true,
    };
    let candidates = [
        (32.0, 108.0, 50.0, full_flags),
        (28.0, 96.0, 44.0, full_flags),
        (
            28.0,
            96.0,
            44.0,
            BarFlags {
                show_flip_h: false,
                ..full_flags
            },
        ),
        (
            28.0,
            96.0,
            44.0,
            BarFlags {
                show_flip_h: false,
                show_rot_ccw: false,
                ..full_flags
            },
        ),
        (
            28.0,
            96.0,
            44.0,
            BarFlags {
                show_flip_h: false,
                show_rot_ccw: false,
                show_fav: true,
                show_panels: false,
                show_pin: true,
            },
        ),
        (
            28.0,
            96.0,
            44.0,
            BarFlags {
                show_flip_h: false,
                show_rot_ccw: false,
                show_fav: false,
                show_panels: false,
                show_pin: true,
            },
        ),
        (
            28.0,
            96.0,
            44.0,
            BarFlags {
                show_flip_h: false,
                show_rot_ccw: false,
                show_fav: false,
                show_panels: false,
                show_pin: false,
            },
        ),
        (
            26.0,
            88.0,
            40.0,
            BarFlags {
                show_flip_h: false,
                show_rot_ccw: false,
                show_fav: false,
                show_panels: false,
                show_pin: false,
            },
        ),
    ];
    let &(mut item_w, mut pager_w, pct_w, flags) = candidates
        .iter()
        .find(|(iw, pw, cw, fl)| measure_width(*iw, *pw, *cw, *fl) <= avail_w)
        .unwrap_or(&candidates[candidates.len() - 1]);
    let show_flip_h = flags.show_flip_h;
    let show_rot_ccw = flags.show_rot_ccw;
    let show_fav = flags.show_fav;
    let show_panels = flags.show_panels;
    let show_pin = flags.show_pin;
    let mut content_w = measure_width(item_w, pager_w, pct_w, flags);
    if content_w > avail_w {
        pager_w = (pager_w - (content_w - avail_w)).max(72.0);
        content_w = measure_width(item_w, pager_w, pct_w, flags);
    }
    if content_w > avail_w {
        item_w = (item_w - (content_w - avail_w) / 8.0).max(20.0);
        content_w = measure_width(item_w, pager_w, pct_w, flags);
    }
    if content_w > avail_w {
        let rest_w = content_w - pager_w;
        pager_w = (avail_w - rest_w).max(0.0);
        content_w = measure_width(item_w, pager_w, pct_w, flags);
    }
    let multi_page = app.st.page_count > 1;
    let files_len = app.st.files.len();
    let count_text = if files_len == 0 {
        "0 / 0".to_string()
    } else if multi_page && files_len > 1 {
        format!(
            "{}/{} · 页{}/{}",
            app.st.current_idx.unwrap_or(0) + 1,
            files_len,
            app.st.page + 1,
            app.st.page_count
        )
    } else if multi_page {
        format!("{} / {}", app.st.page + 1, app.st.page_count)
    } else {
        format!("{} / {}", app.st.current_idx.unwrap_or(0) + 1, files_len)
    };
    let count_font = theme::font_number(theme::TYPE_BODY);
    let count_text_w = ui
        .painter()
        .layout_no_wrap(count_text.clone(), count_font.clone(), pal.muted)
        .size()
        .x;
    let needed_pager_w = (count_text_w + 58.0).min(avail_w * 0.42);
    if needed_pager_w > pager_w {
        let grow = (needed_pager_w - pager_w).min((avail_w - content_w).max(0.0));
        pager_w += grow;
        content_w = measure_width(item_w, pager_w, pct_w, flags);
    }
    let w = content_w.min(avail_w);

    let y_center_target = win_rect.max.y - 22.0 - BAR_H * 0.5;
    let target_bar_rect =
        Rect::from_center_size(pos2(win_rect.center().x, y_center_target), vec2(w, BAR_H));

    let in_bottom_zone = pointer_pos
        .map(|p| p.y >= target_bar_rect.min.y - 26.0)
        .unwrap_or(false);
    let hover_on_bar = pointer_pos
        .map(|p| target_bar_rect.expand(6.0).contains(p))
        .unwrap_or(false);

    if !app.st.toolbar_pinned && (in_bottom_zone || hover_on_bar || app.toolbar_hovered_last) {
        app.toolbar_active_until = now + 2.5;
    }
    app.toolbar_hovered_last = hover_on_bar;

    let more_open = egui::Popup::is_id_open(ui.ctx(), Id::new("ftb-more").with("popup"));
    if more_open {
        app.toolbar_active_until = now + 2.5;
    }
    let want_visible = app.st.toolbar_pinned || now < app.toolbar_active_until || more_open;
    if want_visible && !app.st.toolbar_pinned && !more_open {
        let rem = (app.toolbar_active_until - now).max(0.05);
        ui.ctx()
            .request_repaint_after(std::time::Duration::from_secs_f64(rem));
    }
    let anim = theme::anim_bool(
        ui.ctx(),
        Id::new("floating-toolbar-auto"),
        want_visible,
        theme::Motion::Base,
    );
    if anim <= 0.004 {
        app.toolbar_hovered_last = false;
        ui.ctx()
            .data_mut(|d| d.remove::<Rect>(Id::new("kv-toolbar-rect")));
        return;
    }

    let ease = theme::ease_out_cubic(anim);
    let slide = if !app.st.toolbar_pinned {
        (1.0 - ease) * 16.0
    } else {
        0.0
    };
    let bar_rect = Rect::from_center_size(
        pos2(win_rect.center().x, y_center_target + slide),
        vec2(w, BAR_H),
    );
    ui.ctx()
        .data_mut(|d| d.insert_temp(Id::new("kv-toolbar-rect"), bar_rect));
    let cy = bar_rect.center().y;

    theme::paint_glass(ui.painter(), bar_rect, theme::RADIUS_PANEL, ease);

    let mut fui = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(bar_rect)
            .layer_id(ui.layer_id()),
    );
    fui.set_opacity(ease);
    fui.set_clip_rect(bar_rect);

    let mut x = bar_rect.min.x + PAD_X;
    let mut do_action: Option<&'static str> = None;

    let files_empty = files_len == 0;
    let has_prev = !files_empty && (files_len > 1 || app.st.page > 0);
    let has_next = !files_empty && (files_len > 1 || app.st.page + 1 < app.st.page_count);
    let prev_tip = if multi_page {
        if app.st.page > 0 {
            "上一页"
        } else {
            "上一个文件"
        }
    } else {
        "上一张"
    };
    let next_tip = if multi_page {
        if app.st.page + 1 < app.st.page_count {
            "下一页"
        } else {
            "下一个文件"
        }
    } else {
        "下一张"
    };

    let prev_cx = x + 15.0;
    let next_cx = x + pager_w - 15.0;
    let prev_r = Rect::from_center_size(pos2(prev_cx, cy), vec2(26.0, BTN_H));
    if has_prev {
        let press = widgets::pressable(
            &mut fui,
            Id::new(("ftb", "prev")),
            prev_r,
            theme::RADIUS_CONTROL,
        );
        icons::draw(
            fui.painter(),
            Icon::ChevronLeft,
            prev_r.center(),
            16.0,
            lerp_color(pal.ink_soft, pal.ink, press.hover_t),
        );
        let _ = widgets::tooltip(press.response.clone(), prev_tip, "");
        if press.response.clicked() {
            do_action = Some("prev");
        }
    } else {
        fui.interact(prev_r, Id::new(("ftb", "prev")), Sense::hover());
        icons::draw(
            fui.painter(),
            Icon::ChevronLeft,
            prev_r.center(),
            16.0,
            pal.faint,
        );
    }

    let count_rect = Rect::from_min_max(
        pos2(prev_r.max.x + 2.0, bar_rect.min.y),
        pos2(next_cx - 13.0, bar_rect.max.y),
    );
    let shown_count = if count_text_w > count_rect.width() - 4.0 {
        super::ellipsize_text(fui.painter(), &count_text, count_font.clone(), (count_rect.width() - 4.0).max(12.0))
    } else {
        count_text.clone()
    };
    fui.painter().text(
        pos2(count_rect.center().x, cy),
        Align2::CENTER_CENTER,
        &shown_count,
        count_font,
        if multi_page { pal.ink_soft } else { pal.muted },
    );
    let count_sense = if multi_page { Sense::click() } else { Sense::hover() };
    let count_resp = fui.interact(count_rect, Id::new("page-count-jump-btn"), count_sense);
    let (tip_txt, tip_shortcut) = if files_empty {
        ("筛选结果为空".to_string(), "")
    } else if multi_page {
        (
            format!(
                "第 {} 页 / 共 {} 页（文件第 {}/{} 个）· 点击输入页码跳转（G）\nCtrl+← / Ctrl+→ 切换文件 · PgUp / PgDn 翻页",
                app.st.page + 1,
                app.st.page_count,
                app.st.current_idx.unwrap_or(0) + 1,
                files_len
            ),
            "",
        )
    } else {
        (
            format!("当前第 {} 项 / 共 {} 项", app.st.current_idx.unwrap_or(0) + 1, files_len),
            "← →",
        )
    };
    if multi_page && count_resp.hovered() {
        fui.painter().rect_filled(
            count_rect.shrink2(vec2(1.0, 7.0)),
            theme::RADIUS_CONTROL,
            pal.surface_hover,
        );
        fui.painter().text(
            pos2(count_rect.center().x, cy),
            Align2::CENTER_CENTER,
            &shown_count,
            theme::font_number(theme::TYPE_BODY),
            pal.ink,
        );
    }
    let _ = widgets::tooltip(count_resp.clone(), &tip_txt, tip_shortcut);
    if multi_page && count_resp.clicked() {
        app.st.open_goto_page();
    }

    let next_r = Rect::from_center_size(pos2(next_cx, cy), vec2(26.0, BTN_H));
    if has_next {
        let press = widgets::pressable(
            &mut fui,
            Id::new(("ftb", "next")),
            next_r,
            theme::RADIUS_CONTROL,
        );
        icons::draw(
            fui.painter(),
            Icon::ChevronRight,
            next_r.center(),
            16.0,
            lerp_color(pal.ink_soft, pal.ink, press.hover_t),
        );
        let _ = widgets::tooltip(press.response.clone(), next_tip, "");
        if press.response.clicked() {
            do_action = Some("next");
        }
    } else {
        fui.interact(next_r, Id::new(("ftb", "next")), Sense::hover());
        icons::draw(
            fui.painter(),
            Icon::ChevronRight,
            next_r.center(),
            16.0,
            pal.faint,
        );
    }
    x += pager_w;

    draw_sep(&mut fui, &mut x, cy);

    tb_btn(
        &mut fui,
        Icon::ZoomOut,
        true,
        "缩小",
        "-",
        "zoom_out",
        &mut x,
        cy,
        item_w,
        false,
        None,
        &mut do_action,
    );

    let pr = Rect::from_center_size(pos2(x + pct_w * 0.5, cy), vec2(pct_w, 32.0));
    let pct = widgets::pressable(&mut fui, Id::new("ftb-pct"), pr, theme::RADIUS_CONTROL);
    let zoom_pct = app.st.zoom_percent(app.fit_factor);
    fui.painter().text(
        pr.center(),
        Align2::CENTER_CENTER,
        format!("{zoom_pct}%"),
        theme::font_medium(theme::TYPE_BODY),
        pal.ink,
    );
    if !egui::Popup::is_id_open(ui.ctx(), egui::Popup::menu(&pct.response).get_id()) {
        let _ = widgets::tooltip(pct.response.clone(), "点击选择缩放档位", "");
    }
    egui::Popup::menu(&pct.response)
        .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
        .frame(menu_frame())
        .show(|ui| {
            ui.set_min_width(188.0);
            ui.set_max_width(188.0);
            ui.spacing_mut().item_spacing = vec2(0.0, 1.0);
            if widgets::menu_item(ui, None, "50%", "", false).clicked() {
                do_action = Some("zoom_50");
                ui.close();
            }
            if widgets::menu_item(ui, None, "100% 实际大小", "1", false).clicked() {
                do_action = Some("actual");
                ui.close();
            }
            if widgets::menu_item(ui, None, "200%", "", false).clicked() {
                do_action = Some("zoom_200");
                ui.close();
            }
            if widgets::menu_item(ui, None, "适应窗口", "F", false).clicked() {
                do_action = Some("fit");
                ui.close();
            }
            ui.separator();
            if widgets::menu_item(
                ui,
                if app.st.lock_zoom { Some(Icon::Check) } else { None },
                "锁定缩放",
                if app.st.lock_zoom { "已开启" } else { "Ctrl+K" },
                false,
            )
            .clicked()
            {
                app.st.lock_zoom = !app.st.lock_zoom;
                app.st.toast(if app.st.lock_zoom {
                    "已锁定缩放：切换图片保持当前缩放倍率"
                } else {
                    "已取消缩放锁定：切换图片恢复适应窗口"
                });
                ui.close();
            }
        });
    x += pct_w;

    tb_btn(
        &mut fui,
        Icon::ZoomIn,
        true,
        "放大",
        "+",
        "zoom_in",
        &mut x,
        cy,
        item_w,
        false,
        None,
        &mut do_action,
    );
    tb_btn(
        &mut fui,
        Icon::Fit,
        true,
        "适应窗口",
        "0",
        "fit",
        &mut x,
        cy,
        item_w,
        app.st.fit_mode,
        None,
        &mut do_action,
    );

    draw_sep(&mut fui, &mut x, cy);

    if show_rot_ccw {
        tb_btn(
            &mut fui,
            Icon::RotateLeft,
            true,
            "向左旋转",
            "L",
            "rot_ccw",
            &mut x,
            cy,
            item_w,
            false,
            None,
            &mut do_action,
        );
    }
    tb_btn(
        &mut fui,
        Icon::RotateRight,
        true,
        "向右旋转",
        "R",
        "rot_cw",
        &mut x,
        cy,
        item_w,
        false,
        None,
        &mut do_action,
    );
    if show_flip_h {
        tb_btn(
            &mut fui,
            Icon::FlipH,
            true,
            "水平翻转（更多翻转在菜单）",
            "H",
            "flip_h",
            &mut x,
            cy,
            item_w,
            app.st.flip_h,
            None,
            &mut do_action,
        );
    }

    let more_r = Rect::from_center_size(pos2(x + item_w * 0.5, cy), vec2(item_w, BTN_H));
    let more = widgets::pressable(&mut fui, Id::new("ftb-more"), more_r, theme::RADIUS_CONTROL);
    icons::draw(
        fui.painter(),
        Icon::More,
        more_r.center(),
        17.0,
        lerp_color(pal.ink_soft, pal.ink, more.hover_t),
    );
    if !more_open {
        let _ = widgets::tooltip(more.response.clone(), "更多操作", "");
    }
    x += item_w;

    let cur_path_buf: Option<PathBuf> = app.st.current_path().map(|p| p.to_path_buf());
    let is_fav = cur_path_buf
        .as_ref()
        .map(|p| app.st.config.is_favorite(p))
        .unwrap_or(false);
    let multi_sel_count = app.st.multi_selected.len();
    let can_save_rot = app.st.can_save_rotation_in_place();
    let slideshow_label = if app.st.slideshow_active {
        "停止幻灯片放映"
    } else {
        "幻灯片放映"
    };

    let _ = egui::Popup::menu(&more.response)
        .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
        .frame(menu_frame())
        .show(|ui| {
            let screen = ui.ctx().content_rect();
            let max_menu_h = (more_r.min.y - screen.min.y - 12.0).max(80.0);

            ui.spacing_mut().scroll.floating = false;
            ui.spacing_mut().scroll.bar_width = 5.0;
            ui.spacing_mut().scroll.bar_inner_margin = 3.0;
            ui.spacing_mut().scroll.bar_outer_margin = 2.0;
            egui::ScrollArea::vertical()
                .max_height(max_menu_h)
                .auto_shrink([true, true])
                .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::VisibleWhenNeeded)
                .show(ui, |ui| {
                    ui.set_width(214.0);
                    ui.spacing_mut().item_spacing = vec2(0.0, 1.0);
                    ui.add_space(4.0);
                    ui.label(
                        egui::RichText::new("更多操作")
                            .font(theme::font_medium(theme::TYPE_CAPTION))
                            .color(pal.muted),
                    );
                    ui.add_space(4.0);
                    let mut added_overflow = false;
                    if !show_fav {
                        let label = if is_fav { "取消收藏" } else { "收藏此图" };
                        if widgets::menu_item(
                            ui,
                            Some(if is_fav { Icon::StarFilled } else { Icon::Star }),
                            label,
                            "",
                            false,
                        )
                        .clicked()
                        {
                            do_action = Some("fav");
                            ui.close();
                        }
                        added_overflow = true;
                    }
                    if !show_panels {
                        if widgets::menu_item(
                            ui,
                            Some(Icon::InfoPanel),
                            "信息面板",
                            "I",
                            false,
                        )
                        .clicked()
                        {
                            do_action = Some("info");
                            ui.close();
                        }
                        if widgets::menu_item(
                            ui,
                            Some(Icon::ThumbPanel),
                            "缩略图面板",
                            "B",
                            false,
                        )
                        .clicked()
                        {
                            do_action = Some("thumbs");
                            ui.close();
                        }
                        added_overflow = true;
                    }
                    if !show_pin {
                        let label = if app.st.toolbar_pinned {
                            "取消固定工具栏"
                        } else {
                            "固定工具栏"
                        };
                        if widgets::menu_item(ui, Some(Icon::Pin), label, "", false).clicked() {
                            do_action = Some("pin_tb");
                            ui.close();
                        }
                        added_overflow = true;
                    }
                    if added_overflow {
                        ui.separator();
                    }
                    if !show_flip_h
                        && widgets::menu_item(ui, Some(Icon::FlipH), "水平翻转", "H", false).clicked()
                    {
                        do_action = Some("flip_h");
                        ui.close();
                    }
                    if !show_rot_ccw
                        && widgets::menu_item(ui, Some(Icon::RotateLeft), "向左旋转", "L", false)
                            .clicked()
                    {
                        do_action = Some("rot_ccw");
                        ui.close();
                    }
                    if widgets::menu_item(ui, Some(Icon::FlipV), "垂直翻转", "V", false).clicked() {
                        do_action = Some("flip_v");
                        ui.close();
                    }
                    if widgets::menu_item(ui, Some(Icon::ActualSize), "实际大小 100%", "1", false)
                        .clicked()
                    {
                        do_action = Some("actual");
                        ui.close();
                    }
                    ui.separator();
                    if widgets::menu_item(ui, Some(Icon::Edit), "重命名当前文件…", "F2", false)
                        .clicked()
                    {
                        do_action = Some("rename");
                        ui.close();
                    }
                    if widgets::menu_item(ui, Some(Icon::Page), slideshow_label, "F5", false).clicked()
                    {
                        do_action = Some("slideshow");
                        ui.close();
                    }
                    if widgets::menu_item(ui, Some(Icon::External), "在新窗口中打开", "", false)
                        .clicked()
                    {
                        widgets::close_all_menus(ui.ctx());
                        app.st.open_in_new_window();
                    }
                    if widgets::menu_item(ui, Some(Icon::Ps), "在 Photoshop 中打开", "P", false)
                        .clicked()
                    {
                        do_action = Some("ps");
                        ui.close();
                    }
                    if widgets::menu_item(ui, Some(Icon::Copy), "复制图片", "Ctrl+C", false).clicked()
                    {
                        do_action = Some("copy");
                        ui.close();
                    }
                    if widgets::menu_item(ui, Some(Icon::Download), "导出为 PNG…", "Ctrl+S", false)
                        .clicked()
                    {
                        do_action = Some("export");
                        ui.close();
                    }
                    if widgets::menu_item(
                        ui,
                        Some(Icon::Download),
                        "导出为 JPG…",
                        "Ctrl+Shift+S",
                        false,
                    )
                    .clicked()
                    {
                        do_action = Some("export_jpg");
                        ui.close();
                    }
                    if widgets::menu_item(ui, Some(Icon::Download), "导出为 WebP…", "", false)
                        .clicked()
                    {
                        do_action = Some("export_webp");
                        ui.close();
                    }
                    ui.add_enabled_ui(can_save_rot, |ui| {
                        if widgets::menu_item(ui, Some(Icon::RotateRight), "保存旋转到原文件", "S", false)
                            .clicked()
                        {
                            do_action = Some("rotate_save");
                            ui.close();
                        }
                    });
                    if widgets::menu_item(ui, Some(Icon::Wallpaper), "设为桌面壁纸", "", false)
                        .clicked()
                    {
                        do_action = Some("wallpaper");
                        ui.close();
                    }
                    if multi_sel_count > 1 {
                        ui.separator();
                        if widgets::menu_item(
                            ui,
                            Some(Icon::Star),
                            &format!("批量收藏/取消收藏所选 ({multi_sel_count})"),
                            "",
                            false,
                        )
                        .clicked()
                        {
                            widgets::close_all_menus(ui.ctx());
                            app.st.toggle_favorite_batch();
                        }
                        if widgets::menu_item(
                            ui,
                            Some(Icon::Download),
                            &format!("批量导出所选为 PNG ({multi_sel_count})…"),
                            "",
                            false,
                        )
                        .clicked()
                        {
                            widgets::close_all_menus(ui.ctx());
                            app.st.export_selected_batch();
                        }
                        if widgets::menu_item(
                            ui,
                            Some(Icon::CopyFiles),
                            &format!("复制所选文件 ({multi_sel_count})"),
                            "",
                            false,
                        )
                        .clicked()
                        {
                            widgets::close_all_menus(ui.ctx());
                            app.st.copy_files_batch();
                        }
                        if widgets::menu_item(
                            ui,
                            Some(Icon::Trash),
                            &format!("移入回收站（所选 {multi_sel_count} 项）…"),
                            "",
                            true,
                        )
                        .clicked()
                        {
                            widgets::close_all_menus(ui.ctx());
                            app.st.delete_selected_files();
                        }
                    }
                    ui.separator();
                    if widgets::menu_item(ui, Some(Icon::Trash), "移入回收站…", "Del", true).clicked() {
                        do_action = Some("trash");
                        ui.close();
                    }
                    ui.add_space(4.0);
                });
        });

    draw_sep(&mut fui, &mut x, cy);

    if show_fav {
        let fav_bg = if is_fav {
            theme::star_amber().gamma_multiply(0.14)
        } else {
            pal.surface_active
        };
        let fav_rect = Rect::from_center_size(pos2(x + item_w * 0.5, cy), vec2(item_w, BTN_H));
        if is_fav {
            fui.painter()
                .rect_filled(fav_rect, theme::RADIUS_CONTROL, fav_bg);
        }
        tb_btn(
            &mut fui,
            if is_fav { Icon::StarFilled } else { Icon::Star },
            true,
            if is_fav {
                "取消收藏"
            } else {
                "收藏此图"
            },
            "",
            "fav",
            &mut x,
            cy,
            item_w,
            is_fav,
            if is_fav {
                Some(theme::star_amber())
            } else {
                None
            },
            &mut do_action,
        );
    }

    if show_panels {
        tb_btn(
            &mut fui,
            Icon::ThumbPanel,
            true,
            "缩略图面板",
            "B",
            "thumbs",
            &mut x,
            cy,
            item_w,
            app.st.thumb_open,
            None,
            &mut do_action,
        );
        tb_btn(
            &mut fui,
            Icon::InfoPanel,
            true,
            "信息面板",
            "I",
            "info",
            &mut x,
            cy,
            item_w,
            app.st.info_open,
            None,
            &mut do_action,
        );
    }
    tb_btn(
        &mut fui,
        Icon::Fullscreen,
        true,
        "全屏",
        "F11",
        "fullscreen",
        &mut x,
        cy,
        item_w,
        false,
        None,
        &mut do_action,
    );
    if show_pin {
        tb_btn(
            &mut fui,
            Icon::Pin,
            true,
            if app.st.toolbar_pinned {
                "取消固定（自动隐藏）"
            } else {
                "固定工具栏"
            },
            "",
            "pin_tb",
            &mut x,
            cy,
            item_w,
            app.st.toolbar_pinned,
            None,
            &mut do_action,
        );
    }

    if let Some(action) = do_action {
        app.dispatch_toolbar_action(
            action,
            cur_path_buf.as_deref(),
            win_rect.width(),
            ui.ctx(),
            now,
        );
    }

    if hover_on_bar {
        app.toolbar_active_until = now + 2.5;
    }

    if let Some((done, total, label)) = app.st.batch_progress.clone() {
        let text = if total > 0 {
            format!("{label} {done}/{total}")
        } else {
            label
        };
        let font = theme::font_medium(11.5);
        let tw = ui
            .painter()
            .layout_no_wrap(text.clone(), font.clone(), pal.ink)
            .size()
            .x;
        let pill_w = tw + 28.0;
        let y_bottom = if app.st.goto_page_open {
            bar_rect.min.y - 58.0
        } else {
            bar_rect.min.y - 8.0
        };
        let r = Rect::from_min_size(
            pos2(win_rect.center().x - pill_w * 0.5, y_bottom - 28.0),
            vec2(pill_w, 28.0),
        );
        theme::paint_glass_compact(ui.painter(), r, theme::radius_pill(28.0), 1.0);
        ui.painter()
            .text(r.center(), Align2::CENTER_CENTER, text, font, pal.ink);
    }
}

impl super::KakaViewApp {
    fn dispatch_toolbar_action(
        &mut self,
        action: &'static str,
        cur_path: Option<&Path>,
        win_width: f32,
        ctx: &egui::Context,
        now: f64,
    ) {
        match action {
            "prev" => self.st.prev(),
            "next" => self.st.next(),
            "zoom_out" => self.st.zoom_by(1.0 / 1.2, None),
            "zoom_in" => self.st.zoom_by(1.2, None),
            "fit" => self.st.fit_to_window(),
            "actual" => self.st.actual_size(),
            "zoom_50" => {
                self.st.actual_size();
                self.st.zoom_by(0.5, None);
            }
            "zoom_200" => {
                self.st.actual_size();
                self.st.zoom_by(2.0, None);
            }
            "rot_cw" => self.st.rotate_cw(),
            "rot_ccw" => self.st.rotate_ccw(),
            "flip_h" => self.st.toggle_flip_h(),
            "flip_v" => self.st.toggle_flip_v(),
            "fav" => {
                if let Some(p) = cur_path {
                    self.st.config.toggle_favorite(p);
                    self.st.save_config_async();
                    let now_fav = self.st.config.is_favorite(p);
                    self.st.toast_accent(if now_fav {
                        "已加入收藏"
                    } else {
                        "已取消收藏"
                    });
                }
            }
            "info" => self.st.toggle_info_panel(win_width),
            "thumbs" => {
                self.st.toggle_thumb_panel(win_width);
                self.thumb_scroll_x = 0.0;
            }
            "ps" => {
                if let Some(p) = cur_path {
                    self.st.open_in_ps(p);
                }
            }
            "fullscreen" => {
                self.fullscreen = !self.fullscreen;
                ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(self.fullscreen));
            }
            "pin_tb" => {
                self.st.toolbar_pinned = !self.st.toolbar_pinned;
                self.toolbar_active_until = now + 2.5;
                self.st.sync_ui_state_to_config();
            }
            "copy" => self.st.copy_image_async(),
            "trash" => self.st.request_delete_current(),
            "export" => self.st.export_png(),
            "export_jpg" => self
                .st
                .export_image(kakaview_core::file_ops::ExportFormat::Jpeg { quality: 92 }),
            "export_webp" => self
                .st
                .export_image(kakaview_core::file_ops::ExportFormat::WebP),
            "rotate_save" => self.st.request_rotate_save(),
            "rename" => self.st.start_rename_current(),
            "slideshow" => self.st.toggle_slideshow(ctx),
            "wallpaper" => {
                if let Some(p) = cur_path {
                    match platform::set_as_wallpaper(p) {
                        Ok(()) => self.st.toast_accent("已设为桌面壁纸"),
                        Err(e) => self.st.toast_error(e),
                    }
                }
            }
            _ => {}
        }
    }
}

pub fn draw_goto_page_card(app: &mut KakaViewApp, ctx: &egui::Context) {
    let goto_open = app.st.goto_page_open;
    let multi_page = app.st.page_count > 1;
    if goto_open && multi_page {
        ctx.send_viewport_cmd(egui::ViewportCommand::IMEAllowed(false));
        let pal = theme::active_palette();
        let screen = ctx.content_rect();
        let page_total = app.st.page_count;
        let card_rect = Rect::from_min_size(
            pos2(screen.center().x - 140.0, screen.max.y - 118.0),
            vec2(280.0, 42.0),
        );
        egui::Area::new(Id::new("goto-page-inline-card"))
            .order(egui::Order::Foreground)
            .fixed_pos(card_rect.min)
            .show(ctx, |ui| {
                theme::paint_glass_compact(ui.painter(), card_rect, theme::RADIUS_CARD, 1.0);
                let mut cui = ui.new_child(egui::UiBuilder::new().max_rect(card_rect));
                let mut row_ui = cui.new_child(
                    egui::UiBuilder::new()
                        .max_rect(card_rect.shrink2(vec2(10.0, 5.0)))
                        .layout(egui::Layout::left_to_right(egui::Align::Center)),
                );
                row_ui.spacing_mut().item_spacing.x = 8.0;
                row_ui.label(
                    egui::RichText::new("跳转到第")
                        .font(theme::font_regular(12.0))
                        .color(pal.ink),
                );
                let mut goto_text = app.st.goto_page_text.clone();
                let input_id = Id::new("goto-page-inline-input");
                let was_open: bool = ui
                    .ctx()
                    .data(|d| d.get_temp(Id::new("goto-page-was-open")))
                    .unwrap_or(false);
                let reselect = ui
                    .ctx()
                    .data_mut(|d| d.remove_temp::<bool>(Id::new("goto-page-reselect")))
                    .unwrap_or(false);
                let need_focus = !was_open || reselect;
                if need_focus {
                    let len = goto_text.chars().count();
                    let mut st = egui::TextEdit::load_state(ui.ctx(), input_id).unwrap_or_default();
                    st.cursor.set_char_range(Some(egui::text::CCursorRange::two(
                        egui::text::CCursor::new(0),
                        egui::text::CCursor::new(len),
                    )));
                    egui::TextEdit::store_state(ui.ctx(), input_id, st);
                }
                let edit = row_ui.add(
                    egui::TextEdit::singleline(&mut goto_text)
                        .id(input_id)
                        .font(theme::font_regular(12.0))
                        .desired_width(44.0),
                );
                ui.ctx().data_mut(|d| {
                    d.insert_temp(Id::new("goto-page-was-open"), true);
                });
                if need_focus {
                    edit.request_focus();
                }
                goto_text.retain(|c| c.is_ascii_digit());
                if goto_text.len() > 5 {
                    goto_text.truncate(5);
                }
                app.st.goto_page_text = goto_text;

                row_ui.label(
                    egui::RichText::new(format!("/ {page_total} 页"))
                        .font(theme::font_regular(11.0))
                        .color(pal.muted),
                );
                let jump_clicked = widgets::Button::new("跳转")
                    .size(widgets::ButtonSize::Sm)
                    .variant(widgets::ButtonVariant::Secondary)
                    .show(&mut row_ui, Id::new("goto-page-inline-submit"))
                    .clicked();
                let enter_pressed = (edit.has_focus() || edit.lost_focus())
                    && ui.input(|i| i.key_pressed(egui::Key::Enter));
                let mut close_card = false;
                if jump_clicked || enter_pressed {
                    let parsed = app.st.goto_page_text.trim().parse::<usize>();
                    match parsed {
                        Ok(n) if (1..=page_total).contains(&n) => {
                            app.st.goto_page(n);
                            app.st.goto_page_open = false;
                            ui.ctx().memory_mut(|m| m.stop_text_input());
                        }
                        _ => {
                            app.st.toast_error(format!("请输入 1 到 {page_total} 之间的页码"));
                            edit.request_focus();
                        }
                    }
                    close_card = !app.st.goto_page_open;
                } else if edit.lost_focus() {
                    close_card = true;
                }
                if close_card && app.st.goto_page_open {
                    app.st.goto_page_open = false;
                    ui.ctx().memory_mut(|m| m.stop_text_input());
                    ui.ctx().data_mut(|d| {
                        d.insert_temp(Id::new("goto-page-was-open"), false);
                    });
                }
            });
    } else {
        app.st.goto_page_open = false;
        ctx.data_mut(|d| {
            d.insert_temp(Id::new("goto-page-was-open"), false);
        });
    }
}
