use std::path::Path;

use eframe::egui::{self, Align2, Color32, CornerRadius, Id, Rect, Ui, pos2, vec2};
use kakaview_core::icons::Icon;
use kakaview_core::{config, icons, theme, widgets, window_shell};

const PILL_H: f32 = 30.0;
const PILL_TOP: f32 = 7.0;
const PILL_RADIUS: u8 = 9;

pub fn draw_top_overlay(app: &mut super::KakaViewApp, ui: &mut Ui, win_rect: Rect) {
    if app.clean_mode || app.fullscreen {
        clear_top_overlay_chrome(ui.ctx());
        return;
    }

    let pal = theme::active_palette();
    let cy = win_rect.min.y + PILL_TOP + PILL_H * 0.5;

    let right_rect = draw_right_controls(app, ui, win_rect, cy, pal);
    ui.ctx().data_mut(|d| {
        d.insert_temp(Id::new("kv-topbar-controls-rect"), right_rect);
    });
    window_shell::set_caption_exclusions(&[]);
    let mut pill_hole: Option<(f32, f32)> = None;
    let left_right = if app.st.has_files() {
        let (pill_end, pill_rect) = draw_file_pill(
            app,
            ui,
            win_rect.min.x + 14.0,
            win_rect,
            right_rect.min.x - 12.0,
            pal,
        );
        pill_hole = pill_rect.map(|r| pill_hole_x_range(r, win_rect.min.x));
        pill_end
    } else {
        ui.ctx().data_mut(|d| {
            d.remove::<Rect>(Id::new("kv-file-pill-rect"));
        });
        draw_home_brand(app, ui, win_rect, pal)
    };

    if let Some(hole) = pill_hole {
        window_shell::set_caption_exclusions(&[hole]);
    } else {
        window_shell::set_caption_exclusions(&[]);
    }

    let capsule_right = (left_right - win_rect.min.x).max(1.0);
    window_shell::set_caption_width(capsule_right);
    let band_start = capsule_right + 8.0;
    let band_end = (right_rect.min.x - win_rect.min.x - 8.0).max(0.0);
    if band_end > band_start {
        window_shell::set_caption_extra_bands(&[(band_start, band_end)]);
    } else {
        window_shell::set_caption_extra_bands(&[]);
    }
}

fn pill_hole_x_range(rect: Rect, win_left: f32) -> (f32, f32) {
    let pill_left_offset = rect.min.x - win_left;
    let x0 = (pill_left_offset + 24.0).min(rect.max.x - win_left - 1.0);
    let x1 = (rect.max.x - win_left - 1.0).max(x0);
    (x0.max(0.0), x1)
}

pub fn clear_top_overlay_chrome(ctx: &egui::Context) {
    window_shell::set_caption_width(0.0);
    window_shell::set_caption_extra_bands(&[]);
    window_shell::set_caption_exclusions(&[]);
    ctx.data_mut(|d| {
        d.remove::<Rect>(Id::new("kv-topbar-controls-rect"));
        d.remove::<Rect>(Id::new("kv-file-pill-rect"));
    });
}

fn draw_file_pill(
    app: &mut super::KakaViewApp,
    ui: &mut Ui,
    pill_x: f32,
    win_rect: Rect,
    max_right: f32,
    pal: theme::Palette,
) -> (f32, Option<Rect>) {
    let Some(path) = app.st.current_path().map(Path::to_path_buf) else {
        ui.ctx().data_mut(|d| {
            d.remove::<Rect>(Id::new("kv-file-pill-rect"));
        });
        return (pill_x, None);
    };
    let limit_right = (max_right + 4.0).min(win_rect.max.x - 4.0);
    let max_pill_outer_w = limit_right - pill_x;
    if max_pill_outer_w < 40.0 {
        ui.ctx().data_mut(|d| {
            d.remove::<Rect>(Id::new("kv-file-pill-rect"));
        });
        return (pill_x, None);
    }
    let pill_w_cap = max_pill_outer_w.min(348.0);
    let avail_w = (pill_w_cap - 24.0).max(16.0);

    let name = path
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let prov = app.st.view.as_ref().map(|v| v.provisional).unwrap_or(false);
    let dims = if app.st.meta.width > 0 && app.st.meta.height > 0 && !prov {
        Some(format!("{} × {}", app.st.meta.width, app.st.meta.height))
    } else {
        None
    };
    let (file_size, _) = app.file_meta(&path);
    let size_text = if file_size > 0 {
        Some(theme::format_bytes(file_size))
    } else {
        None
    };

    let painter = ui.painter();
    let name_font = theme::font_semibold(12.0);
    let meta_font = theme::font_regular(11.5);

    let measure = |s: &str, font: &egui::FontId| {
        painter
            .layout_no_wrap(s.to_string(), font.clone(), Color32::WHITE)
            .size()
            .x
    };
    let name_w = measure(&name, &name_font);

    let full_meta = match (&dims, &size_text) {
        (Some(d), Some(sz)) => format!("   {}   |   {}", d, sz),
        (Some(d), None) => format!("   {}", d),
        (None, Some(sz)) => format!("   {}", sz),
        (None, None) => String::new(),
    };
    let mut meta_candidates = Vec::new();
    if !full_meta.is_empty() {
        meta_candidates.push(full_meta);
    }
    if dims.is_some() && size_text.is_some() {
        meta_candidates.push(format!("   {}", dims.as_deref().unwrap_or("")));
        meta_candidates.push(format!("   {}", size_text.as_deref().unwrap_or("")));
    }
    meta_candidates.push(String::new());

    let min_name_w = 60.0_f32.min(avail_w);
    let mut chosen: Option<(String, String)> = None;
    for meta_str in &meta_candidates {
        let budget = avail_w - measure(meta_str, &meta_font);
        if name_w <= budget {
            chosen = Some((name.clone(), meta_str.clone()));
            break;
        }
    }
    if chosen.is_none() {
        for meta_str in &meta_candidates {
            let budget = avail_w - measure(meta_str, &meta_font);
            if budget >= min_name_w {
                let shown = super::ellipsize_text(painter, &name, name_font.clone(), budget);
                chosen = Some((shown, meta_str.clone()));
                break;
            }
        }
    }
    let (shown_name, shown_meta) = chosen.unwrap_or_else(|| {
        let fallback_w = avail_w.max(8.0);
        (
            super::ellipsize_text(painter, &name, name_font.clone(), fallback_w),
            String::new(),
        )
    });

    let mut job = egui::text::LayoutJob::default();
    let name_fmt = egui::TextFormat {
        font_id: name_font.clone(),
        color: pal.ink,
        ..Default::default()
    };
    job.append(&shown_name, 0.0, name_fmt);

    let meta_fmt = egui::TextFormat {
        font_id: meta_font,
        color: pal.muted,
        ..Default::default()
    };
    if !shown_meta.is_empty() {
        job.append(&shown_meta, 0.0, meta_fmt);
    }

    let galley = painter.layout_job(job);
    let content_w = galley.size().x;
    let pill_h = PILL_H;
    let pill_w = (content_w + 12.0 * 2.0).min(max_pill_outer_w).max(1.0);
    let rect = Rect::from_min_size(
        pos2(pill_x, win_rect.min.y + PILL_TOP),
        vec2(pill_w, pill_h),
    );
    theme::paint_glass_compact(painter, rect, CornerRadius::same(PILL_RADIUS), 1.0);

    // 把整段 galley 的视觉墨迹包围盒中心对齐胶囊中心，避免字体行框上下留白导致偏上
    let ink_cy = (galley.mesh_bounds.min.y + galley.mesh_bounds.max.y) * 0.5;
    let origin_y = rect.center().y - ink_cy;
    painter.galley(pos2(rect.min.x + 12.0, origin_y), galley, Color32::WHITE);

    ui.ctx().data_mut(|d| {
        d.insert_temp(Id::new("kv-file-pill-rect"), rect);
    });
    let hover = ui.interact(rect, Id::new("top-file-pill-hover"), egui::Sense::hover());
    if hover.hovered() {
        let mut lines: Vec<String> = Vec::new();
        lines.push(path.to_string_lossy().to_string());
        if app.st.meta.width > 0 && app.st.meta.height > 0 {
            lines.push(format!("尺寸：{} × {} px", app.st.meta.width, app.st.meta.height));
        }
        if app.st.page_count > 1 {
            lines.push(format!("页码：第 {} / {} 页", app.st.page + 1, app.st.page_count));
        }
        if !app.st.meta.extra.is_empty() {
            lines.push(app.st.meta.extra.clone());
        }
        hover.on_hover_text(lines.join("\n"));
    }

    (rect.max.x, Some(rect))
}

fn draw_home_brand(app: &super::KakaViewApp, ui: &Ui, win_rect: Rect, pal: theme::Palette) -> f32 {
    let cy = win_rect.min.y + PILL_TOP + PILL_H * 0.5;
    let painter = ui.painter();
    let mut x = win_rect.min.x + 16.0;
    if let Some(tex) = &app.brand_tex {
        let r = Rect::from_center_size(pos2(x + 10.0, cy), vec2(20.0, 20.0));
        painter.image(
            tex.id(),
            r,
            Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)),
            Color32::WHITE,
        );
        x += 26.0;
    }
    painter.text(
        pos2(x, cy),
        Align2::LEFT_CENTER,
        "KakaView",
        theme::font_semibold(13.0),
        pal.ink,
    );
    x + 56.0
}

fn draw_right_controls(
    app: &mut super::KakaViewApp,
    ui: &mut Ui,
    win_rect: Rect,
    cy: f32,
    pal: theme::Palette,
) -> Rect {
    let has_files = app.st.has_files();
    let menu_w = 28.0;
    let theme_w = 28.0;
    let gap_after_theme = 8.0;
    let win_btn_w = 30.0;
    let pad = if has_files { 3.0 } else { 0.0 };
    let inner_w = menu_w + theme_w + gap_after_theme + 3.0 * win_btn_w;
    let total_w = inner_w + pad * 2.0;
    let outer = Rect::from_center_size(
        pos2(win_rect.max.x - 14.0 - total_w * 0.5, cy),
        vec2(total_w, PILL_H),
    );
    if has_files {
        theme::paint_glass_compact(ui.painter(), outer, CornerRadius::same(PILL_RADIUS), 1.0);
    }

    let mut x = outer.min.x + pad;
    let pill_top = outer.min.y + pad;
    let pill_h = PILL_H - pad * 2.0;

    let menu_rect = Rect::from_min_size(pos2(x, pill_top), vec2(menu_w, pill_h));
    x += menu_w;
    let menu_press = widgets::pressable(
        ui,
        Id::new("overlay-more-btn"),
        menu_rect,
        CornerRadius::same(6),
    );
    draw_btn_bg(ui, menu_rect, &menu_press, pal, false);
    icons::draw(
        ui.painter(),
        Icon::More,
        menu_rect.center(),
        15.5 * (1.0 - 0.06 * menu_press.press_t),
        super::lerp_color(pal.ink_soft, pal.ink, menu_press.hover_t),
    );
    let menu_popup_id = egui::Popup::menu(&menu_press.response).get_id();
    ui.ctx().data_mut(|d| {
        d.insert_temp(Id::new("kv-more-menu-btn-rect"), menu_rect);
        d.insert_temp(Id::new("kv-more-menu-popup-id"), menu_popup_id);
    });
    let menu_is_open = egui::Popup::is_id_open(ui.ctx(), menu_popup_id);
    let menu_resp = if menu_is_open {
        menu_press.response.clone()
    } else {
        widgets::tooltip(menu_press.response.clone(), "更多菜单", "")
    };
    egui::Popup::menu(&menu_resp)
        .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
        .frame(super::menu_frame())
        .show(|ui| {
            let screen = ui.ctx().content_rect();
            ui.set_min_width(236.0);
            ui.set_max_width(236.0);
            ui.spacing_mut().item_spacing = vec2(0.0, 1.0);
            if screen.height() < 680.0 {
                let max_menu_h = (screen.height() - 64.0).max(200.0);
                widgets::menu_scroll_area(ui, Some(max_menu_h), |ui| {
                    ui.spacing_mut().item_spacing = vec2(0.0, 1.0);
                    show_top_menu(app, ui);
                    ui.add_space(4.0);
                });
            } else {
                show_top_menu(app, ui);
            }
        });

    let theme_rect = Rect::from_min_size(pos2(x, pill_top), vec2(theme_w, pill_h));
    x += theme_w + gap_after_theme;
    let theme_press = widgets::pressable(
        ui,
        Id::new("overlay-theme-btn"),
        theme_rect,
        CornerRadius::same(6),
    );
    draw_btn_bg(ui, theme_rect, &theme_press, pal, false);
    let dark_now = app.st.config.ui_theme == config::UiTheme::Dark;
    icons::draw(
        ui.painter(),
        if dark_now { Icon::Sun } else { Icon::Moon },
        theme_rect.center(),
        15.5 * (1.0 - 0.06 * theme_press.press_t),
        super::lerp_color(pal.ink_soft, pal.ink, theme_press.hover_t),
    );
    let theme_resp = widgets::tooltip(
        theme_press.response,
        if dark_now {
            "切换到浅色界面"
        } else {
            "切换到深色界面"
        },
        "",
    );
    if theme_resp.clicked() {
        app.toggle_ui_theme(ui.ctx());
    }

    for (ic, tip, is_close) in [
        (Icon::Minus, "最小化", false),
        (
            if app.maximized {
                Icon::Restore
            } else {
                Icon::Maximize
            },
            if app.maximized {
                "向下还原"
            } else {
                "最大化"
            },
            false,
        ),
        (Icon::Close, "关闭 (Alt+F4)", true),
    ] {
        let r = Rect::from_min_size(pos2(x, pill_top), vec2(win_btn_w, pill_h));
        x += win_btn_w;
        let press = widgets::pressable(
            ui,
            Id::new(("overlay-winbtn", tip)),
            r,
            CornerRadius::same(6),
        );
        draw_btn_bg(ui, r, &press, pal, is_close);
        let col = if is_close {
            super::lerp_color(pal.ink_soft, Color32::WHITE, press.hover_t)
        } else {
            super::lerp_color(pal.ink_soft, pal.ink, press.hover_t)
        };
        icons::draw(
            ui.painter(),
            ic,
            r.center(),
            15.0 * (1.0 - 0.06 * press.press_t),
            col,
        );
        let resp = widgets::tooltip(press.response, tip, "");
        if resp.clicked() {
            match ic {
                Icon::Close => ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close),
                Icon::Minus => ui
                    .ctx()
                    .send_viewport_cmd(egui::ViewportCommand::Minimized(true)),
                _ => app.toggle_maximize(ui.ctx()),
            }
        }
    }

    outer
}

fn draw_btn_bg(ui: &Ui, rect: Rect, press: &widgets::Press, pal: theme::Palette, is_close: bool) {
    let painter = ui.painter();
    if is_close {
        if press.hover_t > 0.01 {
            let red = super::lerp_color(pal.danger, pal.danger.gamma_multiply(0.8), press.press_t);
            painter.rect_filled(
                rect,
                CornerRadius::same(6),
                red.gamma_multiply(press.hover_t),
            );
        }
    } else {
        if press.hover_t > 0.01 {
            painter.rect_filled(
                rect,
                CornerRadius::same(6),
                pal.surface_hover.gamma_multiply(press.hover_t),
            );
        }
        if press.press_t > 0.01 {
            painter.rect_filled(
                rect,
                CornerRadius::same(6),
                pal.surface_active.gamma_multiply(press.press_t),
            );
        }
    }
}

fn group_label(ui: &mut Ui, text: &str) {
    let pal = theme::active_palette();
    ui.add_space(3.0);
    ui.label(
        egui::RichText::new(text)
            .font(theme::font_medium(11.0))
            .color(pal.muted),
    );
    ui.add_space(1.0);
}

fn show_top_menu(app: &mut super::KakaViewApp, ui: &mut Ui) {
    let has_files = app.st.has_files();

    if widgets::menu_item(ui, Some(Icon::FolderOpen), "打开文件…", "Ctrl+O", false).clicked() {
        widgets::close_all_menus(ui.ctx());
        app.st.open_dialog();
    }
    if widgets::menu_item(ui, Some(Icon::Folder), "打开文件夹…", "", false).clicked() {
        let picked = rfd::FileDialog::new()
            .set_title("选择包含图片的文件夹")
            .pick_folder();
        if let Some(dir) = picked {
            widgets::close_all_menus(ui.ctx());
            app.st.open_target(&dir);
        }
    }
    if widgets::menu_item(ui, Some(Icon::Copy), "粘贴剪贴板", "Ctrl+V", false).clicked() {
        widgets::close_all_menus(ui.ctx());
        app.st.paste_clipboard();
    }

    ui.separator();
    if has_files {
        if widgets::menu_item(ui, Some(Icon::Edit), "重命名当前文件…", "F2", false).clicked() {
            widgets::close_all_menus(ui.ctx());
            app.st.start_rename_current();
        }
        if widgets::menu_item(ui, Some(Icon::Trash), "移入回收站…", "Del", true).clicked() {
            widgets::close_all_menus(ui.ctx());
            app.st.request_delete_current();
        }
        if widgets::menu_item(ui, Some(Icon::External), "在新窗口中打开", "", false).clicked() {
            widgets::close_all_menus(ui.ctx());
            app.st.open_in_new_window();
        }
        if widgets::menu_item(ui, Some(Icon::Ps), "在 Photoshop 中打开", "P", false).clicked() {
            widgets::close_all_menus(ui.ctx());
            if let Some(p) = app.st.current_path().map(Path::to_path_buf) {
                app.st.open_in_ps(&p);
            }
        }
        ui.separator();
    }

    widgets::menu_submenu(ui, Some(Icon::Layers), "排序与筛选", |ui| {
        show_sort_submenu(app, ui);
    });
    widgets::menu_submenu(ui, Some(Icon::Page), "浏览与放映", |ui| {
        show_browse_submenu(app, ui);
    });
    widgets::menu_submenu(ui, Some(Icon::Aperture), "外观与画布", |ui| {
        show_appearance_submenu(app, ui);
    });
    if has_files {
        widgets::menu_submenu(ui, Some(Icon::Download), "导出与复制", |ui| {
            show_export_submenu(app, ui);
        });
    }

    ui.separator();
    if widgets::menu_item(ui, Some(Icon::Fullscreen), "纯净看图", "Shift+H", false).clicked() {
        widgets::close_all_menus(ui.ctx());
        app.clean_mode = !app.clean_mode;
        if !app.clean_mode {
            app.toolbar_active_until = ui.ctx().input(|i| i.time as f64) + 2.0;
            app.st.hud_last_action = None;
        }
    }
    if widgets::menu_item(
        ui,
        if app.st.lock_zoom { Some(Icon::Check) } else { Some(Icon::Lock) },
        "锁定缩放",
        if app.st.lock_zoom { "已开启" } else { "Ctrl+K" },
        false,
    )
    .clicked()
    {
        widgets::close_all_menus(ui.ctx());
        app.st.lock_zoom = !app.st.lock_zoom;
        app.st.toast(if app.st.lock_zoom {
            "已锁定缩放：切换图片保持当前缩放倍率"
        } else {
            "已取消缩放锁定：切换图片恢复适应窗口"
        });
    }
    if widgets::menu_item(
        ui,
        if app.st.birdseye_open { Some(Icon::Check) } else { Some(Icon::Eye) },
        "鹰眼导航",
        if app.st.birdseye_open { "已开启" } else { "Ctrl+B" },
        false,
    )
    .clicked()
    {
        widgets::close_all_menus(ui.ctx());
        app.st.birdseye_open = !app.st.birdseye_open;
    }
    if widgets::menu_item(
        ui,
        if app.window_on_top { Some(Icon::Check) } else { Some(Icon::Pin) },
        "窗口置顶",
        if app.window_on_top { "已开启" } else { "" },
        false,
    )
    .clicked()
    {
        widgets::close_all_menus(ui.ctx());
        app.set_window_on_top(ui.ctx(), !app.window_on_top);
        app.st.config.window_on_top = app.window_on_top;
        app.st.save_config_async();
    }

    ui.separator();
    if widgets::menu_item(ui, Some(Icon::Settings), "设置…", "", false).clicked() {
        widgets::close_all_menus(ui.ctx());
        app.settings_open = true;
    }
    if widgets::menu_item(
        ui,
        Some(Icon::Restore),
        "文件关联与打开方式…",
        "",
        false,
    )
    .clicked()
    {
        widgets::close_all_menus(ui.ctx());
        app.assoc_open = true;
    }
    if widgets::menu_item(ui, Some(Icon::Keyboard), "键盘快捷键", "/", false).clicked() {
        widgets::close_all_menus(ui.ctx());
        app.st.show_help = true;
    }
    if widgets::menu_item(ui, Some(Icon::Download), "检查更新…", "", false).clicked() {
        widgets::close_all_menus(ui.ctx());
        app.open_update_check();
    }
    if widgets::menu_item(ui, Some(Icon::Info), "关于 KakaView", "", false).clicked() {
        widgets::close_all_menus(ui.ctx());
        app.about_open = true;
    }
}

fn show_sort_submenu(app: &mut super::KakaViewApp, ui: &mut Ui) {
    for (order, name) in [
        (config::SortOrder::Name, "按文件名排序"),
        (config::SortOrder::Modified, "按修改时间排序"),
        (config::SortOrder::Size, "按文件大小排序"),
        (config::SortOrder::Kind, "按文件类型排序"),
    ] {
        let cur = app.st.config.sort_order == order;
        if widgets::menu_item(ui, if cur { Some(Icon::Check) } else { None }, name, "", false).clicked()
        {
            app.st.set_sort_order(order);
        }
    }
    let desc = app.st.config.sort_descending;
    if widgets::menu_item(
        ui,
        Some(Icon::Reset),
        if desc { "方向：降序" } else { "方向：升序" },
        "",
        false,
    )
    .clicked()
    {
        app.st.toggle_sort_descending();
    }

    ui.separator();
    let fav_only = app.st.browse_filter.favorites_only;
    if widgets::menu_item(
        ui,
        Some(if fav_only { Icon::StarFilled } else { Icon::Star }),
        "只看收藏",
        if fav_only { "已开启" } else { "" },
        false,
    )
    .clicked()
    {
        app.st.browse_filter.favorites_only = !fav_only;
        app.st.refresh_browse_view();
    }
    if app.st.is_browse_filtered()
        && widgets::menu_item(ui, Some(Icon::Close), "清除筛选与搜索", "", false).clicked()
    {
        widgets::close_all_menus(ui.ctx());
        app.st.clear_browse_filters();
    }
}

fn show_browse_submenu(app: &mut super::KakaViewApp, ui: &mut Ui) {
    if widgets::menu_item(
        ui,
        Some(Icon::Eye),
        if app.st.slideshow_active {
            "停止幻灯片放映"
        } else {
            "开始幻灯片放映"
        },
        "F5",
        false,
    )
    .clicked()
    {
        widgets::close_all_menus(ui.ctx());
        app.st.toggle_slideshow(ui.ctx());
    }

    group_label(
        ui,
        &format!("幻灯片间隔（当前 {} 秒）", app.st.config.slideshow_interval_secs),
    );
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 6.0;
        for secs in [2u32, 4, 8] {
            let active = app.st.config.slideshow_interval_secs == secs;
            let variant = if active {
                widgets::ButtonVariant::Primary
            } else {
                widgets::ButtonVariant::Secondary
            };
            if widgets::Button::new(format!("{secs} 秒"))
                .variant(variant)
                .size(widgets::ButtonSize::Sm)
                .show(ui, Id::new(("menu-slide-secs", secs)))
                .clicked()
            {
                app.st.config.slideshow_interval_secs = secs;
                app.st.save_config_async();
            }
        }
    });

    ui.separator();
    let loop_on = app.st.config.loop_navigation;
    if widgets::menu_item(
        ui,
        if loop_on { Some(Icon::Check) } else { None },
        "循环翻页",
        if loop_on { "已开启" } else { "" },
        false,
    )
    .clicked()
    {
        widgets::close_all_menus(ui.ctx());
        app.st.config.loop_navigation = !loop_on;
        app.st.save_config_async();
    }
    if widgets::menu_item(ui, Some(Icon::Fullscreen), "切换全屏", "F11", false).clicked() {
        widgets::close_all_menus(ui.ctx());
        app.fullscreen = !app.fullscreen;
        ui.ctx()
            .send_viewport_cmd(egui::ViewportCommand::Fullscreen(app.fullscreen));
    }
    if app.st.has_files() {
        if widgets::menu_item(
            ui,
            Some(Icon::CopyFiles),
            if app.st.move_drag_mode {
                "左键：平移优先"
            } else {
                "左键：拎图优先"
            },
            "M",
            false,
        )
        .clicked()
        {
            widgets::close_all_menus(ui.ctx());
            app.st.move_drag_mode = !app.st.move_drag_mode;
            app.st.sync_ui_state_to_config();
        }
    }
    if widgets::menu_item(ui, Some(Icon::ChevronLeft), "返回首页", "Ctrl+W", false).clicked() {
        widgets::close_all_menus(ui.ctx());
        app.st.close_to_home();
    }
}

fn show_appearance_submenu(app: &mut super::KakaViewApp, ui: &mut Ui) {
    use config::CanvasBg;

    let dark_now = app.st.config.ui_theme == config::UiTheme::Dark;
    if widgets::menu_item(
        ui,
        Some(if dark_now { Icon::Sun } else { Icon::Moon }),
        if dark_now {
            "使用浅色主题"
        } else {
            "使用深色主题"
        },
        "",
        false,
    )
    .clicked()
    {
        widgets::close_all_menus(ui.ctx());
        app.toggle_ui_theme(ui.ctx());
    }

    group_label(ui, "画布背景");
    let bg = app.st.canvas_bg;
    for (mode, label) in [
        (CanvasBg::White, "纯净画布"),
        (CanvasBg::Ambient, "当前图柔焦色晕"),
        (CanvasBg::Checkerboard, "透明棋盘格"),
    ] {
        let cur = bg == mode;
        if widgets::menu_item(ui, if cur { Some(Icon::Check) } else { None }, label, "", false).clicked()
        {
            app.st.set_bg(mode);
        }
    }

    group_label(ui, "界面缩放");
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 4.0;
        for (pct, text) in [(0.8f32, "80%"), (1.0, "100%"), (1.25, "125%"), (1.5, "150%")] {
            let active = (app.st.config.ui_scale - pct).abs() < 0.01;
            let variant = if active {
                widgets::ButtonVariant::Primary
            } else {
                widgets::ButtonVariant::Secondary
            };
            if widgets::Button::new(text)
                .variant(variant)
                .size(widgets::ButtonSize::Sm)
                .show(ui, Id::new(("menu-ui-scale", text)))
                .clicked()
            {
                let s = config::clamp_ui_scale(pct);
                ui.ctx().set_zoom_factor(s);
                app.st.config.ui_scale = s;
                app.st.save_config_async();
            }
        }
    });

    ui.separator();
    let win_w = ui.ctx().content_rect().width();
    if widgets::menu_item(
        ui,
        if app.st.thumb_open { Some(Icon::Check) } else { Some(Icon::ThumbPanel) },
        "显示缩略图面板",
        "B",
        false,
    )
    .clicked()
    {
        widgets::close_all_menus(ui.ctx());
        app.st.toggle_thumb_panel(win_w);
    }
    if widgets::menu_item(
        ui,
        if app.st.info_open { Some(Icon::Check) } else { Some(Icon::InfoPanel) },
        "显示信息面板",
        "I",
        false,
    )
    .clicked()
    {
        widgets::close_all_menus(ui.ctx());
        app.st.toggle_info_panel(win_w);
    }
    if widgets::menu_item(
        ui,
        Some(Icon::Pin),
        if app.st.toolbar_pinned {
            "取消固定底部工具栏"
        } else {
            "固定底部工具栏"
        },
        "",
        false,
    )
    .clicked()
    {
        widgets::close_all_menus(ui.ctx());
        app.st.toolbar_pinned = !app.st.toolbar_pinned;
        app.toolbar_active_until = ui.ctx().input(|i| i.time as f64) + 2.5;
        app.st.sync_ui_state_to_config();
    }
}

fn show_export_submenu(app: &mut super::KakaViewApp, ui: &mut Ui) {
    use kakaview_core::file_ops::ExportFormat;

    let can_save_rot = app.st.can_save_rotation_in_place();
    ui.add_enabled_ui(can_save_rot, |ui| {
        if widgets::menu_item(ui, Some(Icon::RotateRight), "保存旋转到原文件", "S", false).clicked() {
            widgets::close_all_menus(ui.ctx());
            app.st.request_rotate_save();
        }
    });
    if widgets::menu_item(ui, Some(Icon::Download), "导出为 PNG…", "Ctrl+S", false).clicked() {
        widgets::close_all_menus(ui.ctx());
        app.st.export_png();
    }
    if widgets::menu_item(ui, Some(Icon::Download), "导出为 JPG…", "Ctrl+Shift+S", false).clicked() {
        widgets::close_all_menus(ui.ctx());
        app.st.export_image(ExportFormat::Jpeg {
            quality: app.st.png_export_jpeg_quality,
        });
    }
    if widgets::menu_item(ui, Some(Icon::Download), "导出为 WebP…", "", false).clicked() {
        widgets::close_all_menus(ui.ctx());
        app.st.export_image(ExportFormat::WebP);
    }
    if widgets::menu_item(ui, Some(Icon::Download), "快速导出 PNG 到原图目录", "", false).clicked() {
        widgets::close_all_menus(ui.ctx());
        app.st.quick_export_png();
    }
    ui.separator();
    if widgets::menu_item(ui, Some(Icon::Copy), "复制图片", "Ctrl+C", false).clicked() {
        widgets::close_all_menus(ui.ctx());
        app.st.copy_image_async();
    }
    if let Some(path) = app.st.current_path().map(Path::to_path_buf) {
        if widgets::menu_item(ui, Some(Icon::CopyFiles), "复制文件", "", false).clicked() {
            widgets::close_all_menus(ui.ctx());
            match kakaview_core::platform::copy_file_to_clipboard(&path) {
                Ok(()) => app.st.toast_accent("已复制文件，可 Ctrl+V 粘贴"),
                Err(e) => app.st.toast_error(e),
            }
        }
        if widgets::menu_item(ui, Some(Icon::FileText), "复制文件路径", "Ctrl+Shift+C", false).clicked() {
            widgets::close_all_menus(ui.ctx());
            ui.ctx().copy_text(path.to_string_lossy().to_string());
            app.st.toast_accent("已复制文件路径");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::right_click_tests;

    #[test]
    fn file_pill_stays_at_top_left_when_thumb_drawer_toggles() {
        let mut app = right_click_tests::test_app();
        let dir = std::env::temp_dir().join(format!(
            "kv-pill-pos-test-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("sample.png");
        image::RgbImage::new(8, 8).save(&p).unwrap();
        app.st.set_files(vec![p.clone()], 0);
        app.st.thumb_open = false;

        let ctx = egui::Context::default();
        theme::install_fonts(&ctx);
        theme::apply_visuals(&ctx, config::UiTheme::Dark);
        let win_rect = Rect::from_min_size(pos2(0.0, 0.0), vec2(1600.0, 1000.0));

        let pill_min_x_for = |app: &mut super::super::KakaViewApp| -> f32 {
            let _ = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(win_rect),
                    ..Default::default()
                },
                |root_ui| {
                    egui::CentralPanel::default().show(root_ui, |ui| {
                        draw_top_overlay(app, ui, win_rect);
                    });
                },
            );
            ctx.data(|d| d.get_temp::<Rect>(Id::new("kv-file-pill-rect")))
                .expect("file pill rect must exist when a file is open")
                .min
                .x
        };

        let x_closed = pill_min_x_for(&mut app);
        app.st.set_thumb_panel(true, win_rect.width());
        let x_open = pill_min_x_for(&mut app);
        app.st.set_thumb_panel(false, win_rect.width());
        let x_closed_again = pill_min_x_for(&mut app);

        assert!((x_closed - (win_rect.min.x + 14.0)).abs() < 0.01);
        assert_eq!(x_closed, x_open, "打开缩略图面板时左上角标题胶囊不得右移");
        assert_eq!(x_closed, x_closed_again);
    }
}
