use eframe::egui::{
    self, Align, Color32, Frame, Id, Layout, Margin, RichText, Stroke, Ui, vec2,
};
use kakaview_core::{assoc, config, platform, theme, widgets};

use super::KakaViewApp;
use kakaview_core::icons::{self, Icon};

struct ModalChromeOptions {
    body_scrolls: bool,
    footer_divider: bool,
    bar_width: Option<f32>,
}

fn modal_chrome_with_footer(
    ctx: &egui::Context,
    modal_id: &str,
    title: &str,
    subtitle: Option<&str>,
    close_icon_id: &str,
    width: f32,
    body_max_h: f32,
    options: ModalChromeOptions,
    add_contents: impl FnOnce(&mut Ui),
    add_footer: impl FnOnce(&mut Ui),
) -> bool {
    let pal = theme::active_palette();
    let screen = ctx.content_rect();
    let w = width.min((screen.width() - 2.0 * theme::space::XL).max(280.0));
    let chrome_reserve = if subtitle.is_some() { 154.0 } else { 136.0 };
    let body_max = (body_max_h)
        .min((screen.height() - 48.0 - chrome_reserve).max(160.0))
        .max(120.0);

    let mut close = false;
    let resp = egui::Modal::new(Id::new(modal_id))
        .backdrop_color(pal.scrim)
        .frame(Frame::new())
        .area(egui::Modal::default_area(Id::new(modal_id)).fade_in(false))
        .show(ctx, |ui| {
            Frame::new()
                .fill(pal.surface)
                .stroke(Stroke::new(1.0, pal.border_strong))
                .corner_radius(theme::RADIUS_PANEL)
                .inner_margin(Margin::symmetric(
                    theme::space::XL as i8,
                    theme::space::L as i8,
                ))
                .shadow(pal.shadow_dialog)
                .show(ui, |ui| {
                    ui.set_width(w - theme::space::XL * 2.0);
                    ui.spacing_mut().item_spacing.y = theme::space::S;

                    ui.allocate_ui_with_layout(
                        vec2(ui.available_width(), theme::size::CONTROL),
                        Layout::left_to_right(Align::Center),
                        |ui| {
                            ui.vertical(|ui| {
                                ui.spacing_mut().item_spacing.y = theme::space::XXS;
                                ui.label(
                                    RichText::new(title)
                                        .font(theme::font_title())
                                        .color(pal.ink),
                                );
                                if let Some(sub) = subtitle {
                                    ui.label(
                                        RichText::new(sub)
                                            .font(theme::font_caption())
                                            .color(pal.muted),
                                    );
                                }
                            });
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                if widgets::icon_button(
                                    ui,
                                    Id::new(close_icon_id),
                                    Icon::Close,
                                    vec2(theme::size::HIT_MIN, theme::size::HIT_MIN),
                                    theme::size::ICON_SM,
                                    Color32::TRANSPARENT,
                                    pal.muted,
                                    "关闭",
                                    "Esc",
                                )
                                .clicked()
                                {
                                    close = true;
                                }
                            });
                        },
                    );

                    ui.add_space(theme::space::S);
                    if options.body_scrolls {
                        let scroll = &mut ui.spacing_mut().scroll;
                        scroll.floating = false;
                        scroll.bar_width = options.bar_width.unwrap_or(5.0);
                        scroll.bar_inner_margin = 4.0;
                        scroll.bar_outer_margin = 2.0;
                        egui::ScrollArea::vertical()
                            .id_salt(Id::new(modal_id).with("body-scroll"))
                            .max_height(body_max)
                            .auto_shrink([false, true])
                            .scroll_bar_visibility(
                                egui::scroll_area::ScrollBarVisibility::VisibleWhenNeeded,
                            )
                            .show(ui, |ui| {
                                ui.set_width((ui.available_width() - 4.0).max(80.0));
                                add_contents(ui);
                            });
                        if options.footer_divider {
                            ui.separator();
                        }
                    } else {
                        add_contents(ui);
                    }
                    add_footer(ui);
                });
        });
    close || resp.should_close()
}

fn group_title(ui: &mut Ui, text: &str) {
    let pal = theme::active_palette();
    ui.add_space(theme::space::S);
    ui.label(
        RichText::new(text)
            .font(theme::font_semibold(theme::TYPE_LABEL))
            .color(pal.ink),
    );
}

fn group_desc(ui: &mut Ui, text: &str) {
    let pal = theme::active_palette();
    ui.label(
        RichText::new(text)
            .font(theme::font_caption())
            .color(pal.muted),
    );
}

fn setting_row(ui: &mut Ui, label: &str, add_control: impl FnOnce(&mut Ui)) {
    let pal = theme::active_palette();
    ui.allocate_ui_with_layout(
        vec2(ui.available_width(), theme::size::BUTTON_LG),
        Layout::left_to_right(Align::Center),
        |ui| {
            ui.label(
                RichText::new(label)
                    .font(theme::font_regular(theme::TYPE_BODY))
                    .color(pal.ink_soft),
            );
            ui.with_layout(Layout::right_to_left(Align::Center), add_control);
        },
    );
}

fn stepper_value(ui: &mut Ui, text: &str, width: f32) {
    let pal = theme::active_palette();
    let (rect, _) = ui.allocate_exact_size(vec2(width, 28.0), egui::Sense::hover());
    ui.painter().text(
        rect.center(),
        egui::Align2::CENTER_CENTER,
        text,
        theme::font_number(theme::TYPE_BODY),
        pal.ink,
    );
}

pub fn draw_settings_window(app: &mut KakaViewApp, ctx: &egui::Context) {
    if !app.settings_open {
        return;
    }

    let mut open_about = false;
    let mut reset_defaults = false;
    let settings_body_max_h = (ctx.content_rect().height() - 110.0).clamp(320.0, 580.0);
    let mut close = modal_chrome_with_footer(
        ctx,
        "kakaview-settings-modal",
        "设置",
        Some("外观、画布、浏览习惯与系统集成"),
        "settings-close-x",
        520.0,
        settings_body_max_h,
        ModalChromeOptions {
            body_scrolls: true,
            footer_divider: true,
            bar_width: Some(5.0),
        },
        |ui| {
            let pal = theme::active_palette();
            group_title(ui, "外观与画布");
            setting_row(ui, "界面主题", |ui| {
                let cur = app.st.config.ui_theme;
                let dark = matches!(cur, config::UiTheme::Dark);
                if widgets::Button::new("深色")
                    .variant(if matches!(cur, config::UiTheme::Dark) {
                        widgets::ButtonVariant::Primary
                    } else {
                        widgets::ButtonVariant::Secondary
                    })
                    .size(widgets::ButtonSize::Sm)
                    .show(ui, Id::new("settings-theme-dark"))
                    .clicked()
                {
                    if !dark {
                        app.toggle_ui_theme(ctx);
                    }
                }
                if widgets::Button::new("浅色")
                    .variant(if matches!(cur, config::UiTheme::Light) {
                        widgets::ButtonVariant::Primary
                    } else {
                        widgets::ButtonVariant::Secondary
                    })
                    .size(widgets::ButtonSize::Sm)
                    .show(ui, Id::new("settings-theme-light"))
                    .clicked()
                {
                    if dark {
                        app.toggle_ui_theme(ctx);
                    }
                }
            });
            group_desc(ui, "画布背景独立于界面主题，切换后立即生效。");

            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = vec2(theme::space::S, theme::space::S);
                for (mode, label, icon) in [
                    (config::CanvasBg::White, "纯色画布", None),
                    (config::CanvasBg::Ambient, "当前图柔焦色晕", Some(Icon::Drop)),
                    (config::CanvasBg::Checkerboard, "透明棋盘格", Some(Icon::Checker)),
                ] {
                    let selected = app.st.canvas_bg == mode;
                    let variant = if selected {
                        widgets::ButtonVariant::Primary
                    } else {
                        widgets::ButtonVariant::Secondary
                    };
                    let mut btn = widgets::Button::new(label)
                        .variant(variant)
                        .size(widgets::ButtonSize::Sm);
                    if let Some(ic) = icon {
                        btn = btn.icon(ic);
                    }
                    if btn
                        .show(ui, Id::new(("settings-bg", label)))
                        .clicked()
                    {
                        app.st.set_bg(mode);
                    }
                }
            });
            group_desc(ui, "纯色画布在浅色主题为纯白、深色主题为近黑。");

            ui.allocate_ui_with_layout(
                vec2(ui.available_width(), 28.0),
                Layout::left_to_right(Align::Center),
                |ui| {
                    ui.label(
                        RichText::new("界面缩放")
                            .font(theme::font_regular(theme::TYPE_BODY))
                            .color(pal.ink_soft),
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        stepper_value(
                            ui,
                            &format!("{:.0}%", app.st.config.ui_scale * 100.0),
                            52.0,
                        );
                    });
                },
            );
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = theme::space::S;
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
                        .show(ui, Id::new(("settings-scale", text)))
                        .clicked()
                    {
                        let s = config::clamp_ui_scale(pct);
                        app.st.config.ui_scale = s;
                        ctx.set_zoom_factor(s);
                        app.st.save_config_async();
                    }
                }
            });

            setting_row(ui, "窗口置顶", |ui| {
                let mut on_top = app.window_on_top;
                if widgets::toggle_switch(ui, &mut on_top, "").clicked() {
                    app.set_window_on_top(ctx, on_top);
                    app.st.config.window_on_top = on_top;
                    app.st.save_config_async();
                }
            });
            group_desc(ui, "开启后看图窗口始终保持在其他窗口上方。");

            setting_row(ui, "减弱动态效果", |ui| {
                let mut reduce_motion = app.st.reduce_motion;
                if widgets::toggle_switch(ui, &mut reduce_motion, "").clicked() {
                    app.st.reduce_motion = reduce_motion;
                    theme::set_reduce_motion(reduce_motion);
                    app.st.config.reduce_motion = Some(reduce_motion);
                    app.st.save_config_async();
                }
            });
            group_desc(ui, "减少界面过渡动画，让操作更直接；默认跟随系统动画效果设置。");

            group_title(ui, "浏览与放映");
            setting_row(ui, "循环翻页", |ui| {
                let mut loop_nav = app.st.config.loop_navigation;
                if widgets::toggle_switch(ui, &mut loop_nav, "").clicked() {
                    app.st.config.loop_navigation = loop_nav;
                    app.st.save_config_async();
                }
            });
            group_desc(ui, "开启后翻到最后一张再继续翻页会回到第一张。");

            setting_row(ui, "幻灯片每张间隔", |ui| {
                if widgets::icon_button(
                    ui,
                    Id::new("settings-interval-plus"),
                    Icon::Plus,
                    vec2(28.0, 28.0),
                    theme::size::ICON_SM,
                    Color32::TRANSPARENT,
                    pal.muted,
                    "增加间隔",
                    "",
                )
                .clicked()
                {
                    app.st.config.slideshow_interval_secs = (app.st.config.slideshow_interval_secs + 1).min(60);
                    app.st.save_config_async();
                }
                stepper_value(
                    ui,
                    &format!("{} 秒", app.st.config.slideshow_interval_secs),
                    52.0,
                );
                if widgets::icon_button(
                    ui,
                    Id::new("settings-interval-minus"),
                    Icon::Minus,
                    vec2(28.0, 28.0),
                    theme::size::ICON_SM,
                    Color32::TRANSPARENT,
                    pal.muted,
                    "减少间隔",
                    "",
                )
                .clicked()
                {
                    app.st.config.slideshow_interval_secs = app.st.config.slideshow_interval_secs.saturating_sub(1).max(1);
                    app.st.save_config_async();
                }
            });

            setting_row(ui, "固定底部工具栏", |ui| {
                let mut pinned = app.st.toolbar_pinned;
                if widgets::toggle_switch(ui, &mut pinned, "").clicked() {
                    app.st.toolbar_pinned = pinned;
                    app.st.sync_ui_state_to_config();
                    app.st.save_config_async();
                }
            });
            group_desc(ui, "不固定时工具栏自动隐藏，鼠标移到窗口底部或切换图片时会短暂出现。");

            setting_row(ui, "删除前确认", |ui| {
                let mut confirm = app.st.config.confirm_delete;
                if widgets::toggle_switch(ui, &mut confirm, "").clicked() {
                    app.st.config.confirm_delete = confirm;
                    app.st.save_config_async();
                }
            });
            group_desc(ui, "按 Delete 或菜单移入回收站前弹出确认框；关闭后直接移入回收站（仍可 Ctrl+Z 撤销）。");

            setting_row(ui, "滚轮行为", |ui| {
                use config::WheelMode;
                let cur = app.st.config.wheel_mode;
                if widgets::Button::new("翻页浏览")
                    .variant(if cur == WheelMode::Navigate {
                        widgets::ButtonVariant::Primary
                    } else {
                        widgets::ButtonVariant::Secondary
                    })
                    .size(widgets::ButtonSize::Sm)
                    .show(ui, Id::new("settings-wheel-navigate"))
                    .clicked()
                {
                    app.st.config.wheel_mode = WheelMode::Navigate;
                    app.st.save_config_async();
                }
                if widgets::Button::new("缩放画面")
                    .variant(if cur == WheelMode::Zoom {
                        widgets::ButtonVariant::Primary
                    } else {
                        widgets::ButtonVariant::Secondary
                    })
                    .size(widgets::ButtonSize::Sm)
                    .show(ui, Id::new("settings-wheel-zoom"))
                    .clicked()
                {
                    app.st.config.wheel_mode = WheelMode::Zoom;
                    app.st.save_config_async();
                }
            });
            group_desc(ui, "选翻页浏览时：滚轮切换图片/文档页，按住 Ctrl 滚轮缩放画面。");

            setting_row(ui, "按 Esc 退出方式", |ui| {
                use config::EscHomeBehavior;
                let cur = app.st.config.esc_home_behavior;
                if widgets::Button::new("返回首页")
                    .variant(if cur == EscHomeBehavior::BackHome {
                        widgets::ButtonVariant::Primary
                    } else {
                        widgets::ButtonVariant::Secondary
                    })
                    .size(widgets::ButtonSize::Sm)
                    .show(ui, Id::new("settings-esc-home"))
                    .clicked()
                {
                    app.st.config.esc_home_behavior = EscHomeBehavior::BackHome;
                    app.st.save_config_async();
                }
                if widgets::Button::new("逐层退出并关窗")
                    .variant(if cur == EscHomeBehavior::CloseWindow {
                        widgets::ButtonVariant::Primary
                    } else {
                        widgets::ButtonVariant::Secondary
                    })
                    .size(widgets::ButtonSize::Sm)
                    .show(ui, Id::new("settings-esc-close"))
                    .clicked()
                {
                    app.st.config.esc_home_behavior = EscHomeBehavior::CloseWindow;
                    app.st.save_config_async();
                }
            });
            group_desc(ui, "选择返回首页时，看图无面板/菜单打开时按 Esc 回到欢迎首页；在首页按 Esc 关闭窗口。");

            setting_row(ui, "鼠标左键习惯", |ui| {
                let cur_move = app.st.move_drag_mode;
                if widgets::Button::new("拎图优先")
                    .variant(if !cur_move {
                        widgets::ButtonVariant::Primary
                    } else {
                        widgets::ButtonVariant::Secondary
                    })
                    .size(widgets::ButtonSize::Sm)
                    .show(ui, Id::new("settings-drag-lift"))
                    .clicked()
                {
                    app.st.move_drag_mode = false;
                    app.st.sync_ui_state_to_config();
                    app.st.save_config_async();
                }
                if widgets::Button::new("平移优先")
                    .variant(if cur_move {
                        widgets::ButtonVariant::Primary
                    } else {
                        widgets::ButtonVariant::Secondary
                    })
                    .size(widgets::ButtonSize::Sm)
                    .show(ui, Id::new("settings-drag-pan"))
                    .clicked()
                {
                    app.st.move_drag_mode = true;
                    app.st.sync_ui_state_to_config();
                    app.st.save_config_async();
                }
            });
            group_desc(ui, "平移优先：按住拖动直接平移画面，长按 0.4 秒不动再拖可拎图；拎图优先：长按约 0.34 秒不动拎图，直接拖动平移画面。也可按 M 切换。");

            setting_row(ui, "优先新窗口打开", |ui| {
                let mut new_win = app.st.config.open_in_new_window;
                if widgets::toggle_switch(ui, &mut new_win, "").clicked() {
                    app.st.config.open_in_new_window = new_win;
                    app.st.save_config_async();
                }
            });
            group_desc(ui, "开启后，在资源管理器双击其他图片时新开独立窗口，不打断当前看图窗口（也可右键「在新窗口中打开」）。");

            group_title(ui, "系统集成");
            setting_row(ui, "PDF 显示批注与印章", |ui| {
                let mut pdf_ann = app.st.config.pdf_render_annotations;
                if widgets::toggle_switch(ui, &mut pdf_ann, "").clicked() {
                    app.st.config.pdf_render_annotations = pdf_ann;
                    crate::config::set_pdf_render_annotations(pdf_ann);
                    app.st.save_config_async();
                }
            });
            group_desc(ui, "关闭后重新打开 PDF 生效。");

            ui.add_space(theme::space::XXS);
            let mut ctx_reg = assoc::is_context_menu_registered();
            if widgets::checkbox(ui, &mut ctx_reg, "在资源管理器右键菜单显示「用 KakaView 查看」")
            {
                let r = if ctx_reg {
                    assoc::register_context_menu()
                } else {
                    assoc::unregister_context_menu()
                };
                match r {
                    Ok(()) => {
                        app.st.config.auto_context_menu = ctx_reg;
                        app.st.save_config_async();
                        app.st.toast("资源管理器右键菜单已更新");
                    }
                    Err(e) => app.st.toast_error(e),
                }
            }

            ui.add_space(theme::space::XXS);
            let thumb_registered = assoc::is_thumbnail_handler_registered();
            setting_row(ui, "资源管理器缩略图（PSD/PSB/AI/PDF/EPS/SVG/TIFF）", |ui| {
                if thumb_registered {
                    if widgets::Button::new("已启用")
                        .variant(widgets::ButtonVariant::Secondary)
                        .icon(Icon::Check)
                        .size(widgets::ButtonSize::Sm)
                        .show(ui, Id::new("settings-thumb-toggle"))
                        .clicked()
                    {
                        match assoc::elevate_unregister_thumbnail() {
                            Ok(()) => app.st.toast("已移除资源管理器缩略图处理器"),
                            Err(e) => app.st.toast_error(e),
                        }
                    }
                } else if widgets::Button::new("启用缩略图…")
                    .variant(widgets::ButtonVariant::Primary)
                    .icon(Icon::Grid)
                    .size(widgets::ButtonSize::Sm)
                    .show(ui, Id::new("settings-thumb-toggle"))
                    .clicked()
                {
                    match assoc::elevate_register_thumbnail() {
                        Ok(()) => app.st.toast("已注册资源管理器缩略图处理器"),
                        Err(e) => app.st.toast_error(e),
                    }
                }
            });
            group_desc(ui, "Windows 的缩略图提取进程只加载机器级（HKLM）注册的处理器，启用/关闭需要管理员授权；关闭后会恢复原先的缩略图处理器（如 2345 看图王）。");

            group_desc(ui, "逐个格式决定浏览文件夹时是否在 KakaView 内加载，以及是否加入右键「打开方式」；默认应用由你在系统设置页亲自确认。");

            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = vec2(theme::space::S, theme::space::S);
                if widgets::Button::new("文件关联与打开方式")
                    .variant(widgets::ButtonVariant::Secondary)
                    .icon(Icon::Star)
                    .size(widgets::ButtonSize::Sm)
                    .show(ui, Id::new("settings-open-assoc"))
                    .clicked()
                {
                    app.assoc_open = true;
                    app.settings_open = false;
                }
                if widgets::Button::new("Windows 默认应用设置")
                    .variant(widgets::ButtonVariant::Ghost)
                    .icon(Icon::External)
                    .size(widgets::ButtonSize::Sm)
                    .show(ui, Id::new("settings-system-defaults"))
                    .clicked()
                {
                    if assoc::launch_system_default_settings().is_ok() {
                        app.st.toast("已打开系统「默认应用」设置页");
                    } else {
                        app.st.toast_error("无法打开系统默认应用设置页");
                    }
                }
            });
            ui.add_space(8.0);

            group_title(ui, "更新");
            setting_row(ui, "启动时自动检查更新", |ui| {
                let mut auto = app.st.config.auto_check_update;
                if widgets::toggle_switch(ui, &mut auto, "").clicked() {
                    app.st.config.auto_check_update = auto;
                    app.st.save_config_async();
                }
            });
            group_desc(ui, "自动从官方 GitHub Releases 获取新版本，不会自动安装。");
            if widgets::Button::new("检查更新…")
                .variant(widgets::ButtonVariant::Secondary)
                .icon(Icon::Download)
                .size(widgets::ButtonSize::Sm)
                .show(ui, Id::new("settings-check-update"))
                .clicked()
            {
                app.open_update_check();
                app.settings_open = false;
            }
        },
        |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = vec2(theme::space::S, theme::space::S);
                if widgets::Button::new("关于 KakaView")
                    .variant(widgets::ButtonVariant::Secondary)
                    .icon(Icon::Info)
                    .size(widgets::ButtonSize::Sm)
                    .show(ui, Id::new("settings-open-about"))
                    .clicked()
                {
                    open_about = true;
                }
                if widgets::Button::new("恢复默认设置")
                    .variant(widgets::ButtonVariant::Ghost)
                    .icon(Icon::Reset)
                    .size(widgets::ButtonSize::Sm)
                    .show(ui, Id::new("settings-reset-defaults"))
                    .clicked()
                {
                    reset_defaults = true;
                }
            });
            group_desc(ui, "恢复默认设置仅重置外观与浏览偏好，保留收藏、标签与最近记录。");
            ui.add_space(theme::space::XS);
        },
    );

    if open_about {
        app.about_open = true;
        app.settings_open = false;
        close = false;
    }
    if reset_defaults {
        apply_default_settings(app, ctx);
    }
    if close {
        app.settings_open = false;
    }
}

fn apply_default_settings(app: &mut KakaViewApp, ctx: &egui::Context) {
    let defaults = config::AppConfig::default();
    app.st.config.ui_theme = defaults.ui_theme;
    app.st.config.ui_scale = defaults.ui_scale;
    app.st.set_bg(defaults.canvas_bg);
    app.st.toolbar_pinned = defaults.toolbar_pinned;
    app.st.move_drag_mode = defaults.move_drag_mode;
    app.st.config.loop_navigation = defaults.loop_navigation;
    app.st.config.slideshow_interval_secs = defaults.slideshow_interval_secs;
    app.st.config.confirm_delete = defaults.confirm_delete;
    app.st.config.wheel_mode = defaults.wheel_mode;
    app.st.config.esc_home_behavior = defaults.esc_home_behavior;
    app.st.config.open_in_new_window = defaults.open_in_new_window;
    app.st.config.window_on_top = defaults.window_on_top;
    app.set_window_on_top(ctx, defaults.window_on_top);
    app.st.config.reduce_motion = None;
    let rm = !kakaview_core::window_shell::client_animations_enabled();
    app.st.reduce_motion = rm;
    theme::set_reduce_motion(rm);
    app.st.config.pdf_render_annotations = defaults.pdf_render_annotations;
    app.st.config.auto_check_update = defaults.auto_check_update;
    crate::config::set_pdf_render_annotations(defaults.pdf_render_annotations);
    theme::set_active_theme(defaults.ui_theme);
    theme::apply_visuals(ctx, defaults.ui_theme);
    ctx.set_zoom_factor(config::clamp_ui_scale(defaults.ui_scale));
    app.st.sync_ui_state_to_config();
    app.st.save_config_async();
    app.st.toast_accent("已恢复默认设置，收藏与标签已保留");
}

fn license_file_path(file_name: &str) -> Option<std::path::PathBuf> {
    let mut candidates = Vec::new();
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        candidates.push(dir.join(file_name));
        candidates.push(dir.join("assets").join(file_name));
    }
    candidates.push(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(file_name));
    candidates.into_iter().find(|p| p.is_file())
}

fn read_license_text(file_name: &str) -> String {
    match license_file_path(file_name).and_then(|p| std::fs::read_to_string(p).ok()) {
        Some(text) => text,
        None => format!("未找到 {file_name} 文件，请查看安装目录下的许可文件。"),
    }
}

pub fn draw_about_window(app: &mut KakaViewApp, ctx: &egui::Context) {
    if !app.about_open {
        return;
    }

    const TAB_ID: &str = "kakaview-about-tab";
    let tab_idx: usize = ctx.data(|d| d.get_temp(Id::new(TAB_ID)).unwrap_or(0usize));
    let mut next_tab = tab_idx;
    let mut reveal_license = false;
    let mut reveal_notices = false;

    let screen_h = ctx.content_rect().height();
    let about_body_scrolls = screen_h < 540.0;
    let license_view_h = if about_body_scrolls {
        132.0
    } else {
        (screen_h - 384.0).clamp(144.0, 164.0)
    };

    let close = modal_chrome_with_footer(
        ctx,
        "kakaview-about-modal",
        "关于 KakaView",
        None,
        "about-close-x",
        560.0,
        480.0,
        ModalChromeOptions {
            body_scrolls: about_body_scrolls,
            footer_divider: false,
            bar_width: Some(5.0),
        },
        |ui| {
            let scroll = &mut ui.spacing_mut().scroll;
            scroll.floating = false;
            scroll.bar_width = 4.0;
            scroll.bar_inner_margin = 3.0;
            scroll.bar_outer_margin = 1.0;
            let pal = theme::active_palette();
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = theme::space::M;
                let (rect, _) = ui.allocate_exact_size(
                    vec2(theme::size::ICON_LG * 2.2, theme::size::ICON_LG * 2.2),
                    egui::Sense::hover(),
                );
                if let Some(tex) = &app.brand_tex {
                    ui.painter().image(
                        tex.id(),
                        rect,
                        egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                        Color32::WHITE,
                    );
                } else {
                    ui.painter().rect_filled(rect, theme::RADIUS_PANEL, pal.accent);
                    icons::draw(
                        ui.painter(),
                        Icon::Aperture,
                        rect.center(),
                        theme::size::ICON_LG * 1.2,
                        pal.on_accent,
                    );
                }
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = theme::space::XXS;
                    ui.label(
                        RichText::new(format!("KakaView {}", env!("CARGO_PKG_VERSION")))
                            .font(theme::font_heading())
                            .color(pal.ink),
                    );
                    ui.label(
                        RichText::new("支持 PSD/PSB/AI/PDF/EPS/SVG 与常见图片格式的 Windows 看图器")
                            .font(theme::font_body())
                            .color(pal.muted),
                    );
                });
            });

            ui.add_space(theme::space::XS);
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = theme::space::XS;
                group_desc(
                    ui,
                    &format!(
                        "版本 {} · Windows 64 位",
                        env!("CARGO_PKG_VERSION"),
                    ),
                );
                group_desc(
                    ui,
                    "第三方组件：PDFium（BSD）、Ghostscript（AGPLv3）、Noto Sans SC 与 Inter（OFL-1.1）、Lucide 图标（ISC）以及 Rust crates（MIT / Apache-2.0 等）。完整声明见安装目录 THIRD_PARTY_NOTICES.md。",
                );
            });

            ui.add_space(theme::space::XS);
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = theme::space::S;
                for (idx, label) in [(0usize, "许可说明"), (1usize, "第三方组件")] {
                    let variant = if tab_idx == idx {
                        widgets::ButtonVariant::Primary
                    } else {
                        widgets::ButtonVariant::Secondary
                    };
                    if widgets::Button::new(label)
                        .variant(variant)
                        .size(widgets::ButtonSize::Sm)
                        .show(ui, Id::new(("about-tab", idx)))
                        .clicked()
                    {
                        next_tab = idx;
                    }
                }
            });

            let (file_name, button_label, reveal_flag) = if next_tab == 0 {
                ("LICENSE", "在资源管理器中定位 LICENSE", &mut reveal_license)
            } else {
                (
                    "THIRD_PARTY_NOTICES.md",
                    "在资源管理器中定位第三方许可文件",
                    &mut reveal_notices,
                )
            };
            ui.add_space(theme::space::XS);
            if widgets::Button::new("GitHub 项目主页与问题反馈")
                .variant(widgets::ButtonVariant::Ghost)
                .icon(Icon::External)
                .size(widgets::ButtonSize::Sm)
                .show(ui, Id::new("about-open-github"))
                .clicked()
            {
                let _ = platform::open_url(kakaview_core::updater::DEFAULT_REPO_URL);
            }
            ui.add_space(theme::space::XXS);
            let content = read_license_text(file_name);
            Frame::new()
                .fill(pal.surface_muted)
                .corner_radius(theme::RADIUS_CARD)
                .inner_margin(Margin::same(theme::space::S as i8))
                .show(ui, |ui| {
                    egui::ScrollArea::vertical()
                        .id_salt(Id::new("about-license-scroll").with(next_tab))
                        .max_height(license_view_h)
                        .min_scrolled_height(license_view_h)
                        .auto_shrink([false, false])
                        .scroll_bar_visibility(
                            egui::scroll_area::ScrollBarVisibility::VisibleWhenNeeded,
                        )
                        .show(ui, |ui| {
                            ui.set_width((ui.available_width() - 2.0).max(80.0));
                            ui.add(
                                egui::Label::new(
                                    RichText::new(content)
                                        .font(theme::font_number(theme::TYPE_CAPTION))
                                        .color(pal.ink_soft),
                                )
                                .wrap(),
                            );
                        });
                });
            ui.add_space(theme::space::XS);
            if widgets::Button::new(button_label)
                .variant(widgets::ButtonVariant::Ghost)
                .icon(Icon::Folder)
                .size(widgets::ButtonSize::Sm)
                .show(ui, Id::new(("about-reveal", next_tab)))
                .clicked()
            {
                *reveal_flag = true;
            }
            ui.add_space(theme::space::XS);
        },
        |_ui| {},
    );

    if next_tab != tab_idx {
        ctx.data_mut(|d| d.insert_temp(Id::new(TAB_ID), next_tab));
    }
    if reveal_license && let Some(p) = license_file_path("LICENSE") {
        platform::reveal_in_folder(&p);
    }
    if reveal_notices && let Some(p) = license_file_path("THIRD_PARTY_NOTICES.md") {
        platform::reveal_in_folder(&p);
    }
    if close {
        app.about_open = false;
    }
}
