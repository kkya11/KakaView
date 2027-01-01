#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]

use kakaview_core::{
    ambient, assoc, config, gs_runtime, icons, platform, state, theme, widgets, window_shell,
};

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use eframe::egui::{
    self, Align, Align2, Color32, CornerRadius, CursorIcon, FontId, Frame, Id, Layout, Margin,
    Pos2, Rect, Sense, Stroke, StrokeKind, TextureHandle, Ui, Vec2, pos2, vec2,
};
use windows::Win32::Foundation::HWND;

mod qa_driver;
mod ui_chrome;
mod ui_dialogs;
mod ui_drawers;
mod ui_modals;
mod ui_settings;
mod ui_toolbar;

use qa_driver::{QaDriver, qa_dir};

use crate::config::CanvasBg;
use crate::icons::Icon;
use crate::state::{
    PngExportPercent, PngExportSizeMode, ViewerState, normalize_path,
};
use crate::theme::*;
use crate::widgets::{icon_button, menu_item, tooltip};

/// 磁盘探测缓存（文件大小 / 修改时间 / recents 存在性）的过期时间：
/// 拖动窗口时每帧都要重画，2s 足够新鲜，又把系统调用压到每秒不到一次。
const DISK_CACHE_TTL: Duration = Duration::from_secs(2);
/// EXIF 还没读出来时的轮询间隔（后台线程读完即可在下一帧显示）。
const EXIF_POLL_INTERVAL: Duration = Duration::from_millis(150);

struct KakaViewApp {
    st: ViewerState,
    hwnd: Option<HWND>,
    ambient: ambient::AmbientBg,
    brand_tex: Option<TextureHandle>,
    fullscreen: bool,
    maximized: bool,
    last_canvas_rect: Rect,
    fit_factor: f32,
    drop_active: bool,
    ipc_rx: std::sync::mpsc::Receiver<Vec<PathBuf>>,
    assoc_open: bool,
    settings_open: bool,
    about_open: bool,
    assoc_confirm_unreg: bool,
    raw_press_pos: Option<Pos2>,
    pan_last_pos: Option<Pos2>,
    /// 工具栏最近一次交互/靠近底部的时刻（用于闲置自动收回）
    toolbar_active_until: f64,
    /// 工具栏指针进入（保证鼠标移到浮层上时不会收起来）
    toolbar_hovered_last: bool,
    /// OLE 拖拽完成后，等待下一次真实指针移动再允许工具栏自动唤出。
    toolbar_wait_for_pointer_move: bool,
    toolbar_wait_pointer_pos: Option<Pos2>,
    toolbar_last_path: Option<PathBuf>,
    /// 右键按压跟踪（右键拖动平移时不弹菜单）
    rbtn_press_pos: Option<Pos2>,
    rbtn_press_window_pos: Option<Pos2>,
    rbtn_moved: bool,
    rbtn_max_dist: f32,
    canvas_ctx_menu_open: bool,
    ctx_menu_pos: Pos2,
    thumb_scroll_x: f32,
    /// 当前文件的磁盘元数据缓存 (path, 大小, 修改时间字符串, 刷新时刻)。
    /// 信息面板与顶栏每帧都要显示这两个值，按 path 缓存 + 过期复查，避免每帧 2 次 metadata 系统调用。
    cached_file_meta: Option<(PathBuf, u64, String, Instant)>,
    /// 信息面板 EXIF 卡缓存 (path, 结果, 上次查询时刻)。`cached_exif` 每次查询都会
    /// `fs::metadata` 拼缓存 key（exif_meta.rs::cache_key），不能每帧调。
    cached_exif: Option<(PathBuf, Option<kakaview_core::exif_meta::ExifInfo>, Instant)>,
    /// 首页「最近打开」探测缓存 (recents 快照, [(存在的文件, 大小)], 刷新时刻)：
    /// recents 内容不变时不再每帧 is_file() / metadata()。
    recents_probe: Option<(Vec<String>, Vec<(PathBuf, Option<u64>)>, Instant)>,
    tag_edit_path: Option<PathBuf>,
    tag_edit_text: String,
    last_time_s: f64,
    clean_mode: bool,
    isolated: bool,
    last_saved_rect: Option<(f32, f32, f32, f32, bool)>,
    last_saved_at: Instant,
    space_press_start: Option<std::time::Instant>,
    last_wheel_nav: Option<Instant>,
    space_used_for_pan: bool,
    pub window_on_top: bool,
    last_window_title: String,
    applied_window_on_top: bool,
    last_fullscreen_for_level: bool,
    ui_frames_drawn: u64,
    pending_dblclick: Option<(Pos2, Instant)>,
    loading_press_track: Option<(Pos2, Instant)>,
    last_pointer_move_time: Instant,
    cursor_hidden_by_app: bool,
    update: kakaview_core::updater::UpdateUi,
    update_notified: bool,
    gs_install_pending: bool,
    gs_install_seen_progress: bool,
    qa: Option<QaDriver>,
}

impl KakaViewApp {
    fn new(
        cc: &eframe::CreationContext<'_>,
        initial_args: Vec<PathBuf>,
        demo: bool,
        app_config: config::AppConfig,
    ) -> Self {
        // 保持 egui 背景层透明，避免覆盖自绘毛玻璃纹理和画布底色。
        for th in [egui::Theme::Light, egui::Theme::Dark] {
            cc.egui_ctx.style_mut_of(th, |s| {
                s.visuals.panel_fill = Color32::TRANSPARENT;
            });
        }
        install_fonts(&cc.egui_ctx);
        let hwnd = window_shell::from_cc(cc);
        let brand_tex = load_brand_texture(&cc.egui_ctx);
        // 启动时绝不自动注册文件格式关联或缩略图处理器，尊重用户在设置里的勾选；
        // 仅在用户开启了「自动右键菜单」且缺失时于后台补齐一级右键菜单。
        let isolated = config::is_isolated_mode();
        let mut st = ViewerState::new(app_config);
        let needs_context_menu = !isolated
            && st.config.auto_context_menu
            && !assoc::is_context_menu_registered();
        if needs_context_menu {
            let _ = std::thread::Builder::new()
                .name("kakaview-context-menu".into())
                .spawn(|| {
                    let _ = assoc::register_context_menu();
                });
        }

        st.reduce_motion = st
            .config
            .reduce_motion
            .unwrap_or(!window_shell::client_animations_enabled());
        config::set_pdf_render_annotations(st.config.pdf_render_annotations);
        theme::set_reduce_motion(st.reduce_motion);
        // 应用持久化的 UI 外壳主题。画布背景仍由 CanvasBg 独立控制。
        theme::set_active_theme(st.config.ui_theme);
        theme::apply_visuals(&cc.egui_ctx, st.config.ui_theme);
        if let Some(h) = hwnd {
            window_shell::set_immersive_dark(h, theme::is_dark());
        }
        cc.egui_ctx.set_zoom_factor(config::clamp_ui_scale(st.config.ui_scale));
        if !isolated {
            restore_window_geometry(hwnd, &st.config, cc.egui_ctx.pixels_per_point());
        }
        st.pool.set_repaint_context(cc.egui_ctx.clone());
        kakaview_core::exif_meta::set_repaint_context(cc.egui_ctx.clone());
        if demo {
            st.open_samples();
        } else if !initial_args.is_empty() {
            st.open_external_paths(initial_args);
        }
        let init_window_on_top = st.config.window_on_top;
        let update_feed = kakaview_core::updater::configured_feed(&st.config.update_feed_url);
        let mut update = kakaview_core::updater::UpdateUi::new();
        if !isolated && st.config.auto_check_update {
            update.start_check(update_feed);
        }
        Self {
            st,
            hwnd,
            ambient: ambient::AmbientBg::new(),
            brand_tex,
            fullscreen: false,
            maximized: false,
            last_canvas_rect: Rect::from_min_size(pos2(0.0, 62.0), vec2(1200.0, 700.0)),
            fit_factor: 1.0,
            drop_active: false,
            ipc_rx: kakaview_core::single_instance::start_server(cc.egui_ctx.clone()),
            assoc_open: false,
            settings_open: false,
            about_open: false,
            assoc_confirm_unreg: false,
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
            isolated,
            last_saved_rect: None,
            last_saved_at: Instant::now(),
            space_press_start: None,
            last_wheel_nav: None,
            space_used_for_pan: false,
            window_on_top: init_window_on_top,
            last_window_title: String::new(),
            applied_window_on_top: !init_window_on_top,
            last_fullscreen_for_level: false,
            ui_frames_drawn: 0,
            pending_dblclick: None,
            loading_press_track: None,
            last_pointer_move_time: Instant::now(),
            cursor_hidden_by_app: false,
            update,
            update_notified: false,
            gs_install_pending: false,
            gs_install_seen_progress: false,
            qa: if qa_dir().is_some() {
                std::thread::Builder::new()
                    .name("kakaview-qa-waker".into())
                    .spawn(|| loop {
                        std::thread::sleep(Duration::from_millis(50));
                        window_shell::wake_repaint();
                    })
                    .ok();
                Some(QaDriver::new())
            } else {
                None
            },
        }
    }

    fn set_window_on_top(&mut self, ctx: &egui::Context, on: bool) {
        self.window_on_top = on;
        self.applied_window_on_top = on;
        self.st.config.window_on_top = on;
        if !self.isolated {
            self.st.save_config_async();
        }
        self.last_fullscreen_for_level = ctx.input(|i| i.viewport().fullscreen.unwrap_or(false));
        ctx.send_viewport_cmd(egui::ViewportCommand::WindowLevel(if on {
            egui::WindowLevel::AlwaysOnTop
        } else {
            egui::WindowLevel::Normal
        }));
        ctx.request_repaint();
    }

    fn update_window_title(&mut self, ctx: &egui::Context) {
        let title = if let Some(path) = self.st.current_path() {
            let name = path.file_name().unwrap_or_default().to_string_lossy();
            let idx = self.st.current_idx.unwrap_or(0) + 1;
            let total = self.st.files.len();
            format!("{name}  [{idx}/{total}] - KakaView")
        } else {
            "KakaView".to_string()
        };
        if title != self.last_window_title {
            ctx.send_viewport_cmd(egui::ViewportCommand::Title(title.clone()));
            self.last_window_title = title;
        }
    }

    fn sync_window_state(&mut self, ctx: &egui::Context) {
        if self.isolated {
            return;
        }
        if self.last_saved_at.elapsed() < Duration::from_secs(2) {
            return;
        }
        self.last_saved_at = Instant::now();
        let maximized = ctx.input(|i| i.viewport().maximized.unwrap_or(false));
        let fullscreen = ctx.input(|i| i.viewport().fullscreen.unwrap_or(false));
        if fullscreen || self.st.show_help || self.assoc_open {
            return;
        }
        let ppp = ctx.pixels_per_point();
        let rect = self
            .hwnd
            .and_then(window_shell::window_rect_physical)
            .map(|(x, y, w, h)| {
                (x as f32 / ppp, y as f32 / ppp, w as f32 / ppp, h as f32 / ppp)
            });
        let Some((x, y, w, h)) = rect else { return };
        if w < 400.0 || h < 300.0 {
            return;
        }
        let snap = (x, y, w, h, maximized);
        if self.last_saved_rect == Some(snap) {
            return;
        }
        self.last_saved_rect = Some(snap);
        self.st.config.window_x = Some(x);
        self.st.config.window_y = Some(y);
        self.st.config.window_w = Some(w);
        self.st.config.window_h = Some(h);
        self.st.config.window_maximized = maximized;
        self.st.save_config_async();
    }

    /// 当前文件的大小与修改时间（本地时间字符串）。
    /// 按 path 缓存，`DISK_CACHE_TTL` 内直接返回，不再查磁盘。
    fn file_meta(&mut self, path: &Path) -> (u64, String) {
        let stale = self
            .cached_file_meta
            .as_ref()
            .map(|(p, _, _, at)| p != path || at.elapsed() > DISK_CACHE_TTL)
            .unwrap_or(true);
        if stale {
            let size = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
            let mtime = platform::format_modified_local(path).unwrap_or_else(|| "-".into());
            self.cached_file_meta = Some((path.to_path_buf(), size, mtime, Instant::now()));
        }
        let (_, size, mtime, _) = self
            .cached_file_meta
            .as_ref()
            .expect("file meta just cached");
        (*size, mtime.clone())
    }

    /// EXIF 信息（后台线程异步读取）。`cached_exif` 每次查询都要 `fs::metadata` 拼缓存 key，
    /// 所以按 path 缓存：还没结果时每 `EXIF_POLL_INTERVAL` 查一次，有结果后按 `DISK_CACHE_TTL` 复查。
    fn exif_for(&mut self, path: &Path) -> Option<kakaview_core::exif_meta::ExifInfo> {
        let due = self
            .cached_exif
            .as_ref()
            .map(|(p, v, at)| {
                let ttl = if v.is_some() {
                    DISK_CACHE_TTL
                } else {
                    EXIF_POLL_INTERVAL
                };
                p != path || at.elapsed() > ttl
            })
            .unwrap_or(true);
        if due {
            let exif = kakaview_core::exif_meta::cached_exif(path);
            self.cached_exif = Some((path.to_path_buf(), exif, Instant::now()));
        }
        self.cached_exif.as_ref().and_then(|(_, v, _)| v.clone())
    }

    /// 切换浅色 / 深色主题。全局主题立即切到目标值（egui 原生控件、菜单、面板跟着切），
    /// 顶栏与画布的底色 / 文字 / 描边 / 投影则由 `Self::xfade_palette` 在 0.18s
    /// （`theme::Motion::Base`）内从旧调色板插值到新调色板，所以看上去是渐变而不是瞬切。
    fn toggle_ui_theme(&mut self, ctx: &egui::Context) {
        self.st.config.ui_theme = match self.st.config.ui_theme {
            config::UiTheme::Light => config::UiTheme::Dark,
            config::UiTheme::Dark => config::UiTheme::Light,
        };
        theme::set_active_theme(self.st.config.ui_theme);
        theme::apply_visuals(ctx, self.st.config.ui_theme);
        ctx.set_theme(match self.st.config.ui_theme {
            config::UiTheme::Dark => egui::ThemePreference::Dark,
            config::UiTheme::Light => egui::ThemePreference::Light,
        });
        if let Some(hwnd) = self.hwnd {
            window_shell::set_immersive_dark(hwnd, theme::is_dark());
        }
        self.st.save_config_async();
    }

    fn toggle_maximize(&mut self, ctx: &egui::Context) {
        self.maximized = !self.maximized;
        ctx.send_viewport_cmd(egui::ViewportCommand::Maximized(self.maximized));
    }

    /// 指针是否落在实际可见的 UI 外壳（顶栏控件、文件胶囊、底部工具栏、左右抽屉）内。
    /// 各矩形由对应绘制函数按真实绘制区域写入 `ctx.data`，不存在时视为未遮挡。
    fn handle_right_mouse(&mut self, ui: &mut Ui, rect: Rect) {
        // ctx.input 持有 Context 写锁：闭包内若再调 ctx.data / ctx.memory 等会自死锁，
        // 所以只把原始事件与指针状态取出来，判断逻辑放到锁外。
        let (r_press_ev, r_release_ev, r_secondary_down, r_interact_pos) = ui.input(|i| {
            let mut press_pos = None;
            let mut release_pos = None;
            for ev in &i.events {
                if let egui::Event::PointerButton {
                    button: egui::PointerButton::Secondary,
                    pressed,
                    pos,
                    ..
                } = ev
                {
                    if *pressed {
                        press_pos = Some(*pos);
                    } else {
                        release_pos = Some(*pos);
                    }
                }
            }
            (
                press_pos,
                release_pos,
                i.pointer.button_down(egui::PointerButton::Secondary),
                i.pointer.interact_pos(),
            )
        });
        let r_up_ev = r_release_ev.is_some();
        let mut r_drag_ev = false;
        if let Some(pos) = r_press_ev {
            let over_chrome = self.point_over_ui_chrome(ui.ctx(), pos)
                || self.point_over_legacy_toolbar_zone(pos, rect);
            self.rbtn_press_pos = if over_chrome { None } else { Some(pos) };
            self.rbtn_press_window_pos = self.map_canvas_to_window(pos);
            self.rbtn_moved = false;
            self.rbtn_max_dist = 0.0;
        }
        if let Some(pos) = r_release_ev {
            if let Some(o) = self.rbtn_press_pos {
                self.rbtn_max_dist = self.rbtn_max_dist.max((pos - o).length());
            }
        }
        if r_secondary_down {
            if let (Some(o), Some(cur)) = (self.rbtn_press_pos, r_interact_pos) {
                let dist = (cur - o).length();
                self.rbtn_max_dist = self.rbtn_max_dist.max(dist);
                if dist > 6.0 {
                    r_drag_ev = true;
                }
            }
        }
        if r_secondary_down || self.rbtn_press_pos.is_some() {
            if r_drag_ev {
                self.rbtn_moved = true;
            }
            self.st.lift_active = false;
        }
        if r_drag_ev
            && r_secondary_down
            && self.rbtn_press_pos.is_some()
            && !self.modal_open()
        {
            let d = ui.input(|i| i.pointer.delta());
            if d.length_sq() > 0.0 {
                self.st.pan_by_delta(d);
                self.st.panning_active = true;
                ui.ctx().set_cursor_icon(CursorIcon::Grabbing);
            }
        }
        if r_up_ev {
            let origin = self.rbtn_press_pos.take();
            let was_moved = self.rbtn_moved || self.rbtn_max_dist >= 6.0;
            self.rbtn_moved = false;
            self.rbtn_max_dist = 0.0;
            self.st.panning_active = false;
            if !was_moved {
                let release_win = self.map_canvas_to_window(ui.input(|i| {
                    i.pointer
                        .interact_pos()
                        .unwrap_or_else(|| origin.unwrap_or(rect.center()))
                }));
                if let Some(p) = origin {
                    if let Some(pw) = self.rbtn_press_window_pos {
                        if let Some(rw) = release_win {
                            let near_toolbar = toolbar_bar_near_point(self, p, rect)
                                || self.point_over_legacy_toolbar_zone(p, rect);
                            let over_ui_chrome = self.point_over_ui_chrome(ui.ctx(), p);
                            let over_drawer = ui.ctx().data(|d| {
                                d.get_temp::<Vec<egui::Rect>>(Id::new("kv-drawer-rects"))
                                    .unwrap_or_default()
                                    .iter()
                                    .any(|r| r.expand(2.0).contains(p))
                            });
                            let over_overlay = ui
                                .ctx()
                                .layer_id_at(p)
                                .is_some_and(|l| l != ui.layer_id());
                            if rect.contains(p)
                                && !near_toolbar
                                && !over_ui_chrome
                                && !over_drawer
                                && !over_overlay
                                && (rw - pw).length() < 6.0
                                && !self.st.suppress_drag_until_release
                                && !self.modal_open()
                            {
                                self.canvas_ctx_menu_open = true;
                                self.ctx_menu_pos = p;
                            }
                        }
                    }
                }
            }
        }
    }

    fn point_over_ui_chrome(&self, ctx: &egui::Context, p: Pos2) -> bool {
        const RECT_KEYS: [&str; 5] = [
            "kv-toolbar-rect",
            "kv-topbar-controls-rect",
            "kv-file-pill-rect",
            "kv-drawer-left-rect",
            "kv-drawer-right-rect",
        ];
        ctx.data(|d| {
            RECT_KEYS.iter().any(|key| {
                let id = Id::new(*key);
                let direct = d
                    .get_temp::<Rect>(id)
                    .or_else(|| d.get_temp::<Option<Rect>>(id).flatten());
                direct.is_some_and(|r| r.expand(1.0).contains(p))
            })
        })
    }

    /// 仅用于右键菜单：沿用原有顶栏/底部工具栏可见性规则（工具栏尚未写入新矩形时兜底）。
    fn point_over_legacy_toolbar_zone(&self, pos: Pos2, rect: Rect) -> bool {
        let toolbar_shown = self.st.toolbar_pinned
            || (self.toolbar_active_until > 0.0 && self.last_time_s < self.toolbar_active_until);
        let in_bottom_band = toolbar_shown
            && pos.y > rect.max.y - 80.0
            && (pos.x - rect.center().x).abs() < 310.0;
        let top_guard = if self.fullscreen { 0.0 } else { top_overlay_top(false) };
        in_bottom_band || (!self.fullscreen && pos.y < top_guard)
    }

    /// 主题切换的 0.18s 过渡：把"当前是不是深色"当作布尔量做一次 `anim_bool`，
    /// 用返回的 0..1 在浅色 / 深色两套调色板之间插值（0 = 浅色，1 = 深色）。
    /// 首帧与"减弱动态效果"下直接取目标值。返回插值后的调色板与 dark_t。
    fn xfade_palette(ctx: &egui::Context) -> (theme::Palette, f32) {
        let dark_t = theme::anim_bool(
            ctx,
            Id::new("ui-theme-xfade"),
            theme::is_dark(),
            theme::Motion::Base,
        );
        let light = theme::palette(config::UiTheme::Light);
        if dark_t <= 0.0 {
            return (light, 0.0);
        }
        let dark = theme::palette(config::UiTheme::Dark);
        if dark_t >= 1.0 {
            return (dark, 1.0);
        }
        (Self::lerp_palette(&light, &dark, dark_t), dark_t)
    }

    /// 预乘 RGBA 线性插值。
    fn lerp_color(a: Color32, b: Color32, t: f32) -> Color32 {
        let mix = |x: u8, y: u8| {
            (x as f32 + (y as f32 - x as f32) * t)
                .round()
                .clamp(0.0, 255.0) as u8
        };
        Color32::from_rgba_premultiplied(
            mix(a.r(), b.r()),
            mix(a.g(), b.g()),
            mix(a.b(), b.b()),
            mix(a.a(), b.a()),
        )
    }

    /// 调色板插值。只列本区域用到的字段，其余字段取目标调色板 `b` 的值
    /// （`theme::Palette` 以后新增字段时这里不用改也能编译）。
    fn lerp_palette(a: &theme::Palette, b: &theme::Palette, t: f32) -> theme::Palette {
        let c = |x: Color32, y: Color32| Self::lerp_color(x, y, t);
        let shadow = |x: egui::Shadow, y: egui::Shadow| egui::Shadow {
            offset: [
                (x.offset[0] as f32 + (y.offset[0] as f32 - x.offset[0] as f32) * t).round() as i8,
                (x.offset[1] as f32 + (y.offset[1] as f32 - x.offset[1] as f32) * t).round() as i8,
            ],
            blur: (x.blur as f32 + (y.blur as f32 - x.blur as f32) * t).round() as u8,
            spread: (x.spread as f32 + (y.spread as f32 - x.spread as f32) * t).round() as u8,
            color: c(x.color, y.color),
        };
        theme::Palette {
            ink: c(a.ink, b.ink),
            ink_soft: c(a.ink_soft, b.ink_soft),
            muted: c(a.muted, b.muted),
            accent: c(a.accent, b.accent),
            accent_soft: c(a.accent_soft, b.accent_soft),
            accent_text: c(a.accent_text, b.accent_text),
            canvas: c(a.canvas, b.canvas),
            header: c(a.header, b.header),
            surface: c(a.surface, b.surface),
            surface_hover: c(a.surface_hover, b.surface_hover),
            surface_active: c(a.surface_active, b.surface_active),
            border: c(a.border, b.border),
            border_strong: c(a.border_strong, b.border_strong),
            shadow_panel: shadow(a.shadow_panel, b.shadow_panel),
            danger: c(a.danger, b.danger),
            focus: c(a.focus, b.focus),
            scrim: c(a.scrim, b.scrim),
            highlight: c(a.highlight, b.highlight),
            on_accent: c(a.on_accent, b.on_accent),
            ..*b
        }
    }

    fn draw_canvas(&mut self, ui: &mut Ui, rect: Rect) {
        self.last_canvas_rect = rect;
        // 画布底色直接铺满到底部，不在底部留出未绘制的“白边”
        let bg_paint_rect = if self.fullscreen {
            rect
        } else {
            Rect::from_min_max(
                pos2(rect.min.x, rect.min.y),
                pos2(rect.max.x, ui.max_rect().max.y),
            )
        };
        let painter = ui.painter_at(bg_paint_rect);
        // 主题切换 0.18s 过渡：纯色画布的底色在浅色（纯白）与深色（palette.canvas）之间插值
        let (palette, dark_t) = Self::xfade_palette(ui.ctx());
        let solid_canvas_fill = Self::lerp_color(
            Color32::WHITE,
            theme::palette(config::UiTheme::Dark).canvas,
            dark_t,
        );

        match self.st.canvas_bg {
            CanvasBg::Glass | CanvasBg::Ambient => {}
            CanvasBg::White => {
                painter.rect_filled(bg_paint_rect, 0.0, solid_canvas_fill);
            }
            CanvasBg::Checkerboard => {
                crate::theme::draw_checkerboard(&painter, bg_paint_rect, 18.0);
            }
        }

        if !self.st.has_files() {
            self.st.toolbar_reserve = 0.0;
            self.st.bottom_reserve = 0.0;
            self.draw_welcome(ui, rect);
            return;
        }

        self.st.update_gif(ui.ctx());
        let dt = ui.ctx().input(|i| i.stable_dt).min(0.05);

        self.st.toolbar_reserve = 0.0;
        self.st.bottom_reserve = 0.0;

        // 画布交互区域排除底部工具栏带（工具栏显示时），保证工具栏点击不被画布抢走
        let (win_bot_y, _) = (ui.max_rect().max.y, ui.max_rect().min.y);
        let lift_reserve = self.st.bottom_reserve.min(166.0);
        let bar_band_from_bottom = if self.st.toolbar_pinned
            || (self.toolbar_active_until > 0.0 && self.last_time_s < self.toolbar_active_until)
        {
            lift_reserve + 62.0
        } else {
            0.0
        };
        let bottom_exclude = bar_band_from_bottom.max(self.st.bottom_reserve);
        let canvas_hit_rect = Rect::from_min_max(
            rect.min,
            pos2(
                rect.max.x,
                (win_bot_y - bottom_exclude).max(rect.min.y + 80.0),
            ),
        );
        let canvas_resp = ui.interact(
            canvas_hit_rect,
            Id::new("canvas-area"),
            Sense::click_and_drag(),
        );

        // 无边框窗口在图片外的留白区域也可以直接拖动。图片本身继续保留
        // 原有的拎图 / 平移手势，只有按下点不在图片上时才交给窗口移动。
        // 平移优先模式下，图片区域继续平移，图片外留白用于拖动窗口。
        let blank_window_drag = self.st.fit_mode
            && (self.st.view.is_some() || self.st.engine.is_ready_or_active())
            && canvas_resp.drag_started()
            && ui.input(|i| i.pointer.interact_pos()).is_some_and(|pos| {
                canvas_hit_rect.contains(pos)
                    && !self.st.image_contains(pos)
                    && ui.ctx().layer_id_at(pos) == Some(ui.layer_id())
            });
        if blank_window_drag && !self.modal_open() && !egui::Popup::is_any_open(ui.ctx()) {
            // A blank-area drag belongs to the native window. Clear the canvas
            // gesture latch so pan/lift handling cannot compete with it.
            self.st.press_started = None;
            self.st.panning_active = false;
            self.st.gesture_latched_pan = false;
            self.st.gesture_latched_lift = false;
            ui.ctx().send_viewport_cmd(egui::ViewportCommand::StartDrag);
        }

        // 右键平移 / 短按右键菜单：直接用本帧原始 PointerButton 事件判定，空闲低帧率下短按也不会漏
        let lbtn_phys_down = windows_lbutton_down();
        let primary_down = ui.input(|i| i.pointer.primary_down());
        let middle_down = ui.input(|i| i.pointer.button_down(egui::PointerButton::Middle));
        self.handle_right_mouse(ui, rect);

        // 右键菜单（仅短按右键弹出，右键拖动平移不弹）
        widgets::mark_ctx_menu_open(ui.ctx(), self.canvas_ctx_menu_open);
        let menu_pos = self.ctx_menu_pos;
        let mut open_flag = self.canvas_ctx_menu_open;
        let menu_path = self.st.current_path().map(|p| p.to_path_buf());
        egui::Popup::new(
            Id::new("canvas-ctx-menu"),
            ui.ctx().clone(),
            egui::PopupAnchor::Position(menu_pos),
            ui.layer_id(),
        )
        .kind(egui::PopupKind::Menu)
        .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
        .align(egui::RectAlign::BOTTOM_START)
        .align_alternatives(&[
            egui::RectAlign::TOP_START,
            egui::RectAlign::BOTTOM_END,
            egui::RectAlign::TOP_END,
        ])
        .open_bool(&mut open_flag)
        .frame(menu_frame())
        .show(|ui| {
            let screen = ui.ctx().content_rect();
            let below_space = (screen.max.y - menu_pos.y - 16.0).max(120.0);
            let above_space = (menu_pos.y - screen.min.y - 16.0).max(120.0);
            let avail_h = below_space
                .max(above_space)
                .min((screen.height() - 64.0).max(180.0))
                .max(180.0);
            ui.set_width(248.0);
            ui.scope(|ui| {
                ui.spacing_mut().scroll.floating = false;
                ui.spacing_mut().scroll.bar_width = 5.0;
                ui.spacing_mut().scroll.bar_inner_margin = 4.0;
                ui.spacing_mut().scroll.bar_outer_margin = 2.0;
                egui::ScrollArea::vertical()
                    .max_height(avail_h)
                    .auto_shrink([true, true])
                    .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::VisibleWhenNeeded)
                    .show(ui, |ui| {
                        let w = (ui.available_width() - 6.0).max(180.0);
                        ui.set_width(w);
                        self.build_context_menu(ui, menu_path.as_deref(), true);
                        ui.add_space(4.0);
                    });
            });
        });
        self.canvas_ctx_menu_open = open_flag;
        widgets::mark_ctx_menu_open(ui.ctx(), self.canvas_ctx_menu_open);

        // 悬停热区：指针在画布上（排除工具栏、顶栏胶囊和两侧抽屉覆盖区域）
        let pointer_pos = ui.input(|i| i.pointer.hover_pos());
        let ui_panels_block_wheel = {
            let drawers_active = !self.clean_mode && !self.fullscreen && self.st.has_files();
            let over_drawer_rect = drawers_active && pointer_pos.is_some_and(|p| {
                ui.ctx().data(|d| {
                    ["kv-drawer-left-rect", "kv-drawer-right-rect"].iter().any(|key| {
                        let id = Id::new(*key);
                        d.get_temp::<Option<Rect>>(id)
                            .flatten()
                            .or_else(|| d.get_temp::<Rect>(id))
                            .is_some_and(|r| r.contains(p))
                    })
                })
            });
            // 顶栏控件/胶囊与底部工具栏（含淡出动画期间）存在时同样遮挡画布滚轮。
            let over_chrome = pointer_pos.is_some_and(|p| self.point_over_ui_chrome(ui.ctx(), p));
            over_drawer_rect
                || over_chrome
                || self.canvas_ctx_menu_open
                || egui::Popup::is_any_open(ui.ctx())
                || widgets::menu_keyboard_active(ui.ctx())
        };
        let over_canvas = pointer_pos
            .map(|p| {
                canvas_hit_rect.contains(p)
                    && !ui_panels_block_wheel
                    && ui.ctx().layer_id_at(p) == Some(ui.layer_id())
            })
            .unwrap_or(false);

        // 滚轮缩放：直接消费原始 Event::MouseWheel（绕开 egui 自带的 ~200ms 平滑滤波），当帧即时缩放！
        if over_canvas && !self.st.suppress_drag_until_release && !self.modal_open() {
            let (wheel_sum, wheel_is_line, ctrl_held) = ui.ctx().input(|i| {
                let mut sum = 0.0f32;
                let mut is_line = false;
                let mut ctrl_seen = false;
                for ev in &i.events {
                    if let egui::Event::MouseWheel {
                        unit,
                        delta,
                        phase,
                        modifiers,
                    } = ev
                    {
                        if *phase != egui::TouchPhase::Move {
                            continue;
                        }
                        if modifiers.ctrl || i.modifiers.ctrl {
                            ctrl_seen = true;
                        }
                        let v = match unit {
                            egui::MouseWheelUnit::Line => delta.y,
                            egui::MouseWheelUnit::Page => delta.y * 3.0,
                            egui::MouseWheelUnit::Point => delta.y / 100.0,
                        };
                        sum += v;
                        if *unit != egui::MouseWheelUnit::Point {
                            is_line = true;
                        }
                    }
                }
                (sum, is_line, ctrl_seen || i.modifiers.ctrl)
            });
            let navigate_wheel = matches!(
                self.st.config.wheel_mode,
                config::WheelMode::Navigate
            ) && !ctrl_held;
            if wheel_sum.abs() > 0.0 {
                if navigate_wheel {
                    let cooldown_ok = self
                        .last_wheel_nav
                        .is_none_or(|t| t.elapsed() >= Duration::from_millis(140));
                    if cooldown_ok {
                        self.last_wheel_nav = Some(Instant::now());
                        if wheel_sum < 0.0 {
                            self.st.next();
                        } else {
                            self.st.prev();
                        }
                    }
                    ui.ctx().input_mut(|i| {
                        i.smooth_scroll_delta = Vec2::ZERO;
                    });
                } else {
                    // 步进指数缩放：Line 与折算成 3 行的 Page 已统一为行步长；Point（触控板）再放大步长。
                    let steps = if wheel_is_line {
                        wheel_sum
                    } else {
                        wheel_sum * 3.0
                    };
                    let steps_clamped = steps.clamp(-6.0, 6.0);
                    let factor = 1.14f32.powf(steps_clamped);
                    let cursor_rel = pointer_pos.map(|p| p - self.st.canvas_origin(rect));
                    self.st.zoom_by(factor, cursor_rel);
                    // 阻止 scroll_area 等消费平滑增量
                    ui.ctx().input_mut(|i| {
                        i.smooth_scroll_delta = Vec2::ZERO;
                    });
                }
            }
            // 触控板捏合缩放（Event::Zoom）
            let zoom_delta = ui.ctx().input(|i| {
                let mut z = 1.0f32;
                for ev in &i.events {
                    if let egui::Event::Zoom(f) = ev {
                        z *= *f;
                    }
                }
                z
            });
            if (zoom_delta - 1.0).abs() > 1e-4 {
                let cursor_rel = pointer_pos.map(|p| p - self.st.canvas_origin(rect));
                self.st.zoom_by(zoom_delta, cursor_rel);
            }
        }

        // 双击：适应窗口 <-> 100%
        // 只在“本次按压真的把图拎起来 / 拖出去了”时才拦截双击：
        //   - lift_active：平移优先模式下按住 >= HOLD_TO_LIFT 真的拎起
        //   - suppress_drag_until_release / post_ole_release_pending：已经拖出（OLE 拖放），
        //     raw_input_hook 合成的松开事件不能当双击
        // 不能用 gesture_latched_lift 当门控：egui 的 double_clicked() 只在“第二次松开”
        // 那一帧为 true，而默认（拎图优先）模式下它在按下的第一帧就被置位，且要到本段
        // 之后的复位块（`!lbtn_phys_down`）才清掉，于是双击 100% 被吃掉。
        let lift_gesture_fired = self.st.lift_active
            || self.st.suppress_drag_until_release
            || self.st.post_ole_release_pending;
        if canvas_resp.double_clicked()
            && !lift_gesture_fired
            && !self.modal_open()
            && self.st.error.is_none()
            && canvas_resp
                .interact_pointer_pos()
                .or_else(|| ui.input(|i| i.pointer.interact_pos()))
                .is_none_or(|p| !self.point_over_ui_chrome(ui.ctx(), p))
        {
            self.pending_dblclick = None;
            let ppp = ui.ctx().pixels_per_point().max(0.5);
            let already_1to1 = !self.st.fit_mode && (self.st.zoom * ppp - 1.0).abs() < 0.02;
            if already_1to1 {
                self.st.fit_to_window();
            } else if let Some(pos) = canvas_resp
                .interact_pointer_pos()
                .or_else(|| ui.input(|i| i.pointer.interact_pos()))
            {
                self.st.actual_size_at(pos, rect);
            } else {
                self.st.actual_size();
            }
        }

        // 启动首帧尚未绘制或大图仍在解码时的双击：在 logic() 中先记下，等画布能显示图片后立即兑现。
        let pending_dbl_pos = self.pending_dblclick.and_then(|(p, t)| {
            if t.elapsed() < Duration::from_millis(1800) {
                Some(p)
            } else {
                None
            }
        });
        if let Some(pos) = pending_dbl_pos {
            let in_hit = canvas_hit_rect.contains(pos);
            let top_guard = top_overlay_top(self.fullscreen) + 36.0;
            let not_top_bar = pos.y >= top_guard;
            let over_chrome = self.point_over_ui_chrome(ui.ctx(), pos);
            let on_canvas_layer = ui.ctx().layer_id_at(pos).is_some_and(|l| l == ui.layer_id())
                || (self.st.view.is_none() && in_hit && not_top_bar);
            let ready_to_zoom =
                self.st.view.is_some() || self.st.engine.fit_texture().is_some();
            if self.st.error.is_some() {
                self.pending_dblclick = None;
            } else if !in_hit
                || !not_top_bar
                || over_chrome
                || self.modal_open()
                || widgets::menu_keyboard_active(ui.ctx())
            {
                self.pending_dblclick = None;
            } else if on_canvas_layer && ready_to_zoom {
                self.pending_dblclick = None;
                let ppp = ui.ctx().pixels_per_point().max(0.5);
                let already_1to1 = !self.st.fit_mode && (self.st.zoom * ppp - 1.0).abs() < 0.02;
                if already_1to1 {
                    self.st.fit_to_window();
                } else {
                    self.st.actual_size_at(pos, rect);
                }
            } else {
                ui.ctx().request_repaint_after(Duration::from_millis(16));
            }
        }

        // OLE 拖放结束后：物理左键松开即恢复输入（防止 suppress_drag_until_release 永远卡住导致鼠标失灵）
        if !lbtn_phys_down {
            if self.st.suppress_drag_until_release || self.st.post_ole_release_pending {
                self.st.suppress_drag_until_release = false;
                self.st.post_ole_release_pending = false;
                self.st.press_started = None;
                self.st.lift_active = false;
                self.st.panning_active = false;
                self.st.gesture_latched_lift = false;
                self.st.gesture_latched_pan = false;
            }
            self.raw_press_pos = None;
        }

        // 左键手势：平移与拎图互斥锁定，基于光标锚点连续位移计算，绝不依赖物理瞬时按键状态。
        if self.st.suppress_drag_until_release {
            self.st.press_started = None;
            self.pan_last_pos = None;
            self.st.lift_active = false;
            self.st.panning_active = false;
            self.st.gesture_latched_pan = false;
            self.st.gesture_latched_lift = false;
            self.st.pan_velocity = Vec2::ZERO;
        }

        let middle_panning = middle_down
            && !primary_down
            && !ui.input(|i| i.pointer.button_down(egui::PointerButton::Secondary))
            && (canvas_resp.hovered() || self.st.panning_active)
            && !self.modal_open()
            && !ui.input(|i| i.pointer.interact_pos()).is_some_and(|p| {
                !canvas_hit_rect.contains(p) || self.point_over_ui_chrome(ui.ctx(), p)
            });
        if middle_panning {
            let delta = ui.input(|i| i.pointer.delta());
            if delta.length_sq() > 0.0 {
                self.st.pan_by_delta(delta);
                self.st.panning_active = true;
                ui.ctx().set_cursor_icon(CursorIcon::Grabbing);
            }
        }

        let mut lift_hint = 0.0f32;
        if !primary_down {
            self.st.press_started = None;
            self.pan_last_pos = None;
            self.raw_press_pos = None;
            self.st.lift_active = false;
            self.st.panning_active = false;
            self.st.gesture_latched_pan = false;
            self.st.gesture_latched_lift = false;
            self.st.pan_velocity = Vec2::ZERO;
        } else if !self.st.suppress_drag_until_release {
            const HOLD_TO_LIFT_PAN_MODE: Duration = Duration::from_millis(400);
            const HOLD_TO_LIFT_LIFT_MODE: Duration = Duration::from_millis(340);
            let hold_to_lift = if self.st.move_drag_mode {
                HOLD_TO_LIFT_PAN_MODE
            } else {
                HOLD_TO_LIFT_LIFT_MODE
            };
            let space_pan = pan_modifier_active(ui);
            let force_pan = space_pan;
            let current_pos = ui.input(|i| i.pointer.interact_pos()).unwrap_or_else(|| pos2(0.0, 0.0));

            // 初始化本次按下的锚点（兼容未被 press_started 捕获的首帧）
            if self.st.press_started.is_none() {
                if let Some(pos) = ui.input(|input| {
                    input.events.iter().find_map(|event| match event {
                        egui::Event::PointerButton {
                            button: egui::PointerButton::Primary,
                            pressed: true,
                            pos,
                            ..
                        } => Some(*pos),
                        _ => None,
                    })
                }) {
                    let on_canvas = canvas_hit_rect.contains(pos)
                        && ui.ctx().layer_id_at(pos) == Some(ui.layer_id())
                        && !self.point_over_ui_chrome(ui.ctx(), pos)
                        && !self.point_over_legacy_toolbar_zone(pos, rect);
                    let allowed = !self.st.suppress_drag_until_release
                        && !self.assoc_open
                        && !self.st.show_help
                        && !self.modal_open()
                        && !self.canvas_ctx_menu_open
                        && !egui::Popup::is_any_open(ui.ctx())
                        && !widgets::menu_keyboard_active(ui.ctx());
                    if on_canvas && allowed {
                        self.st.press_started = Some((Instant::now(), pos));
                        self.pan_last_pos = Some(pos);
                        self.st.gesture_latched_pan = force_pan;
                        self.st.gesture_latched_lift = false;
                        self.st.lift_active = false;
                        self.raw_press_pos = Some(pos);
                    }
                }
            }

            if let Some((started, origin)) = self.st.press_started {
                let last_p = self.pan_last_pos.unwrap_or(origin);
                let total_dist = current_pos.distance(origin);
                let on_image = self.st.image_contains(origin);

                if !space_pan && !self.st.gesture_latched_lift && !self.st.gesture_latched_pan {
                    if self.st.move_drag_mode {
                        if total_dist > 6.0 {
                            self.st.gesture_latched_pan = true;
                        } else if started.elapsed() >= hold_to_lift && on_image {
                            self.st.gesture_latched_lift = true;
                        }
                    } else if on_image {
                        if total_dist > 6.0 {
                            self.st.gesture_latched_pan = true;
                        } else if started.elapsed() >= hold_to_lift {
                            self.st.gesture_latched_lift = true;
                        }
                    } else if total_dist > 6.0 || started.elapsed() >= hold_to_lift {
                        self.st.gesture_latched_pan = true;
                    }
                }
                if space_pan {
                    self.st.gesture_latched_pan = true;
                    self.st.gesture_latched_lift = false;
                    self.st.lift_active = false;
                }

                if self.st.gesture_latched_pan {
                    // 首次进入平移的那一帧从按下原点开始累计位移，绝不吃掉前 6px；
                    // 非首次只算自上次平移后的增量，避免跳变。
                    let delta = if self.st.panning_active {
                        current_pos - last_p
                    } else {
                        current_pos - origin
                    };
                    if delta.length_sq() > 0.0 {
                        self.st.pan_by_delta(delta);
                    }
                    self.pan_last_pos = Some(current_pos);
                    self.st.panning_active = true;
                    ui.ctx().set_cursor_icon(CursorIcon::Grabbing);
                } else if self.st.gesture_latched_lift {
                    self.st.lift_active = true;
                    ui.ctx().set_cursor_icon(CursorIcon::Grab);
                    lift_hint = 1.0;
                    if total_dist > 6.0 {
                        if let Some(path) = self.st.current_path().map(Path::to_path_buf) {
                            let result = self.st.trigger_file_drag(&path);
                            self.finish_drag(ui.ctx(), result);
                        }
                    }
                } else if on_image && total_dist <= 6.0 {
                    lift_hint = (started.elapsed().as_secs_f32() / hold_to_lift.as_secs_f32()).clamp(0.0, 1.0);
                    if lift_hint < 1.0 {
                        ui.ctx().request_repaint_after(hold_to_lift.saturating_sub(started.elapsed()));
                    }
                }
            }
        }

        if self.st.press_started.is_none()
            && !self.st.move_drag_mode
            && !self.canvas_ctx_menu_open
            && over_canvas
            && pointer_pos.is_some_and(|pos| self.st.image_contains(pos))
        {
            ui.ctx().set_cursor_icon(CursorIcon::Grab);
        }

        // 松手 / 拖出后让描边淡出：进度留在 ctx.data 里，可见度走 anim_bool（统一动效）
        let hint_vis = theme::anim_bool(
            ui.ctx(),
            Id::new("canvas-lift-hint-vis"),
            lift_hint > 0.0,
            theme::Motion::Fast,
        );
        let hint_prog = ui.ctx().data_mut(|d| {
            let id = Id::new("canvas-lift-hint-prog");
            let prev = d.get_temp::<f32>(id).unwrap_or(0.0);
            let cur = if lift_hint > 0.0 { lift_hint } else { prev };
            d.insert_temp(id, cur);
            cur
        });
        let lift_hint_t = hint_vis * hint_prog;

        if let Some(err) = self.st.error.clone() {
            self.st.loading = false;
            self.draw_error_card(ui, rect, &err);
            self.st.bottom_reserve = 0.0;
            return;
        }

        let cur_for_eng = self.st.current_image_key();
        let engine_tex = cur_for_eng.as_ref().and_then(|ck| {
            if self.st.engine.is_key_active(&ck.path, ck.page) {
                self.st.engine.fit_texture()
            } else {
                None
            }
        });
        let view_tex_opt = self.st.view.as_ref().map(|v| v.texture.clone()).or(engine_tex);
        if let Some(view_tex) = view_tex_opt {
            let base_size = self.st.base_size_for_texture(&view_tex);
            let (_, fit_factor) =
                self.st
                    .display_target_size(base_size.x, base_size.y, rect.size());
            self.fit_factor = fit_factor;
            self.st.draw_canvas_image(ui, rect, &view_tex, dt);
            // 图片"舞台"：外圈柔和投影 + 深色下 1px 内描边 + 长按"可拎起"描边
            self.paint_image_stage(ui, rect, base_size, &palette, dark_t, lift_hint_t);
        } else if self.st.loading {
            if self.st.engine.is_ready_or_active() {
                self.st.loading = false;
            } else {
                let showing_previous = self.st.draw_pending_image(ui, rect);
                if showing_previous {
                    self.draw_loading_badge(ui, rect);
                } else {
                    self.draw_loading_placeholder(ui, rect);
                }
            }
        }

        self.st.bottom_reserve = 0.0;
    }

    /// 图片"舞台"：外圈柔和投影（浅色 = shadow_panel 级别，深色再压深一档）+ 深色下 1px 内描边
    /// + 长按"可拎起"描边。全部画在图片之外 / 边缘，不遮图；裁剪到画布矩形，投影不会压到左右面板。
    ///
    /// 角点公式与 state.rs::draw_canvas_image 保持一致（那边用的是私有字段，这里在它画完之后用
    /// 公开字段复算）：除换图滑入的前几帧会差一个滑入位移外，逐帧吻合。
    fn paint_image_stage(
        &self,
        ui: &mut Ui,
        canvas: Rect,
        base_size: Vec2,
        palette: &theme::Palette,
        _dark_t: f32,
        lift_hint: f32,
    ) {
        use theme::{size as sz, space};
        let lift = self.st.lift_amount;
        let center = self.st.canvas_origin(canvas) + self.st.offset - vec2(0.0, 7.0 * lift);
        let zoom = self.st.zoom * (1.0 + 0.018 * lift) * 0.5;
        let half = vec2(
            base_size.x * zoom * self.st.flip_anim_h.abs(),
            base_size.y * zoom * self.st.flip_anim_v.abs(),
        );
        if !half.x.is_finite() || !half.y.is_finite() || half.x < 0.5 || half.y < 0.5 {
            return;
        }
        let (sin, cos) = self.st.angle_deg.to_radians().sin_cos();
        let corners = [
            (-half.x, -half.y),
            (half.x, -half.y),
            (half.x, half.y),
            (-half.x, half.y),
        ]
        .map(|(x, y)| pos2(center.x + x * cos - y * sin, center.y + x * sin + y * cos));
        if !Rect::from_points(&corners).intersects(canvas) {
            return;
        }
        let painter = ui.painter_at(canvas);

        // 浅色：palette.shadow_panel；深色：同形状、颜色再压深（×1.3），让图片从暗画布上浮起来
        let mut shadow = palette.shadow_panel;
        shadow.color = shadow.color.gamma_multiply(0.6);
        Self::paint_shadow_ring(&painter, &corners, shadow, 1.0);

        let mut angle = self.st.angle_deg.to_radians();
        angle -= (angle / std::f32::consts::PI).round() * std::f32::consts::PI;
        let image_rect = Rect::from_center_size(center, half * 2.0);

        if lift_hint > 0.01 {
            // 长按"可拎起"：图片外沿一圈强调色描边 + 柔和外发光（都画在图片之外）
            let mut outline = egui::epaint::RectShape::stroke(
                image_rect,
                CornerRadius::ZERO,
                Stroke::new(space::XXS, palette.focus.gamma_multiply(0.9 * lift_hint)),
                StrokeKind::Outside,
            );
            outline.angle = angle;
            painter.add(outline);
            let glow = egui::Shadow {
                offset: [0, 0],
                blur: sz::ICON_MD as u8,
                spread: 0,
                color: palette.focus,
            };
            Self::paint_shadow_ring(&painter, &corners, glow, 0.4 * lift_hint);
        }
    }

    /// 图片外圈的柔和投影：只在图片四角形之外铺一圈线性渐隐的带状网格。
    /// egui 自带的模糊矩形必须画在图片下面（否则会把图片一起盖住），这里按它同样的羽化公式
    /// ——边沿处浓度 = 阴影色 × (0.5 + 位移 ÷ 羽化)，向外线性降到 0——手工铺一圈，
    /// 所以可以画在图片上面：任意旋转角度都成立，透明图片也不会被投影压暗。
    fn paint_shadow_ring(
        painter: &egui::Painter,
        corners: &[Pos2; 4],
        shadow: egui::Shadow,
        alpha: f32,
    ) {
        let color = shadow.color.gamma_multiply(alpha.clamp(0.0, 1.0));
        let feather = shadow.blur as f32;
        if color.a() == 0 || feather < 1.0 {
            return;
        }
        let offset = vec2(shadow.offset[0] as f32, shadow.offset[1] as f32);
        let spread = shadow.spread as f32;
        let center = corners.iter().fold(Vec2::ZERO, |acc, p| acc + p.to_vec2()) * 0.25;

        // 每条边的外法线 normals[k]、边长 lengths[k]，以及阴影矩形沿该法线比图片边多伸出的距离 shifts[k]
        let mut normals = [Vec2::ZERO; 4];
        let mut lengths = [0.0f32; 4];
        let mut shifts = [0.0f32; 4];
        for k in 0..4 {
            let edge = corners[(k + 1) % 4] - corners[k];
            let len = edge.length();
            if len < 0.5 {
                return;
            }
            let mut n = (edge / len).rot90();
            if n.dot((corners[k] - center).to_vec2()) < 0.0 {
                n = -n;
            }
            normals[k] = n;
            lengths[k] = len;
            shifts[k] = n.dot(offset) + spread;
        }
        // 边 k 上一点 q 的阴影浓度 = 0.5 - sd ÷ 羽化；sd 是 q 到阴影矩形边界的带符号距离（外正内负）
        let density = |q: Pos2| {
            let mut sd = f32::NEG_INFINITY;
            for i in 0..4 {
                sd = sd.max(normals[i].dot(q - corners[i]) - shifts[i]);
            }
            (0.5 - sd / feather).clamp(0.0, 1.0)
        };

        let mut mesh = egui::Mesh::default();
        let mut reaches = [0.0f32; 4];
        for k in 0..4 {
            let (a, b) = (corners[k], corners[(k + 1) % 4]);
            let (prev, next) = ((k + 3) % 4, (k + 1) % 4);
            let n = normals[k];
            let reach = (0.5 * feather + shifts[k]).max(0.0);
            reaches[k] = reach;
            // 采样点 = 两端 + 浓度折线的拐点（相邻两条边的项超过本边项的位置），分段线性即为精确
            let mut us = [0.0f32, 1.0, 0.0, 0.0, 0.0];
            let mut cnt = 2;
            for u in [
                (shifts[k] - shifts[prev]) / lengths[k],
                1.0 - (shifts[k] - shifts[next]) / lengths[k],
                0.5 + (shifts[next] - shifts[prev]) / (2.0 * lengths[k]),
            ] {
                if u > 1e-4 && u < 1.0 - 1e-4 {
                    us[cnt] = u;
                    cnt += 1;
                }
            }
            us[..cnt].sort_by(|x, y| x.total_cmp(y));
            let point = |u: f32| a + (b - a) * u;
            let mut last = (point(us[0]), density(point(us[0])));
            for &u in &us[1..cnt] {
                let q = point(u);
                let d = density(q);
                if last.1 > 0.0 || d > 0.0 {
                    let base = mesh.vertices.len() as u32;
                    mesh.colored_vertex(last.0, color.gamma_multiply(last.1));
                    mesh.colored_vertex(q, color.gamma_multiply(d));
                    mesh.colored_vertex(q + n * reach, Color32::TRANSPARENT);
                    mesh.colored_vertex(last.0 + n * reach, Color32::TRANSPARENT);
                    mesh.indices.extend_from_slice(&[
                        base,
                        base + 1,
                        base + 2,
                        base,
                        base + 2,
                        base + 3,
                    ]);
                }
                last = (q, d);
            }
        }
        // 转角：图片角点向外沿两条邻边的法线各伸一段，补上相邻两条带之间的缺口
        for k in 0..4 {
            let prev = (k + 3) % 4;
            let d = density(corners[k]);
            if d > 0.0 && (reaches[prev] > 0.0 || reaches[k] > 0.0) {
                let base = mesh.vertices.len() as u32;
                mesh.colored_vertex(corners[k], color.gamma_multiply(d));
                mesh.colored_vertex(
                    corners[k] + normals[prev] * reaches[prev],
                    Color32::TRANSPARENT,
                );
                mesh.colored_vertex(corners[k] + normals[k] * reaches[k], Color32::TRANSPARENT);
                mesh.indices.extend_from_slice(&[base, base + 1, base + 2]);
            }
        }
        if !mesh.is_empty() {
            painter.add(egui::Shape::mesh(mesh));
        }
    }

    fn finish_drag(&mut self, ctx: &egui::Context, result: Result<bool, String>) {
        match result {
            Ok(true) => self.st.toast_accent("已放入目标"),
            Ok(false) => {}
            Err(error) => self.st.toast_error(error),
        }
        self.toolbar_active_until = 0.0;
        self.toolbar_hovered_last = false;
        self.toolbar_wait_for_pointer_move = true;
        self.toolbar_wait_pointer_pos = ctx.input(|i| i.pointer.hover_pos());
        ctx.request_repaint();
    }

    fn draw_loading_badge(&self, ui: &mut Ui, rect: Rect) {
        let pal = theme::active_palette();
        let painter = ui.painter();
        let font = theme::font_caption();
        let label = "正在载入下一张…";
        let text_w = painter
            .layout_no_wrap(label.to_string(), font.clone(), pal.ink_soft)
            .size()
            .x;
        // 胶囊宽度按文案实测：左侧转圈列 + 文案 + 右侧留白，不再写死 136
        let h = theme::size::CONTROL;
        let lead = theme::space::XL;
        let pill_r = Rect::from_center_size(
            pos2(rect.center().x, rect.min.y + theme::space::XL),
            vec2(lead + text_w + theme::space::M, h),
        );
        let radius = theme::radius_pill(h);
        painter.rect_filled(pill_r, radius, pal.surface);
        painter.rect_stroke(
            pill_r,
            radius,
            Stroke::new(1.0, pal.border_strong),
            StrokeKind::Inside,
        );
        let t = ui.input(|i| i.time as f32);
        let spin = t * 7.0;
        for k in 0..8 {
            let a = spin + k as f32 * (std::f32::consts::TAU / 8.0);
            let c = pos2(pill_r.min.x + 19.0, pill_r.center().y);
            painter.line_segment(
                [
                    pos2(c.x + a.cos() * 3.5, c.y + a.sin() * 3.5),
                    pos2(c.x + a.cos() * 5.8, c.y + a.sin() * 5.8),
                ],
                Stroke::new(1.5, pal.accent.gamma_multiply(0.2 + k as f32 * 0.1)),
            );
        }
        painter.text(
            pos2(pill_r.min.x + lead + theme::space::S, pill_r.center().y),
            Align2::LEFT_CENTER,
            label,
            font,
            pal.ink_soft,
        );
        ui.ctx().request_repaint_after(Duration::from_millis(32));
    }

    /// 加载占位卡的基准宽高：优先当前文档元信息（翻页时还在），
    /// 其次已就绪的缩略图比例，都不知道时退回 16:9。
    /// 16:9 取足够大的基准值，交给 `display_target_size` 按可用空间等比缩到"适应窗口"大小。
    fn loading_placeholder_base(&self) -> (f32, f32) {
        let meta = &self.st.meta;
        if meta.width > 0 && meta.height > 0 {
            return (meta.width as f32, meta.height as f32);
        }
        if let Some(path) = self.st.current_path() {
            if let Some((w, h)) = self.st.thumb_source_dimensions(path, self.st.page) {
                return (w as f32, h as f32);
            }
            if let Some(tex) = self.st.thumb_for_path(path) {
                let s = tex.size();
                if s[0] > 0 && s[1] > 0 {
                    return (s[0] as f32, s[1] as f32);
                }
            }
        }
        (16_000.0, 9_000.0)
    }

    fn draw_loading_placeholder(&mut self, ui: &mut Ui, rect: Rect) {
        let palette = theme::active_palette();
        let painter = ui.painter();
        // 占位卡画在"图出来后实际会占的位置"上（与 draw_canvas_image 同一套换算），
        // 解码完成时不再从固定比例跳到真实比例。
        let (base_w, base_h) = self.loading_placeholder_base();
        let (disp, _) = self.st.display_target_size(base_w, base_h, rect.size());
        let card = Rect::from_center_size(
            self.st.canvas_origin(rect),
            vec2(disp.x.min(rect.width()), disp.y.min(rect.height())),
        );
        painter.rect_filled(card, RADIUS_CARD, palette.surface.gamma_multiply(0.85));
        painter.rect_stroke(
            card,
            RADIUS_CARD,
            Stroke::new(1.0, palette.border),
            StrokeKind::Inside,
        );
        let font = theme::font_body();
        let label = "正在解码图片…";
        let text_w = painter
            .layout_no_wrap(label.to_string(), font.clone(), palette.muted)
            .size()
            .x;
        // 细圆环进度动画；卡片太小就只留骨架，不让转圈和文案压到边
        const RING_R: f32 = 13.0;
        let show_ring = card.width().min(card.height()) >= RING_R * 2.0 + theme::space::S;
        let show_text = show_ring
            && card.width() >= text_w + theme::space::M * 2.0
            && card.height() >= RING_R * 2.0 + theme::space::XL * 2.0;
        if show_ring {
            let t = ui.input(|i| i.time as f32);
            let c = if show_text {
                card.center() - Vec2::new(0.0, 10.0)
            } else {
                card.center()
            };
            painter.circle_stroke(c, RING_R, Stroke::new(2.0, palette.accent_soft));
            for k in 0..10 {
                let a = t * 5.0 + k as f32 * 0.24;
                let alpha = 0.2 + 0.8 * (k as f32 / 10.0);
                painter.line_segment(
                    [
                        c + vec2(a.cos() * RING_R, a.sin() * RING_R),
                        c + vec2((a + 0.2).cos() * RING_R, (a + 0.2).sin() * RING_R),
                    ],
                    Stroke::new(2.0, palette.accent.gamma_multiply(alpha)),
                );
            }
            if show_text {
                painter.text(
                    card.center() + Vec2::new(0.0, 28.0),
                    Align2::CENTER_CENTER,
                    label,
                    font,
                    palette.muted,
                );
            }
        }
        ui.ctx().request_repaint_after(Duration::from_millis(32));
    }

    fn draw_error_card(&mut self, ui: &mut Ui, rect: Rect, err: &str) {
        let palette = theme::active_palette();
        let title = "这个文件打不开";

        let pad = theme::space::XL;
        let title_h = theme::TYPE_HEADING;
        let name_h = theme::TYPE_BODY;
        let detail_h = theme::size::BUTTON * 2.0 + theme::space::XL;
        let btn_h = theme::size::BUTTON;
        let is_pdf_err = self.st.is_current_pdf_password_cancelled()
            || err.contains("PDF_PASSWORD")
            || err.contains("已加密")
            || err.contains("密码");
        let is_pdf_ext = self
            .st
            .current_path()
            .and_then(|p| p.extension().map(|e| e.to_string_lossy().to_ascii_lowercase()))
            .is_some_and(|ext| ext == "pdf" || ext == "ai");
        let password_err = self.st.is_current_pdf_password_cancelled() || (is_pdf_err && is_pdf_ext);
        let show_second_row = !password_err;
        let card_w = (rect.width() - pad * 2.0).clamp(240.0, if password_err { 500.0 } else { 440.0 });
        let gs_needed = self
            .st
            .current_path()
            .is_some_and(gs_runtime::needs_ghostscript);
        let gs_status = if gs_needed {
            match gs_runtime::status() {
                gs_runtime::GsStatus::Installed => None,
                status => Some(status),
            }
        } else {
            None
        };
        let gs_row_h = if gs_status.is_some() {
            theme::space::S + btn_h
        } else {
            0.0
        };
        let card_h = pad
            + title_h
            + theme::space::S
            + name_h
            + theme::space::M
            + detail_h
            + theme::space::L
            + btn_h
            + (if show_second_row || password_err {
                theme::space::S + btn_h
            } else {
                0.0
            })
            + gs_row_h
            + pad;
        let card = Rect::from_center_size(rect.center(), vec2(card_w, card_h));
        let mut sh = palette.shadow_card;
        sh.color = sh.color.gamma_multiply(1.2);
        ui.painter().add(sh.as_shape(card, RADIUS_PANEL));
        ui.painter()
            .rect_filled(card, RADIUS_PANEL, palette.surface);
        ui.painter().rect_stroke(
            card,
            RADIUS_PANEL,
            Stroke::new(1.0, palette.border_strong),
            StrokeKind::Inside,
        );
        let cx = card.center().x;
        let title_y = card.min.y + pad + title_h * 0.5;
        ui.painter().text(
            pos2(cx, title_y),
            Align2::CENTER_CENTER,
            title,
            theme::font_title(),
            palette.ink,
        );
        let fname = self
            .st
            .current_path()
            .and_then(|p| p.file_name())
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_default();
        let name_font = theme::font_body();
        let name_y = title_y + title_h * 0.5 + theme::space::S + name_h * 0.5;
        ui.painter().text(
            pos2(cx, name_y),
            Align2::CENTER_CENTER,
            &ellipsize_text(ui.painter(), &fname, name_font.clone(), card_w - pad * 2.0),
            name_font,
            palette.muted,
        );
        // 详情区固定高度、可滚动：再长的报错（如 Ghostscript stderr）也压不到按钮上
        let detail = Rect::from_min_size(
            pos2(card.min.x + pad, name_y + name_h * 0.5 + theme::space::M),
            vec2(card_w - pad * 2.0, detail_h),
        );
        ui.painter()
            .rect_filled(detail, RADIUS_CONTROL, palette.surface_muted);
        let inner = detail.shrink(theme::space::S);
        ui.scope_builder(egui::UiBuilder::new().max_rect(inner), |ui| {
            egui::ScrollArea::vertical()
                .id_salt("err-card-detail")
                .max_height(inner.height())
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    let friendly = if err.contains("The image format could not be determined") {
                        "文件已损坏，或不是有效的图片文件。".to_string()
                    } else if err.contains("The image data is corrupted") || err.contains("corrupted") {
                        "图片数据已损坏，无法完整读取。".to_string()
                    } else if err.contains("IoError") || err.contains("The system cannot find the file") {
                        "无法读取文件，文件可能已被移动或删除。".to_string()
                    } else {
                        err.to_string()
                    };
                    ui.add(
                        egui::Label::new(
                            egui::RichText::new(friendly)
                                .font(theme::font_body())
                                .color(palette.ink_soft),
                        )
                        .wrap(),
                    );
                });
        });
        // 复制详情后按钮短暂变成"已复制"
        const COPIED_SECS: f64 = 1.6;
        let copied_id = Id::new("err-detail-copied");
        let now = ui.ctx().input(|i| i.time);
        let copied_at = ui.ctx().data(|d| d.get_temp::<f64>(copied_id));
        let copied = copied_at.is_some_and(|t| now - t < COPIED_SECS);
        if let Some(t) = copied_at {
            if copied {
                ui.ctx()
                    .request_repaint_after(Duration::from_secs_f64(COPIED_SECS - (now - t)));
            } else {
                ui.ctx().data_mut(|d| d.remove_temp::<f64>(copied_id));
            }
        }
        let row = Rect::from_min_size(
            pos2(card.min.x, detail.max.y + theme::space::L),
            vec2(card_w, btn_h),
        );
        ui.scope_builder(egui::UiBuilder::new().max_rect(row), |ui| {
            ui.with_layout(Layout::top_down(Align::Center), |ui| {
                ui.horizontal(|ui| {
                    if widgets::Button::new(if copied { "已复制" } else { "复制详情" })
                        .variant(widgets::ButtonVariant::Ghost)
                        .size(widgets::ButtonSize::Md)
                        .icon(if copied { Icon::Check } else { Icon::Copy })
                        .show(ui, Id::new("err-copy-detail"))
                        .clicked()
                    {
                        ui.ctx().copy_text(err.to_string());
                        ui.ctx().data_mut(|d| d.insert_temp(copied_id, now));
                    }
                    ui.add_space(theme::space::M);
                    if password_err {
                        if widgets::Button::new("输入密码解锁")
                            .variant(widgets::ButtonVariant::Primary)
                            .size(widgets::ButtonSize::Md)
                            .icon(Icon::Lock)
                            .show(ui, Id::new("err-retry-pw"))
                            .clicked()
                        {
                            self.st.retry_pdf_password();
                        }
                    } else if widgets::Button::new("用系统默认程序打开")
                        .variant(widgets::ButtonVariant::Primary)
                        .size(widgets::ButtonSize::Md)
                        .icon(Icon::External)
                        .show(ui, Id::new("err-sys"))
                        .clicked()
                    {
                        if let Some(p) = self.st.current_path().map(|p| p.to_path_buf()) {
                            let _ = crate::platform::open_file_default(&p);
                        }
                    }
                    if password_err && widgets::Button::new("系统程序打开")
                        .variant(widgets::ButtonVariant::Secondary)
                        .size(widgets::ButtonSize::Md)
                        .icon(Icon::External)
                        .show(ui, Id::new("err-sys-pw"))
                        .clicked()
                    {
                        if let Some(p) = self.st.current_path().map(|p| p.to_path_buf()) {
                            let _ = crate::platform::open_file_default(&p);
                        }
                    }
                });
                if show_second_row || password_err {
                    ui.add_space(theme::space::S);
                    ui.horizontal(|ui| {
                        if !self.st.has_files() || self.st.files.len() > 1 {
                            if widgets::Button::new("下一张")
                                .variant(widgets::ButtonVariant::Secondary)
                                .size(widgets::ButtonSize::Md)
                                .icon(Icon::ChevronRight)
                                .enabled(self.st.files.len() > 1)
                                .show(ui, Id::new("err-next"))
                                .clicked()
                            {
                                self.st.next();
                            }
                            ui.add_space(theme::space::M);
                        }
                        if widgets::Button::new("返回首页")
                            .variant(widgets::ButtonVariant::Ghost)
                            .size(widgets::ButtonSize::Md)
                            .icon(Icon::FolderOpen)
                            .show(ui, Id::new("err-home"))
                            .clicked()
                        {
                            self.st.close_to_home();
                        }
                    });
                }
            });
        });

        if let Some(status) = gs_status {
            let gs_row = Rect::from_min_size(
                pos2(card.min.x + pad, card.max.y - pad - btn_h),
                vec2(card_w - pad * 2.0, btn_h),
            );
            ui.scope_builder(egui::UiBuilder::new().max_rect(gs_row), |ui| {
                ui.horizontal(|ui| match status {
                    gs_runtime::GsStatus::Downloading { downloaded, total, stage } => {
                        let pct = (downloaded.saturating_mul(100) / total.max(1)).min(100);
                        ui.label(
                            egui::RichText::new(format!("{stage} {pct}%"))
                                .font(theme::font_body())
                                .color(palette.ink_soft),
                        );
                    }
                    gs_runtime::GsStatus::Failed { message } => {
                        ui.label(
                            egui::RichText::new("下载失败")
                                .font(theme::font_body())
                                .color(palette.danger),
                        )
                        .on_hover_text(message);
                        ui.add_space(theme::space::S);
                        if widgets::Button::new("重试下载预览组件")
                            .variant(widgets::ButtonVariant::Secondary)
                            .size(widgets::ButtonSize::Md)
                            .icon(Icon::Download)
                            .show(ui, Id::new("err-gs-retry"))
                            .clicked()
                            && gs_runtime::start_install()
                        {
                            self.gs_install_pending = true;
                            self.gs_install_seen_progress = false;
                        }
                    }
                    gs_runtime::GsStatus::NotInstalled | gs_runtime::GsStatus::Installed => {
                        if widgets::Button::new("下载预览组件（约 65 MB）")
                            .variant(widgets::ButtonVariant::Primary)
                            .size(widgets::ButtonSize::Md)
                            .icon(Icon::Download)
                            .show(ui, Id::new("err-gs-install"))
                            .clicked()
                            && gs_runtime::start_install()
                        {
                            self.gs_install_pending = true;
                            self.gs_install_seen_progress = false;
                        }
                    }
                });
            });
        }
    }

    fn tick_gs_install(&mut self, ctx: &egui::Context) {
        if !self.gs_install_pending {
            return;
        }
        match gs_runtime::status() {
            gs_runtime::GsStatus::Downloading { .. } => {
                self.gs_install_seen_progress = true;
                ctx.request_repaint_after(Duration::from_millis(200));
            }
            gs_runtime::GsStatus::Installed => {
                let retry_now = self.gs_install_seen_progress
                    || (self.st.error.is_some()
                        && self
                            .st
                            .current_path()
                            .is_some_and(gs_runtime::needs_ghostscript));
                self.gs_install_pending = false;
                self.gs_install_seen_progress = false;
                if retry_now
                    && self.st.error.is_some()
                    && self
                        .st
                        .current_path()
                        .is_some_and(gs_runtime::needs_ghostscript)
                {
                    self.st.retry_current();
                    self.st.toast_success("预览组件已安装，正在重新加载");
                }
            }
            gs_runtime::GsStatus::Failed { .. } => {
                self.gs_install_pending = false;
                self.gs_install_seen_progress = false;
            }
            gs_runtime::GsStatus::NotInstalled => {}
        }
    }

    fn map_canvas_to_window(&self, p: Pos2) -> Option<Pos2> {
        Some(p)
    }

    fn build_context_menu(&mut self, ui: &mut Ui, target: Option<&Path>, from_canvas: bool) {
        // 菜单统一宽度（内容最宽的一行是「复制文件（可在 PS/文件夹粘贴）」）
        const MENU_W: f32 = 244.0;
        let path = target
            .map(|p| p.to_path_buf())
            .or_else(|| self.st.current_path().map(|p| p.to_path_buf()));
        let Some(path) = path else {
            ui.set_width(MENU_W);
            if menu_item(ui, Some(Icon::FolderOpen), "打开文件…", "Ctrl+O", false).clicked() {
                self.st.open_dialog();
                ui.close();
            }
            if menu_item(ui, Some(Icon::Copy), "粘贴剪贴板图片", "Ctrl+V", false).clicked() {
                self.st.paste_clipboard();
                ui.close();
            }
            return;
        };

        ui.set_width(MENU_W);

        if from_canvas {
            // 右键快捷动作：(按钮字, 动作, 悬停提示, 快捷键)
            let labels = [
                ("左转", "ccw", "向左旋转", "L / Shift+R"),
                ("右转", "cw", "向右旋转", "R"),
                ("横翻", "fh", "水平翻转", "H"),
                ("竖翻", "fv", "垂直翻转", "V"),
                ("1:1", "11", "100% 实际大小", "1"),
            ];
            let pal = theme::active_palette();
            let gap = theme::space::XS;
            let cell_w = ((ui.available_width() - gap * (labels.len() - 1) as f32)
                / labels.len() as f32)
                .floor();
            ui.add_space(theme::space::XXS);
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = gap;
                for (txt, act, tip, key) in labels {
                    let (_, r) = ui.allocate_space(vec2(cell_w, theme::size::CONTROL));
                    ui.painter()
                        .rect_filled(r, RADIUS_CONTROL, pal.surface_muted);
                    ui.painter().rect_stroke(
                        r,
                        RADIUS_CONTROL,
                        Stroke::new(1.0, pal.border),
                        StrokeKind::Inside,
                    );
                    // 悬停 / 按下反馈统一走 pressable
                    let press =
                        widgets::pressable(ui, Id::new(("ctx-quick", act)), r, RADIUS_CONTROL);
                    ui.painter().text(
                        r.center(),
                        Align2::CENTER_CENTER,
                        txt,
                        theme::font_medium(theme::TYPE_CAPTION),
                        if press.response.hovered() {
                            pal.accent_text
                        } else {
                            pal.ink_soft
                        },
                    );
                    let _ = tooltip(press.response.clone(), tip, key);
                    if press.response.clicked() {
                        match act {
                            "ccw" => self.st.rotate_ccw(),
                            "cw" => self.st.rotate_cw(),
                            "fh" => self.st.toggle_flip_h(),
                            "fv" => self.st.toggle_flip_v(),
                            "11" => self.st.actual_size(),
                            _ => {}
                        }
                        ui.close();
                    }
                }
            });
            ui.add_space(theme::space::XXS);
            ui.separator();
        }

        if menu_item(ui, Some(Icon::Ps), "在 Photoshop 中打开", "P", false).clicked() {
            self.st.open_in_ps(&path);
            ui.close();
        }
        if menu_item(ui, Some(Icon::Copy), "复制图片", "Ctrl+C", false).clicked() {
            self.st.copy_image_async();
            ui.close();
        }
        if menu_item(
            ui,
            Some(Icon::CopyFiles),
            "复制文件（可在 PS/文件夹粘贴）",
            "",
            false,
        )
        .clicked()
        {
            match crate::platform::copy_file_to_clipboard(&path) {
                Ok(()) => self.st.toast_accent("已复制文件，可 Ctrl+V 粘贴"),
                Err(e) => self.st.toast_error(e),
            }
            ui.close();
        }
        if menu_item(ui, Some(Icon::External), "用系统默认程序打开", "", false).clicked() {
            let _ = crate::platform::open_file_default(&path);
            ui.close();
        }
        if menu_item(ui, Some(Icon::Page), "打开方式…", "", false).clicked() {
            if let Err(e) = crate::platform::open_with_dialog(&path) {
                self.st.toast_error(e);
            }
            ui.close();
        }

        ui.separator();

        if menu_item(ui, Some(Icon::Download), "导出为 PNG…", "Ctrl+S", false).clicked() {
            self.st.export_png();
            ui.close();
        }
        if menu_item(ui, Some(Icon::Download), "导出为 JPG…", state::shortcuts::EXPORT_JPG, false).clicked() {
            self.st.export_image(kakaview_core::file_ops::ExportFormat::Jpeg { quality: 92 });
            ui.close();
        }
        if menu_item(ui, Some(Icon::Download), "导出为 WebP…", "", false).clicked() {
            self.st.export_image(kakaview_core::file_ops::ExportFormat::WebP);
            ui.close();
        }
        ui.add_enabled_ui(self.st.can_save_rotation_in_place(), |ui| {
            if menu_item(ui, Some(Icon::RotateRight), "保存旋转到原文件…", "S", false).clicked() {
                self.st.request_rotate_save();
                ui.close();
            }
        });
        if menu_item(ui, Some(Icon::Edit), "重命名…", "F2", false).clicked() {
            self.st.start_rename_current();
            ui.close();
        }
        if menu_item(ui, Some(Icon::Copy), "复制文件路径", state::shortcuts::COPY_PATH, false).clicked() {
            let s = path.to_string_lossy().to_string();
            match crate::platform::copy_text_to_clipboard(&s) {
                Ok(()) => self.st.toast("已复制文件路径"),
                Err(e) => self.st.toast_error(e),
            }
            ui.close();
        }
        if menu_item(ui, Some(Icon::Folder), "在文件夹中显示", "", false).clicked() {
            crate::platform::reveal_in_folder(&path);
            ui.close();
        }
        if menu_item(ui, Some(Icon::Info), "文件属性", "", false).clicked() {
            if let Err(e) = crate::platform::show_file_properties(&path) {
                self.st.toast_error(e);
            }
            ui.close();
        }
        if menu_item(ui, Some(Icon::Wallpaper), "设为桌面壁纸", "", false).clicked() {
            match crate::platform::set_as_wallpaper(&path) {
                Ok(()) => self.st.toast_accent("已设为桌面壁纸"),
                Err(e) => self.st.toast_error(e),
            }
            ui.close();
        }
        let is_fav = self.st.config.is_favorite(&path);
        if menu_item(
            ui,
            Some(if is_fav { Icon::StarFilled } else { Icon::Star }),
            if is_fav {
                "取消收藏"
            } else {
                "收藏到 KakaView"
            },
            "",
            false,
        )
        .clicked()
        {
            self.st.config.toggle_favorite(&path);
            self.st.save_config_async();
            ui.close();
        }

        ui.separator();

        if self.st.can_undo() {
            let undo_label = self
                .st
                .undo_description()
                .map(|d| format!("撤销：{d}"))
                .unwrap_or_else(|| "撤销".to_string());
            if menu_item(ui, Some(Icon::Reset), &undo_label, state::shortcuts::UNDO, false).clicked() {
                self.st.undo_last_action();
                ui.close();
            }
        }
        if menu_item(ui, Some(Icon::External), "在新窗口中打开", "", false).clicked() {
            self.st.open_in_new_window();
            ui.close();
        }
        if from_canvas {
            let fs_label = if self.fullscreen { "退出全屏" } else { "全屏" };
            if menu_item(
                ui,
                Some(if self.fullscreen { Icon::FullscreenExit } else { Icon::Fullscreen }),
                fs_label,
                state::shortcuts::FULLSCREEN,
                false,
            )
            .clicked()
            {
                self.fullscreen = !self.fullscreen;
                ui.ctx().send_viewport_cmd(egui::ViewportCommand::Fullscreen(self.fullscreen));
                ui.close();
            }
            if menu_item(
                ui,
                Some(Icon::Eye),
                if self.clean_mode { "退出纯净看图" } else { "纯净看图" },
                state::shortcuts::CLEAN_MODE,
                false,
            )
            .clicked()
            {
                self.clean_mode = !self.clean_mode;
                if self.clean_mode {
                    self.st.toast("纯净看图：按 Esc 或 Shift+H 退出（鼠标移至屏幕顶部可退出）");
                }
                ui.close();
            }
            if menu_item(ui, Some(Icon::Reset), "刷新列表", state::shortcuts::REFRESH, false).clicked() {
                self.st.reload_directory();
                ui.close();
            }
        }

        ui.separator();
        if menu_item(
            ui,
            Some(Icon::Remove),
            "仅从列表中移除（不删文件）",
            "",
            false,
        )
        .clicked()
        {
            if let Some(pos) = self
                .st
                .files
                .iter()
                .position(|x| normalize_path(x) == normalize_path(&path))
            {
                self.st.remove_at(pos);
            }
            ui.close();
        }
        let del_label = if self.st.config.confirm_delete { "移入回收站…" } else { "移入回收站" };
        if menu_item(ui, Some(Icon::Trash), del_label, "Del", true).clicked() {
            if from_canvas {
                self.st.request_delete_current();
            } else {
                self.st.request_delete_path(&path);
            }
            ui.close();
        }
    }

    fn draw_toast(&mut self, ui: &mut Ui, win_rect: Rect) {
        let Some(toast) = self.st.toast.clone() else {
            return;
        };
        // 错误样式与停留时长都由 state 的 ToastKind 决定（普通 / 成功 2.2s，错误 5s）；点一下可提前关闭
        let is_error = toast.is_error();
        let elapsed = toast.created.elapsed().as_secs_f32();

        // 进 / 退场都走统一过渡（进场 ease_out_cubic、退场 ease_in_quad，"减弱动态效果"下直接到位）。
        // 每条 toast 用创建时刻区分自己的过渡状态；首次出现时先播种成"不可见"，才有淡入。
        let vis_id = Id::new(("toast-visible", toast.created));
        let dismiss_id = vis_id.with("dismissed");
        let seed_id = vis_id.with("seeded");
        if !ui
            .ctx()
            .data(|d| d.get_temp::<bool>(seed_id).unwrap_or(false))
        {
            ui.ctx().data_mut(|d| d.insert_temp(seed_id, true));
            theme::anim_bool(ui.ctx(), vis_id, false, theme::Motion::Base);
        }
        let dismissed = ui
            .ctx()
            .data(|d| d.get_temp::<bool>(dismiss_id).unwrap_or(false));
        let visible = !dismissed && elapsed < toast.duration_secs();
        let a = theme::anim_bool(ui.ctx(), vis_id, visible, theme::Motion::Base);
        if !visible && a <= 0.001 {
            self.st.toast = None;
            ui.ctx().data_mut(|d| d.remove_temp::<bool>(dismiss_id));
            return;
        }
        if a <= 0.001 {
            return;
        }

        let pal = theme::active_palette();
        let font = theme::font_label();
        let h = theme::size::BUTTON + theme::space::XS;
        // 文字可用宽度 = 左侧图标列（12 + 20 + 8）+ 右侧关闭钮（4 + 28 + 4）
        let left = theme::space::M + theme::size::ICON_MD + theme::space::S;
        let right = theme::size::CONTROL + theme::space::XS * 2.0;
        let gal =
            ui.painter()
                .layout_no_wrap(toast.text.clone(), font.clone(), Color32::PLACEHOLDER);
        let w = (gal.size().x + left + right)
            .min(win_rect.width() - theme::space::XL * 2.0 - theme::space::M);
        let y = win_rect.min.y + window_shell::HEADER_HEIGHT + theme::space::XL + theme::space::S
            - (1.0 - a) * (theme::space::S + theme::space::XXS);
        let r = Rect::from_center_size(pos2(win_rect.center().x, y), vec2(w, h));
        let radius = theme::radius_pill(h);
        theme::paint_glass(ui.painter(), r, radius, a);
        if is_error {
            ui.painter().rect_stroke(
                r,
                radius,
                Stroke::new(1.0, pal.danger.gamma_multiply(0.55 * a)),
                StrokeKind::Inside,
            );
        }
        // 整条可点（点一下关闭），悬停 / 按下反馈与手型光标走 pressable
        let press = widgets::pressable(ui, vis_id.with("body"), r, radius);
        let icon_c = pos2(
            r.min.x + theme::space::M + theme::size::ICON_MD * 0.5,
            r.center().y,
        );
        let (icon, icon_col, disc) = if is_error {
            (Icon::Info, pal.danger, pal.danger.gamma_multiply(0.14))
        } else if toast.accent {
            (Icon::Check, pal.accent, pal.accent_soft)
        } else {
            (Icon::Info, pal.ink_soft, pal.accent_soft)
        };
        ui.painter().circle_filled(
            icon_c,
            theme::size::ICON_SM * 0.5 + theme::space::XXS,
            disc.gamma_multiply(a),
        );
        icons::draw(
            ui.painter(),
            icon,
            icon_c,
            theme::size::ICON_SM,
            icon_col.gamma_multiply(a),
        );
        // 量宽与绘制共用同一个 galley（ellipsize_galley 内部同样用 PLACEHOLDER 排版，命中缓存）
        let txt = ellipsize_galley(ui.painter(), &toast.text, font, w - left - right);
        let truncated = txt.text() != toast.text;
        let txt_origin = Align2::LEFT_CENTER
            .anchor_size(pos2(r.min.x + left, r.center().y), txt.size())
            .min;
        ui.painter()
            .galley(txt_origin, txt, pal.ink.gamma_multiply(a));
        // 关闭钮（整条可点，这个按钮只是把"能关"画出来）
        let close_rect = Rect::from_min_size(
            pos2(
                r.max.x - theme::space::XS - theme::size::CONTROL,
                r.center().y - theme::size::CONTROL * 0.5,
            ),
            vec2(theme::size::CONTROL, theme::size::CONTROL),
        );
        let mut dismiss = press.response.clicked();
        ui.scope_builder(egui::UiBuilder::new().max_rect(close_rect), |ui| {
            if widgets::Button::new("")
                .variant(widgets::ButtonVariant::Ghost)
                .size(widgets::ButtonSize::Sm)
                .icon(Icon::Close)
                .full_width(true)
                .show(ui, vis_id.with("close"))
                .clicked()
            {
                dismiss = true;
            }
        });
        if dismiss {
            ui.ctx().data_mut(|d| d.insert_temp(dismiss_id, true));
        }
        // 长文本被截断时，悬停显示全文
        if truncated {
            let _ = tooltip(press.response, &toast.text, "");
        }
        ui.ctx().request_repaint_after(Duration::from_millis(32));
    }

    fn draw_transform_hud(&self, ui: &mut Ui, win_rect: Rect) {
        const HOLD_SECS: f64 = 1.1;
        let elapsed = self
            .st
            .hud_last_action
            .map(|t| t.elapsed().as_secs_f64())
            .unwrap_or(f64::INFINITY);
        let want_visible = elapsed < HOLD_SECS
            && !self.clean_mode
            && !self.fullscreen
            && self.st.view.is_some()
            && !self.st.loading
            && !self.modal_open();
        let alpha = theme::anim_bool(
            ui.ctx(),
            Id::new("transform-hud-visible"),
            want_visible,
            theme::Motion::Base,
        );
        if want_visible {
            // anim_bool 到达 1.0 后不再主动请求重绘；在到期前安排一次唤醒以触发淡出
            let remain = (HOLD_SECS - elapsed).clamp(0.016, 0.12);
            ui.ctx()
                .request_repaint_after(Duration::from_secs_f64(remain));
        }
        if alpha <= 0.004 {
            return;
        }

        let angle = ((self.st.target_angle_deg.round() as i32) % 360 + 360) % 360;
        let pal = theme::active_palette();
        let pct = self.st.zoom_percent(self.fit_factor);
        let mut parts = Vec::new();
        parts.push(format!("{pct}%"));
        if angle != 0 {
            parts.push(format!("旋转 {angle}°"));
        }
        if self.st.flip_h {
            parts.push("水平翻转".into());
        }
        if self.st.flip_v {
            parts.push("垂直翻转".into());
        }
        let label = parts.join("  ·  ");
        let font = theme::font_medium(theme::TYPE_BODY);
        let tw = ui
            .painter()
            .layout_no_wrap(label.clone(), font.clone(), pal.ink)
            .size()
            .x;
        let h = 26.0;
        let w = tw + 24.0;
        let r = Rect::from_center_size(
            pos2(win_rect.center().x, win_rect.max.y - 102.0 - (1.0 - alpha) * 4.0),
            vec2(w, h),
        );
        theme::paint_glass_compact(ui.painter(), r, theme::radius_pill(h), alpha);
        ui.painter().text(
            r.center(),
            Align2::CENTER_CENTER,
            label,
            font,
            pal.ink.gamma_multiply(alpha),
        );
    }

    fn draw_birdseye(&mut self, ui: &mut Ui, canvas: Rect) {
        if !self.st.birdseye_open
            || self.clean_mode
            || self.modal_open()
            || self.st.view.is_none()
            || self.st.loading
        {
            return;
        }
        let Some((lw, lh)) = self.st.engine.logical_size().or_else(|| {
            self.st.view.as_ref().and_then(|v| v.logical_size.map(|(w, h)| (w as u32, h as u32)))
        }) else {
            return;
        };
        let (lw, lh) = (lw as f32, lh as f32);
        if lw <= 0.0 || lh <= 0.0 {
            return;
        }
        if self.fullscreen {
            return;
        }
        let zoom_logical = self.st.zoom.max(1e-6);
        let angle = self.st.angle_deg.to_radians();
        let quarter_turns = ((self.st.target_angle_deg.round() as i32) % 360 + 360) % 360 / 90;
        let flip_x = if self.st.flip_h { -1.0f32 } else { 1.0f32 };
        let flip_y = if self.st.flip_v { -1.0f32 } else { 1.0f32 };
        let (sin, cos) = angle.sin_cos();

        // 源图坐标 (lx, ly) 相对图像中心的屏幕偏移（与 view_engine 的 local_to_screen_raw 一致）
        let src_to_screen_vec = |lx: f32, ly: f32| -> Vec2 {
            let x = (lx - lw * 0.5) * zoom_logical * flip_x;
            let y = (ly - lh * 0.5) * zoom_logical * flip_y;
            vec2(x * cos - y * sin, x * sin + y * cos)
        };

        let rotated = quarter_turns % 2 == 1;
        let disp_lw = if rotated { lh } else { lw };
        let disp_lh = if rotated { lw } else { lh };

        let usable_w = (canvas.width() - 24.0).max(32.0);
        let usable_h = (canvas.height() - 96.0).max(32.0);
        let vis_w = usable_w / zoom_logical;
        let vis_h = usable_h / zoom_logical;
        if disp_lw <= vis_w && disp_lh <= vis_h {
            return;
        }

        let pal = theme::active_palette();
        let inner_max_w = 148.0f32;
        let inner_h = (inner_max_w * (disp_lh / disp_lw)).clamp(64.0, 124.0);
        let fit_s = (inner_max_w / disp_lw).min(inner_h / disp_lh);
        let draw_w = disp_lw * fit_s;
        let draw_h = disp_lh * fit_s;

        let pad = 6.0;
        let header_h = 24.0;
        let card_w = inner_max_w + pad * 2.0;
        let card_h = header_h + draw_h + pad * 2.0;

        let right_reserved = if self.st.info_open {
            theme::DRAWER_W + 28.0
        } else {
            16.0
        };
        let bottom_reserved = if self.st.has_files() {
            84.0
        } else {
            20.0
        };
        let x_right = canvas.max.x - right_reserved - card_w;
        let x = x_right.max(canvas.min.x + 12.0);
        let y = (canvas.max.y - bottom_reserved - card_h).max(canvas.min.y + 64.0);
        let rect = Rect::from_min_size(pos2(x, y), vec2(card_w, card_h));

        let painter = ui.painter_at(canvas.expand(120.0));
        painter.add(pal.shadow_card.as_shape(rect, RADIUS_CARD));
        painter.rect_filled(rect, RADIUS_CARD, pal.surface);
        painter.rect_stroke(
            rect,
            RADIUS_CARD,
            Stroke::new(1.0, pal.border_strong),
            StrokeKind::Inside,
        );

        painter.text(
            pos2(rect.min.x + pad + 4.0, rect.min.y + header_h * 0.5),
            Align2::LEFT_CENTER,
            "鹰眼",
            theme::font_medium(10.5),
            pal.muted,
        );

        let close_rect = Rect::from_center_size(
            pos2(rect.max.x - pad - 11.0, rect.min.y + header_h * 0.5),
            vec2(20.0, 20.0),
        );
        let close_resp = ui.interact(close_rect, Id::new("birdseye-close-hit"), Sense::click());
        if close_resp.hovered() {
            painter.rect_filled(close_rect, CornerRadius::same(5), pal.surface_hover);
        }
        icons::draw(
            &painter,
            Icon::Close,
            close_rect.center(),
            11.0,
            if close_resp.hovered() { pal.ink } else { pal.muted },
        );
        let _ = widgets::tooltip(close_resp.clone(), "关闭鹰眼导航", "Ctrl+B");
        if close_resp.clicked() {
            self.st.birdseye_open = false;
            return;
        }

        let img_rect = Rect::from_center_size(
            pos2(rect.center().x, rect.min.y + header_h + pad + draw_h * 0.5),
            vec2(inner_max_w, draw_h),
        );
        painter.rect_filled(img_rect, CornerRadius::same(4), pal.surface_muted);
        let thumb_rect = Rect::from_center_size(img_rect.center(), vec2(draw_w, draw_h));

        let be_tex = self
            .st
            .engine
            .fit_texture()
            .or_else(|| self.st.view.as_ref().map(|v| v.texture.clone()));
        if let Some(view_tex) = be_tex {
            // 缩略图跟随画布当前角度与翻转方向绘制
            let uv_scale = fit_s / zoom_logical;
            let pts = [
                thumb_rect.center() + src_to_screen_vec(0.0, 0.0) * uv_scale,
                thumb_rect.center() + src_to_screen_vec(lw, 0.0) * uv_scale,
                thumb_rect.center() + src_to_screen_vec(lw, lh) * uv_scale,
                thumb_rect.center() + src_to_screen_vec(0.0, lh) * uv_scale,
            ];
            let uvs = [
                pos2(0.0, 0.0),
                pos2(1.0, 0.0),
                pos2(1.0, 1.0),
                pos2(0.0, 1.0),
            ];
            let mut mesh = egui::Mesh::with_texture(view_tex.id());
            for i in 0..4 {
                mesh.vertices.push(egui::epaint::Vertex {
                    pos: pts[i],
                    uv: uvs[i],
                    color: Color32::WHITE,
                });
            }
            mesh.indices.extend_from_slice(&[0, 1, 2, 0, 2, 3]);
            painter.add(egui::Shape::mesh(mesh));
        }

        // 缩略图与画布同向（已随角度与翻转绘制），卡片坐标即屏幕偏移的等比缩放
        let center_screen = self.st.canvas_origin(canvas) + self.st.offset;
        let k = fit_s / zoom_logical;
        let screen_to_thumb = |p: Pos2| -> Pos2 {
            thumb_rect.center() + (p - center_screen) * k
        };

        let view_rect = canvas.shrink2(vec2(4.0, 4.0));
        let vr_pts = [
            screen_to_thumb(view_rect.min),
            screen_to_thumb(pos2(view_rect.max.x, view_rect.min.y)),
            screen_to_thumb(view_rect.max),
            screen_to_thumb(pos2(view_rect.min.x, view_rect.max.y)),
        ];
        let vr = Rect::from_points(&vr_pts).intersect(thumb_rect);

        let veil = Color32::from_black_alpha(if theme::is_dark() { 132 } else { 96 });
        if vr.min.y > thumb_rect.min.y + 0.5 {
            painter.rect_filled(
                Rect::from_min_max(thumb_rect.min, pos2(thumb_rect.max.x, vr.min.y)),
                CornerRadius::ZERO,
                veil,
            );
        }
        if vr.max.y < thumb_rect.max.y - 0.5 {
            painter.rect_filled(
                Rect::from_min_max(pos2(thumb_rect.min.x, vr.max.y), thumb_rect.max),
                CornerRadius::ZERO,
                veil,
            );
        }
        if vr.min.x > thumb_rect.min.x + 0.5 {
            painter.rect_filled(
                Rect::from_min_max(pos2(thumb_rect.min.x, vr.min.y), pos2(vr.min.x, vr.max.y)),
                CornerRadius::ZERO,
                veil,
            );
        }
        if vr.max.x < thumb_rect.max.x - 0.5 {
            painter.rect_filled(
                Rect::from_min_max(pos2(vr.max.x, vr.min.y), pos2(thumb_rect.max.x, vr.max.y)),
                CornerRadius::ZERO,
                veil,
            );
        }

        let resp = ui.interact(thumb_rect, Id::new("birdseye-drag-box"), Sense::click_and_drag());
        let hover_t = theme::anim_bool(
            ui.ctx(),
            Id::new("birdseye-hover"),
            resp.hovered() || resp.dragged(),
            theme::Motion::Fast,
        );

        if resp.dragged() {
            let delta_pt = ui.input(|i| i.pointer.delta());
            let screen_delta = delta_pt / k.max(1e-6);
            self.st.pan_by_delta(-screen_delta);
            ui.ctx().set_cursor_icon(CursorIcon::Grabbing);
        } else if resp.clicked() {
            if let Some(pos) = resp.interact_pointer_pos() {
                let target_on_screen = center_screen + (pos - thumb_rect.center()) / k.max(1e-6);
                self.st.pan_by_delta(view_rect.center() - target_on_screen);
            }
            ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
        } else if resp.hovered() {
            ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
        }

        // 高亮框：底层柔和深色托底保证浅色区域可见，上层 1.5px 白框保证深色区域清晰
        painter.rect_stroke(
            vr,
            CornerRadius::ZERO,
            Stroke::new(3.0, Color32::from_black_alpha((90.0 + 50.0 * hover_t) as u8)),
            StrokeKind::Middle,
        );
        painter.rect_stroke(
            vr,
            CornerRadius::ZERO,
            Stroke::new(1.5, Color32::from_white_alpha((235.0 + 20.0 * hover_t) as u8)),
            StrokeKind::Inside,
        );
        if hover_t > 0.01 {
            painter.rect_filled(
                vr.shrink(1.5),
                CornerRadius::ZERO,
                Color32::from_white_alpha((22.0 * hover_t) as u8),
            );
        }
    }

    fn draw_drop_overlay(&mut self, ui: &mut Ui, win_rect: Rect) {
        let hovered_files = ui.input(|i| i.raw.hovered_files.clone());
        let dropped_files = ui.input(|i| i.raw.dropped_files.clone());

        if !hovered_files.is_empty() {
            self.drop_active = true;
        } else {
            self.drop_active = false;
        }

        if !dropped_files.is_empty() {
            self.drop_active = false;
            let mut paths = Vec::new();
            for f in &dropped_files {
                if let Some(p) = &f.path {
                    paths.push(p.clone());
                }
            }
            if !paths.is_empty() {
                self.st.open_paths(paths);
            }
        }

        // 0.12s 淡入（退场同速），"减弱动态效果"下直接到位；
        // 颜色全部取当前主题的 palette（深色主题下不再弹出一块浅底深字）
        let a = theme::anim_bool(
            ui.ctx(),
            Id::new("drop-overlay"),
            self.drop_active,
            theme::Motion::Fast,
        );
        if a > 0.001 {
            let pal = theme::active_palette();
            let outer = win_rect.shrink(theme::space::M);
            ui.painter()
                .rect_filled(outer, RADIUS_PANEL, pal.paper.gamma_multiply(a));
            draw_dashed_rect(
                ui.painter(),
                outer.shrink(theme::space::S),
                14.0,
                10.0,
                RADIUS_PANEL.nw as f32,
                Stroke::new(2.0, pal.accent.gamma_multiply(a)),
            );

            let center = outer.center();
            ui.painter().circle_filled(
                center - vec2(0.0, theme::space::XL),
                theme::size::BUTTON_LG + theme::space::S,
                pal.accent_soft.gamma_multiply(a),
            );
            icons::draw(
                ui.painter(),
                Icon::FolderOpen,
                center - vec2(0.0, theme::space::XL),
                theme::size::BUTTON_LG,
                pal.accent.gamma_multiply(a),
            );
            ui.painter().text(
                center + vec2(0.0, theme::space::XL + theme::space::L),
                Align2::CENTER_CENTER,
                "松开打开",
                theme::font_heading(),
                pal.ink.gamma_multiply(a),
            );
            ui.painter().text(
                center + vec2(0.0, theme::space::XL * 3.0),
                Align2::CENTER_CENTER,
                "PSD · PSB · AI · PDF · EPS · 常见图片",
                theme::font_label(),
                pal.ink_soft.gamma_multiply(a),
            );
        }
    }

    fn draw_edge_escape_pill(&mut self, ctx: &egui::Context) {
        if self.modal_open() || ctx.text_edit_focused() {
            return;
        }
        let screen = ctx.content_rect();
        let hover = ctx.input(|i| i.pointer.hover_pos());
        if self.fullscreen {
            let in_band = hover.is_some_and(|p| {
                screen.contains(p) && (p.y < screen.min.y + 56.0 || p.y > screen.max.y - 56.0)
            });
            if !in_band {
                return;
            }
            egui::Area::new(Id::new("fullscreen-float-bar"))
                .order(egui::Order::Foreground)
                .anchor(Align2::CENTER_BOTTOM, vec2(0.0, -10.0))
                .show(ctx, |ui| {
                    Frame::new()
                        .fill(theme::active_palette().surface)
                        .stroke(Stroke::new(1.0, theme::active_palette().border_strong))
                        .corner_radius(theme::radius_pill(theme::size::BUTTON + 12.0))
                        .inner_margin(Margin::symmetric(
                            theme::space::M as i8,
                            theme::space::S as i8,
                        ))
                        .shadow(theme::active_palette().shadow_panel)
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = theme::space::S;
                                if widgets::Button::new("上一张")
                                    .variant(widgets::ButtonVariant::Secondary)
                                    .size(widgets::ButtonSize::Sm)
                                    .icon(Icon::ChevronLeft)
                                    .show(ui, Id::new("fs-bar-prev"))
                                    .clicked()
                                {
                                    self.st.prev();
                                }
                                if widgets::Button::new("下一张")
                                    .variant(widgets::ButtonVariant::Secondary)
                                    .size(widgets::ButtonSize::Sm)
                                    .icon(Icon::ChevronRight)
                                    .show(ui, Id::new("fs-bar-next"))
                                    .clicked()
                                {
                                    self.st.next();
                                }
                                if widgets::Button::new("适应窗口")
                                    .variant(widgets::ButtonVariant::Secondary)
                                    .size(widgets::ButtonSize::Sm)
                                    .icon(Icon::Fit)
                                    .show(ui, Id::new("fs-bar-fit"))
                                    .clicked()
                                {
                                    self.st.fit_to_window();
                                }
                                if widgets::Button::new("1:1")
                                    .variant(widgets::ButtonVariant::Secondary)
                                    .size(widgets::ButtonSize::Sm)
                                    .icon(Icon::ActualSize)
                                    .show(ui, Id::new("fs-bar-1to1"))
                                    .clicked()
                                {
                                    self.st.actual_size();
                                }
                                if widgets::Button::new("退出全屏 (F11)")
                                    .variant(widgets::ButtonVariant::Primary)
                                    .size(widgets::ButtonSize::Sm)
                                    .icon(Icon::FullscreenExit)
                                    .show(ui, Id::new("fs-bar-exit"))
                                    .clicked()
                                {
                                    self.fullscreen = false;
                                    ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(false));
                                }
                            });
                        });
                });
        } else if self.clean_mode {
            let in_band = hover.is_some_and(|p| {
                screen.contains(p) && p.y < screen.min.y + 40.0
            });
            if !in_band {
                return;
            }
            egui::Area::new(Id::new("clean-mode-float-bar"))
                .order(egui::Order::Foreground)
                .anchor(Align2::CENTER_TOP, vec2(0.0, 8.0))
                .show(ctx, |ui| {
                    if widgets::Button::new("退出纯净看图 (Shift+H / Esc)")
                        .variant(widgets::ButtonVariant::Primary)
                        .size(widgets::ButtonSize::Sm)
                        .icon(Icon::EyeOff)
                        .show(ui, Id::new("clean-bar-exit"))
                        .clicked()
                    {
                        self.clean_mode = false;
                    }
                });
        }
    }

    /// 有模态对话框打开时，画布不响应滚轮 / 右键 / 中键 / 双击 / 拖拽。
    /// （egui::Modal 只拦点击与悬停，滚轮和原始按键事件仍会进来。）
    pub fn open_update_check(&mut self) {
        self.update.open = true;
        let feed = kakaview_core::updater::configured_feed(&self.st.config.update_feed_url);
        self.update.start_check(feed);
    }

    fn modal_open(&self) -> bool {
        self.assoc_open
            || self.settings_open
            || self.about_open
            || self.update.open
            || self.st.show_help
            || self.st.png_export_target.is_some()
            || self.st.rename_target.is_some()
            || self.st.rotate_save_confirm
            || self.st.pdf_password_target.is_some()
            || !self.st.pending_delete_paths.is_empty()
            || self.st.png_export_preparing
            || self.tag_edit_path.is_some()
    }

    /// 画布剪贴板（复制图片 / 粘贴）与弹窗、页码跳转、菜单及文本输入互斥的统一判定。
    fn canvas_clipboard_blocked(&self, ctx: &egui::Context) -> bool {
        ctx.text_edit_focused()
            || self.modal_open()
            || self.st.goto_page_open
            || self.canvas_ctx_menu_open
            || egui::Popup::is_any_open(ctx)
            || widgets::menu_keyboard_active(ctx)
    }
}

fn pan_modifier_active(ui: &Ui) -> bool {
    ui.input(|i| i.key_down(egui::Key::Space))
}

#[cfg(windows)]
fn windows_lbutton_down() -> bool {
    unsafe {
        windows::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState(0x01) & (0x8000u16 as i16)
            != 0
    }
}

#[cfg(not(windows))]
fn windows_lbutton_down() -> bool {
    true
}

fn load_logo_rgba() -> Option<image::RgbaImage> {
    Some(
        image::load_from_memory(include_bytes!("../assets/kakaview-logo.png"))
            .ok()?
            .to_rgba8(),
    )
}

fn load_brand_texture(ctx: &egui::Context) -> Option<TextureHandle> {
    let img = load_logo_rgba()?;
    let ci = egui::ColorImage::from_rgba_unmultiplied(
        [img.width() as usize, img.height() as usize],
        img.as_raw(),
    );
    Some(ctx.load_texture(
        "kakaview-brand-logo",
        ci,
        egui::TextureOptions::LINEAR,
    ))
}

fn toolbar_bar_near_point(app: &KakaViewApp, pos: Pos2, rect: Rect) -> bool {
    if !app.st.has_files() || app.clean_mode || app.fullscreen {
        return false;
    }
    let toolbar_shown = app.st.toolbar_pinned
        || (app.toolbar_active_until > 0.0 && app.last_time_s < app.toolbar_active_until);
    if !toolbar_shown {
        return false;
    }
    let center_x = rect.center().x;
    (pos.x - center_x).abs() < 310.0 && pos.y > rect.max.y - 80.0
}

fn menu_frame() -> Frame {
    let palette = theme::active_palette();
    Frame::new()
        .fill(palette.surface)
        .stroke(Stroke::new(1.0, palette.border_strong))
        .corner_radius(RADIUS_PANEL)
        .inner_margin(Margin::symmetric(6, 6))
        .shadow(palette.shadow_panel)
}

/// 省略号截断，返回可直接绘制的 galley（用 `painter.galley` / `galley_with_override_text_color` 上色）。
///
/// 排版颜色固定用 `Color32::PLACEHOLDER`：量宽与最终绘制共用同一个 galley（颜色会进 galley 缓存
/// key，旧写法量宽用 INK、绘制用实际颜色，等于每段文字排两遍）。截断时也不再对每个候选前缀重新
/// 排版（窗口缩放时每个候选都是新字符串 → 每帧约 6 次 cache miss），而是直接读整串 galley 的字形
/// 坐标定位切点，最后只排一次「前缀…」。
fn ellipsize_galley(
    painter: &egui::Painter,
    text: &str,
    font: FontId,
    max_w: f32,
) -> std::sync::Arc<egui::Galley> {
    if max_w <= 12.0 {
        return painter.layout_no_wrap(String::new(), font, Color32::PLACEHOLDER);
    }
    let full = painter.layout_no_wrap(text.to_string(), font.clone(), Color32::PLACEHOLDER);
    if full.size().x <= max_w {
        return full;
    }
    // 留出 2px 余量防止抗锯齿边界略微超宽（与旧实现一致）
    let limit = max_w - 2.0;
    let chars: Vec<char> = text.chars().collect();
    // 单行、字形与字符一一对应、且从左到右排版时，字形右边界单调递增，可直接在整串 galley 上二分切点。
    let row = full.rows.first().filter(|_| full.rows.len() == 1);
    let glyph_ltr = row
        .map(|r| {
            r.glyphs.len() == chars.len() && r.glyphs.windows(2).all(|w| w[0].pos.x <= w[1].pos.x)
        })
        .unwrap_or(false);
    let ellipsis_w = painter
        .layout_no_wrap("…".to_string(), font.clone(), Color32::PLACEHOLDER)
        .size()
        .x;
    // 两个分支都会给 lo 赋值，所以不需要初值。
    let mut lo;
    if let (true, Some(row)) = (glyph_ltr, row) {
        let x0 = row.pos.x;
        // 第一个右边界超出（可用宽度 - 省略号宽度）的字形下标 = 可以保留的字形数
        let (mut a, mut b) = (0usize, row.glyphs.len());
        while a < b {
            let mid = (a + b) / 2;
            if x0 + row.glyphs[mid].max_x() <= limit - ellipsis_w {
                a = mid + 1;
            } else {
                b = mid;
            }
        }
        lo = a;
    } else {
        // 多行 / 从右到左：退回按前缀长度二分（每个候选都重新排版）。
        let (mut a, mut b) = (0usize, chars.len());
        while a < b {
            let mid = (a + b + 1) / 2;
            let candidate: String = chars[..mid].iter().collect();
            let w = painter
                .layout_no_wrap(format!("{candidate}…"), font.clone(), Color32::PLACEHOLDER)
                .size()
                .x;
            if w <= limit {
                a = mid;
            } else {
                b = mid - 1;
            }
        }
        lo = a;
    }
    // 字形坐标是像素对齐的，字距 / 连字也可能让「前缀…」比估算略宽：验证一次，不够再逐字回退。
    loop {
        let prefix: String = chars[..lo].iter().collect();
        let galley =
            painter.layout_no_wrap(format!("{prefix}…"), font.clone(), Color32::PLACEHOLDER);
        if lo == 0 || galley.size().x <= limit {
            return galley;
        }
        lo -= 1;
    }
}

/// 省略号截断，返回字符串。签名与结果保持不变（缩略图等调用方无需改动）。
fn ellipsize_text(painter: &egui::Painter, text: &str, font: FontId, max_w: f32) -> String {
    ellipsize_galley(painter, text, font, max_w)
        .text()
        .to_owned()
}

fn lerp_color(a: Color32, b: Color32, t: f32) -> Color32 {
    let t = t.clamp(0.0, 1.0);
    let l = |x: u8, y: u8| (x as f32 + (y as f32 - x as f32) * t).round() as u8;
    Color32::from_rgb(l(a.r(), b.r()), l(a.g(), b.g()), l(a.b(), b.b()))
}

fn draw_dashed_rect(
    painter: &egui::Painter,
    rect: Rect,
    dash: f32,
    gap: f32,
    radius: f32,
    stroke: Stroke,
) {
    let segs: Vec<(Pos2, Pos2)> = vec![
        (
            pos2(rect.min.x + radius, rect.min.y),
            pos2(rect.max.x - radius, rect.min.y),
        ),
        (
            pos2(rect.max.x, rect.min.y + radius),
            pos2(rect.max.x, rect.max.y - radius),
        ),
        (
            pos2(rect.max.x - radius, rect.max.y),
            pos2(rect.min.x + radius, rect.max.y),
        ),
        (
            pos2(rect.min.x, rect.max.y - radius),
            pos2(rect.min.x, rect.min.y + radius),
        ),
    ];
    for (a, b) in segs {
        draw_dashed_line(painter, a, b, dash, gap, stroke);
    }
    let corners = [
        (
            pos2(rect.min.x + radius, rect.min.y + radius),
            std::f32::consts::PI,
            1.5 * std::f32::consts::PI,
        ),
        (
            pos2(rect.max.x - radius, rect.min.y + radius),
            1.5 * std::f32::consts::PI,
            std::f32::consts::TAU,
        ),
        (
            pos2(rect.max.x - radius, rect.max.y - radius),
            0.0,
            std::f32::consts::FRAC_PI_2,
        ),
        (
            pos2(rect.min.x + radius, rect.max.y - radius),
            std::f32::consts::FRAC_PI_2,
            std::f32::consts::PI,
        ),
    ];
    for (c, a0, a1) in corners {
        let mut pts = Vec::new();
        for i in 0..=8 {
            let a = a0 + (a1 - a0) * i as f32 / 8.0;
            pts.push(pos2(c.x + a.cos() * radius, c.y + a.sin() * radius));
        }
        painter.add(eframe::egui::Shape::line(pts, stroke));
    }
}

fn draw_dashed_line(
    painter: &egui::Painter,
    a: Pos2,
    b: Pos2,
    dash: f32,
    gap: f32,
    stroke: Stroke,
) {
    let total = (b - a).length();
    if total <= 0.01 {
        return;
    }
    let dir = (b - a) / total;
    let step = dash + gap;
    let n = (total / step).ceil() as usize;
    for i in 0..n {
        let s0 = i as f32 * step;
        let s1 = (s0 + dash).min(total);
        if s0 < total {
            painter.line_segment([a + dir * s0, a + dir * s1], stroke);
        }
    }
}

const ESC_HELD_DATA_KEY: &str = "kv-esc-held-by-raw-hook";
const ESC_FULLSCREEN_SYNC_SKIP_KEY: &str = "kv-fs-exit-sync-skip";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EscAction {
    MenuStep,
    CloseAssoc,
    CloseHelp,
    CloseAbout,
    CloseUpdate,
    CloseSettings,
    ClosePdfPassword,
    CloseRotateSave,
    CloseRename,
    CancelPendingDelete,
    CancelPngExport,
    IgnorePngPreparing,
    CloseGotoPage,
    ExitThumbSearch,
    CancelTagBatchEdit,
    CancelTagAdd,
    ReleaseFocus,
    StopSlideshow,
    ExitCleanMode,
    ExitFullscreen,
    CloseInfoPanel,
    CloseThumbPanel,
    CloseToHome,
    CloseWindow,
}

#[derive(Clone, Copy, Debug, Default)]
struct EscLayers {
    menu_open: bool,
    assoc_open: bool,
    show_help: bool,
    about_open: bool,
    update_open: bool,
    settings_open: bool,
    pdf_password_open: bool,
    rotate_save_confirm: bool,
    rename_open: bool,
    pending_delete: bool,
    png_export_open: bool,
    png_export_preparing: bool,
    goto_page_open: bool,
    thumb_search_focused: bool,
    tag_edit_active: bool,
    tag_add_active: bool,
    widget_focused: bool,
    slideshow_active: bool,
    clean_mode: bool,
    fullscreen: bool,
    info_open: bool,
    thumb_open: bool,
    back_home: bool,
}

fn choose_esc_action(l: EscLayers) -> EscAction {
    if l.menu_open {
        EscAction::MenuStep
    } else if l.assoc_open {
        EscAction::CloseAssoc
    } else if l.show_help {
        EscAction::CloseHelp
    } else if l.about_open {
        EscAction::CloseAbout
    } else if l.update_open {
        EscAction::CloseUpdate
    } else if l.settings_open {
        EscAction::CloseSettings
    } else if l.pdf_password_open {
        EscAction::ClosePdfPassword
    } else if l.rotate_save_confirm {
        EscAction::CloseRotateSave
    } else if l.rename_open {
        EscAction::CloseRename
    } else if l.pending_delete {
        EscAction::CancelPendingDelete
    } else if l.png_export_open {
        EscAction::CancelPngExport
    } else if l.png_export_preparing {
        EscAction::IgnorePngPreparing
    } else if l.goto_page_open {
        EscAction::CloseGotoPage
    } else if l.thumb_search_focused {
        EscAction::ExitThumbSearch
    } else if l.tag_edit_active {
        EscAction::CancelTagBatchEdit
    } else if l.tag_add_active {
        EscAction::CancelTagAdd
    } else if l.widget_focused {
        EscAction::ReleaseFocus
    } else if l.slideshow_active {
        EscAction::StopSlideshow
    } else if l.clean_mode {
        EscAction::ExitCleanMode
    } else if l.fullscreen {
        EscAction::ExitFullscreen
    } else if l.info_open {
        EscAction::CloseInfoPanel
    } else if l.thumb_open {
        EscAction::CloseThumbPanel
    } else if l.back_home {
        EscAction::CloseToHome
    } else {
        EscAction::CloseWindow
    }
}

/// egui-winit 推入的事件 `repeat` 恒为 false（要等 begin_pass 才推算），而按下事件被拦截后
/// egui 的 keys_down 也无法识别连发，所以这里自行跟踪按住状态：一次按住只触发一次分层退出。
/// 带 Ctrl/Alt/Shift 修饰键的 Escape（如系统 Alt+Esc）不拦截、原样放行。
fn scan_escape_events(events: &mut Vec<egui::Event>, initial_held: bool) -> (bool, bool) {
    let mut held = initial_held;
    let mut trigger = false;
    for ev in events.iter() {
        match ev {
            egui::Event::WindowFocused(false) => held = false,
            egui::Event::Key {
                key: egui::Key::Escape,
                pressed,
                repeat,
                modifiers,
                ..
            } => {
                if *pressed {
                    if modifiers.is_none() {
                        if !held && !*repeat {
                            trigger = true;
                        }
                        held = true;
                    }
                } else {
                    held = false;
                }
            }
            _ => {}
        }
    }
    if held || trigger {
        events.retain(|e| {
            !matches!(
                e,
                egui::Event::Key {
                    key: egui::Key::Escape,
                    pressed: true,
                    ..
                }
            )
        });
    }
    (held, trigger)
}

impl eframe::App for KakaViewApp {
    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        let color = theme::active_palette().paper;
        [
            color.r() as f32 / 255.0,
            color.g() as f32 / 255.0,
            color.b() as f32 / 255.0,
            1.0,
        ]
    }

    fn raw_input_hook(&mut self, ctx: &egui::Context, raw_input: &mut egui::RawInput) {
        if let Some(mut qa) = self.qa.take() {
            qa.step(self, ctx, raw_input);
            self.qa = Some(qa);
        }
        if self.st.suppress_drag_until_release || self.st.post_ole_release_pending {
            if !windows_lbutton_down() {
                self.st.suppress_drag_until_release = false;
                self.st.post_ole_release_pending = false;
                let pos = raw_input
                    .events
                    .iter()
                    .rev()
                    .find_map(|e| match e {
                        egui::Event::PointerMoved(p) => Some(*p),
                        egui::Event::PointerButton { pos, .. } => Some(*pos),
                        _ => None,
                    })
                    .unwrap_or(pos2(0.0, 0.0));
                raw_input.events.push(egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::NONE,
                });
            }
        }

        // Esc 分层退出在原始事件进入 egui begin_pass 之前统一处理，并移除 Escape 按下事件，
        // 防止 Popup / Modal / logic 在同一个 Escape 上重复响应导致一次连退多层。
        let prev_esc_held = ctx
            .data(|d| d.get_temp::<bool>(Id::new(ESC_HELD_DATA_KEY)))
            .unwrap_or(false);
        let (esc_held, esc_trigger) = scan_escape_events(&mut raw_input.events, prev_esc_held);
        ctx.data_mut(|d| d.insert_temp(Id::new(ESC_HELD_DATA_KEY), esc_held));
        if esc_trigger {
            let focused_id = ctx.memory(|m| m.focused());
            let layers = EscLayers {
                menu_open: self.canvas_ctx_menu_open
                    || egui::Popup::is_any_open(ctx)
                    || widgets::menu_keyboard_active(ctx),
                assoc_open: self.assoc_open,
                show_help: self.st.show_help,
                about_open: self.about_open,
                update_open: self.update.open,
                settings_open: self.settings_open,
                pdf_password_open: self.st.pdf_password_target.is_some(),
                rotate_save_confirm: self.st.rotate_save_confirm,
                rename_open: self.st.rename_target.is_some(),
                pending_delete: !self.st.pending_delete_paths.is_empty(),
                png_export_open: self.st.png_export_target.is_some(),
                png_export_preparing: self.st.png_export_preparing,
                goto_page_open: self.st.goto_page_open,
                thumb_search_focused: focused_id == Some(Id::new("thumb_search_input")),
                tag_edit_active: self.tag_edit_path.is_some(),
                tag_add_active: ctx
                    .data(|d| d.get_temp::<Option<PathBuf>>(Id::new("info-tag-add-path")))
                    .flatten()
                    .is_some(),
                widget_focused: focused_id.is_some(),
                slideshow_active: self.st.slideshow_active,
                clean_mode: self.clean_mode,
                fullscreen: self.fullscreen,
                info_open: self.st.info_open,
                thumb_open: self.st.thumb_open,
                back_home: self.st.config.esc_home_behavior
                    == config::EscHomeBehavior::BackHome
                    && self.st.current_path().is_some(),
            };
            match choose_esc_action(layers) {
                EscAction::MenuStep => {
                    if !widgets::menu_esc_step(ctx) {
                        self.canvas_ctx_menu_open = false;
                        widgets::close_all_menus(ctx);
                    }
                }
                EscAction::CloseAssoc => {
                    self.assoc_open = false;
                    self.assoc_confirm_unreg = false;
                }
                EscAction::CloseHelp => self.st.show_help = false,
                EscAction::CloseAbout => self.about_open = false,
                EscAction::CloseUpdate => self.update.open = false,
                EscAction::CloseSettings => self.settings_open = false,
                EscAction::ClosePdfPassword => {
                    ctx.data_mut(|d| d.remove_temp::<bool>(Id::new("pdf-pw-focused")));
                    ctx.memory_mut(|m| m.stop_text_input());
                    self.st.cancel_pdf_password();
                }
                EscAction::CloseRotateSave => self.st.rotate_save_confirm = false,
                EscAction::CloseRename => {
                    self.st.rename_target = None;
                    ctx.data_mut(|d| d.remove_temp::<bool>(Id::new("rename-focused")));
                    ctx.memory_mut(|m| m.stop_text_input());
                }
                EscAction::CancelPendingDelete => self.st.cancel_pending_delete(),
                EscAction::CancelPngExport => {
                    ctx.memory_mut(|m| m.stop_text_input());
                    self.st.cancel_png_export();
                }
                EscAction::IgnorePngPreparing => {
                    self.st.toast("正在准备导出，请稍候…");
                }
                EscAction::CloseGotoPage => {
                    self.st.goto_page_open = false;
                    ctx.memory_mut(|m| m.stop_text_input());
                }
                EscAction::ExitThumbSearch => {
                    self.st.focus_thumb_search = false;
                    if !self.st.search_query.is_empty() {
                        self.st.set_search_query(String::new());
                    }
                    ctx.memory_mut(|m| m.stop_text_input());
                }
                EscAction::CancelTagBatchEdit => {
                    self.tag_edit_path = None;
                    ctx.data_mut(|d| {
                        d.insert_temp(Id::new("info-tag-batch-focused"), false);
                    });
                    ctx.memory_mut(|m| m.stop_text_input());
                }
                EscAction::CancelTagAdd => {
                    ctx.data_mut(|d| {
                        d.insert_temp(Id::new("info-tag-add-path"), None::<PathBuf>);
                        d.insert_temp(Id::new("info-tag-add-draft"), String::new());
                        d.insert_temp(Id::new("info-tag-add-focus-once"), false);
                    });
                    ctx.memory_mut(|m| m.stop_text_input());
                }
                EscAction::ReleaseFocus => {
                    ctx.memory_mut(|m| m.stop_text_input());
                }
                EscAction::StopSlideshow => self.st.slideshow_active = false,
                EscAction::ExitCleanMode => self.clean_mode = false,
                EscAction::ExitFullscreen => {
                    self.fullscreen = false;
                    ctx.data_mut(|d| d.insert_temp(Id::new(ESC_FULLSCREEN_SYNC_SKIP_KEY), true));
                    ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(false));
                }
                EscAction::CloseInfoPanel => {
                    ctx.memory_mut(|m| m.stop_text_input());
                    self.st.set_info_panel(false, ctx.content_rect().width());
                }
                EscAction::CloseThumbPanel => {
                    ctx.memory_mut(|m| m.stop_text_input());
                    self.st.set_thumb_panel(false, ctx.content_rect().width());
                }
                EscAction::CloseToHome => self.st.close_to_home(),
                EscAction::CloseWindow => {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
            }
        }

        // 真实键盘 Ctrl+C / Ctrl+Shift+C / Ctrl+V：egui-winit 把 Ctrl+C（含 Ctrl+Shift+C）
        // 转成不带修饰键的 Event::Copy，且剪贴板只有图片时 Ctrl+V 不产生任何 Event::Paste。
        // QA 模拟的 Key::C 走 state.handle_shortcuts 原路径，Key::V 由下方统一执行一次粘贴。
        let can_handle_clipboard = !self.canvas_clipboard_blocked(ctx);
        if can_handle_clipboard {
            let has_copy_event = raw_input.events.iter().any(|e| matches!(e, egui::Event::Copy));
            let has_paste_event = raw_input.events.iter().any(|e| matches!(e, egui::Event::Paste(_)));

            if has_copy_event {
                let shift = raw_input.modifiers.shift
                    || ctx.input(|i| i.modifiers.shift)
                    || raw_input.events.iter().any(|e| {
                        matches!(
                            e,
                            egui::Event::Key {
                                key: egui::Key::C,
                                modifiers,
                                ..
                            } if modifiers.shift && modifiers.ctrl
                        )
                    });
                raw_input.events.retain(|e| !matches!(e, egui::Event::Copy));
                if shift {
                    if let Some(p) = self.st.current_path().map(Path::to_path_buf) {
                        match crate::platform::copy_text_to_clipboard(&p.to_string_lossy()) {
                            Ok(()) => self.st.toast("已复制文件路径"),
                            Err(e) => self.st.toast_error(e),
                        }
                    } else {
                        self.st.toast("当前没有可复制的文件路径");
                    }
                } else if self.st.current_path().is_some() {
                    self.st.copy_image_async();
                }
            }

            // 文本输入框聚焦时保留 Event::Paste 给 TextEdit；其余场景由 logic() 消费原生计数执行一次粘贴，
            // 避免剪贴板带文本路径时 Event::Paste 与原生 Ctrl+V 重复粘贴两次。
            if has_paste_event {
                raw_input.events.retain(|e| !matches!(e, egui::Event::Paste(_)));
                window_shell::take_native_paste_chords();
                self.st.paste_clipboard();
            }
        }

        // 加载期双击识别：只把「450ms 内、8px 内的第二次真实画布按下」判为双击并吞掉这一次按下，
        // 第一次按下与普通单击/平移的按下/移动/抬起事件原样保留。
        let in_loading_dbl_zone = |pos: Pos2| {
            pos.y > top_overlay_top(self.fullscreen) + 36.0
                && pos.y < ctx.content_rect().max.y - 90.0
                && !self.point_over_ui_chrome(ctx, pos)
        };
        let loading_presses: Vec<Pos2> = if self.st.has_files() && self.st.view.is_none() {
            raw_input
                .events
                .iter()
                .filter_map(|ev| match ev {
                    egui::Event::PointerButton {
                        pos,
                        button: egui::PointerButton::Primary,
                        pressed: true,
                        ..
                    } if in_loading_dbl_zone(*pos) => Some(*pos),
                    _ => None,
                })
                .collect()
        } else {
            self.loading_press_track = None;
            Vec::new()
        };
        let mut dbl_press_pos: Option<Pos2> = None;
        for pos in loading_presses {
            let now = Instant::now();
            let is_second = self.loading_press_track.is_some_and(|(prev_pos, prev_t)| {
                prev_t.elapsed() < Duration::from_millis(450)
                    && (pos - prev_pos).length() < 8.0
            });
            if is_second {
                self.pending_dblclick = Some((pos, now));
                self.loading_press_track = None;
                dbl_press_pos = Some(pos);
            } else {
                self.loading_press_track = Some((pos, now));
            }
        }
        if let Some(target_pos) = dbl_press_pos {
            let mut removed_one = false;
            raw_input.events.retain(|ev| {
                if !removed_one {
                    if let egui::Event::PointerButton {
                        pos,
                        button: egui::PointerButton::Primary,
                        pressed: true,
                        ..
                    } = ev
                    {
                        if (*pos - target_pos).length_sq() < 0.01 {
                            removed_one = true;
                            return false;
                        }
                    }
                }
                true
            });
        }

        if widgets::swallow_menu_outside_press(ctx, raw_input) {
            self.canvas_ctx_menu_open = false;
            widgets::close_all_menus(ctx);
            widgets::mark_ctx_menu_open(ctx, false);
        }
        widgets::handle_menu_arrows_raw(ctx, raw_input);
    }

    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        let native_pastes = window_shell::take_native_paste_chords();
        if native_pastes > 0 && !self.canvas_clipboard_blocked(ctx) {
            self.st.paste_clipboard();
        }
        if self.qa.is_some() {
            let shots: Vec<std::sync::Arc<egui::ColorImage>> = ctx.input(|i| {
                i.events
                    .iter()
                    .filter_map(|e| match e {
                        egui::Event::Screenshot { image, .. } => Some(image.clone()),
                        _ => None,
                    })
                    .collect()
            });
            if let Some(mut qa) = self.qa.take() {
                for img in &shots {
                    qa.on_screenshot(img, self, ctx);
                }
                self.qa = Some(qa);
            }
        }

        self.sync_window_state(ctx);

        if let Some(manifest) = self.update.drain(env!("CARGO_PKG_VERSION")) {
            let already_prompted = self.update_notified;
            self.update_notified = true;
            if !already_prompted || self.update.open {
                self.update.open = true;
                self.st.toast_accent(format!("发现新版本 {}", manifest.version));
            }
        }
        if self.update.busy() {
            ctx.request_repaint_after(Duration::from_millis(100));
        }

        // 菜单打开时的键盘导航（↑↓ 选兄弟项、→ 展开子菜单、← 收起子菜单、Enter 激活由 egui 焦点处理）
        widgets::handle_menu_keyboard(ctx, self.canvas_ctx_menu_open);

        let shift_h_pressed = ctx.input(|i| {
            i.events.iter().any(|e| {
                matches!(e, egui::Event::Key { key: egui::Key::H, pressed: true, repeat, modifiers, .. } if modifiers.shift && !modifiers.ctrl && !modifiers.alt && !repeat)
            })
        });
        if shift_h_pressed
            && !ctx.text_edit_focused()
            && !self.modal_open()
            && !widgets::menu_keyboard_active(ctx)
        {
            self.clean_mode = !self.clean_mode;
            if !self.clean_mode {
                self.toolbar_active_until = ctx.input(|i| i.time as f64) + 2.0;
                self.st.hud_last_action = None;
            } else {
                self.st.toast("纯净看图：按 Esc 或 Shift+H 退出（鼠标移至屏幕顶部可退出）");
            }
        }

        let focus_on_widget = ctx
            .memory(|m| m.focused())
            .is_some_and(|id| id != Id::new("canvas-area"));

        // 空格：按住 + 鼠标拖动 = 平移画布；短按一下松开（未拖动）= 下一张（Shift+空格上一张）
        // 焦点在按钮上时把空格留给按钮点击，避免与触发按钮双触发。
        if focus_on_widget {
            self.space_press_start = None;
            self.space_used_for_pan = false;
        }
        if !self.modal_open()
            && !ctx.text_edit_focused()
            && !focus_on_widget
            && !widgets::menu_keyboard_active(ctx)
        {
            let space_down = ctx.input(|i| i.key_down(egui::Key::Space));
            if space_down {
                if self.space_press_start.is_none() {
                    self.space_press_start = Some(Instant::now());
                    self.space_used_for_pan = false;
                }
                if self.st.panning_active {
                    self.space_used_for_pan = true;
                }
            } else if self.space_press_start.take().is_some() {
                if !self.space_used_for_pan {
                    if ctx.input(|i| i.modifiers.shift) {
                        self.st.prev();
                    } else {
                        self.st.next();
                    }
                }
                self.space_used_for_pan = false;
            }
        }
        if self.modal_open() {
            self.space_press_start = None;
            self.space_used_for_pan = false;
        }

        // 打开设置 / 关于 / 关联 / 帮助弹窗时退出幻灯片放映，避免弹窗背后自动切图。
        if (self.settings_open || self.about_open || self.assoc_open || self.st.show_help)
            && self.st.slideshow_active
        {
            self.st.slideshow_active = false;
        }
        if self.modal_open() || self.canvas_ctx_menu_open {
            self.st.slideshow_last_tick = Instant::now();
            ctx.request_repaint_after(Duration::from_millis(300));
        }
        self.st.tick_slideshow(ctx);
        self.st.tick_hi_res_rerender(ctx);
        if self.st.engine.has_work_in_progress() {
            ctx.request_repaint_after(Duration::from_millis(16));
        }
        if self.st.meta_dirty {
            self.st.meta_dirty = false;
            self.cached_file_meta = None;
            self.cached_exif = None;
        }
        self.update_window_title(ctx);
        if self.fullscreen != self.last_fullscreen_for_level {
            self.last_fullscreen_for_level = self.fullscreen;
            self.applied_window_on_top = !self.window_on_top;
        }
        if self.window_on_top != self.applied_window_on_top {
            self.applied_window_on_top = self.window_on_top;
            ctx.send_viewport_cmd(egui::ViewportCommand::WindowLevel(if self.window_on_top {
                egui::WindowLevel::AlwaysOnTop
            } else {
                egui::WindowLevel::Normal
            }));
        }

        // 处理来自资源管理器/其他双击的第二实例投递的文件：同一轮合并后一次打开
        let mut ipc_all_paths: Vec<PathBuf> = Vec::new();
        let mut ipc_received = false;
        while let Ok(paths) = self.ipc_rx.try_recv() {
            ipc_received = true;
            ipc_all_paths.extend(paths);
        }
        if ipc_received {
            if !ipc_all_paths.is_empty() {
                self.st.open_external_paths(ipc_all_paths);
            }
            if let Some(h) = self.hwnd {
                unsafe {
                    use windows::Win32::UI::WindowsAndMessaging::{
                        IsIconic, SW_RESTORE, SetForegroundWindow, ShowWindow,
                    };
                    if IsIconic(h).as_bool() {
                        let _ = ShowWindow(h, SW_RESTORE);
                    }
                    let _ = SetForegroundWindow(h);
                }
            }
            ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
        }

        self.st.drain_results(ctx);
        self.maximized = ctx.input(|i| i.viewport().maximized.unwrap_or(false));
        // raw_input_hook 里 Esc 退出全屏发出的命令在帧末才由 winit 应用，本帧不能被旧的 viewport 状态覆盖回去。
        let skip_fs_sync = ctx
            .data_mut(|d| d.remove_temp::<bool>(Id::new(ESC_FULLSCREEN_SYNC_SKIP_KEY)))
            .unwrap_or(false);
        if !skip_fs_sync {
            self.fullscreen = ctx.input(|i| i.viewport().fullscreen.unwrap_or(false));
        }

        // 全屏 / 幻灯片放映闲置 2.5s 自动隐藏光标；移动、按键或退出时立即恢复。
        let pointer_active = ctx.input(|i| {
            i.pointer.delta().length_sq() > 0.0
                || i.pointer.any_down()
                || i.pointer.any_pressed()
                || i.pointer.any_released()
                || i.pointer.any_click()
                || i.events.iter().any(|e| {
                    matches!(e, egui::Event::PointerMoved(_) | egui::Event::MouseWheel { .. })
                })
        });
        if pointer_active {
            self.last_pointer_move_time = Instant::now();
        }
        let want_cursor_hidden = (self.fullscreen || self.st.slideshow_active)
            && !self.modal_open()
            && self.last_pointer_move_time.elapsed() >= Duration::from_millis(2500);
        if want_cursor_hidden != self.cursor_hidden_by_app {
            self.cursor_hidden_by_app = want_cursor_hidden;
            ctx.send_viewport_cmd(egui::ViewportCommand::CursorVisible(!want_cursor_hidden));
        }

        if self.st.canvas_bg == CanvasBg::Glass {
            self.st.canvas_bg = CanvasBg::Ambient;
        }
        let ambient_enabled = matches!(self.st.canvas_bg, CanvasBg::Glass | CanvasBg::Ambient);
        if ambient_enabled {
            let (cur_path, amb_src) = self.st.ambient_source();
            self.ambient.sync_with_view(
                true,
                amb_src.as_ref(),
                cur_path.as_deref(),
                &self.st.config.recents,
            );
        } else {
            self.ambient.stop_activity();
        }
        if self.gs_install_pending {
            self.tick_gs_install(ctx);
        }

        let cursor_rel = ctx.input(|i| i.pointer.hover_pos()).and_then(|p| {
            if self.last_canvas_rect.contains(p) {
                Some(p - self.st.canvas_origin(self.last_canvas_rect))
            } else {
                None
            }
        });
        if self.st.show_help {
            // 使用说明开着时：F1 / / / ? 再按一次关闭帮助，其余画布快捷键不穿透。
            if ctx.input(|i| {
                i.key_pressed(egui::Key::Slash)
                    || i.key_pressed(egui::Key::Questionmark)
                    || i.key_pressed(egui::Key::F1)
            }) {
                self.st.show_help = false;
            }
        } else if !self.modal_open() {
            // 无弹窗遮挡时处理画布快捷键（弹窗判定统一走 modal_open）。
            let menu_or_goto_blocked = self.canvas_ctx_menu_open
                || widgets::menu_keyboard_active(ctx)
                || self.st.goto_page_open
                || egui::Popup::is_any_open(ctx);
            if !ctx.text_edit_focused() && !menu_or_goto_blocked {
                let ctrl_shift_c = ctx.input_mut(|i| {
                    i.consume_key(
                        egui::Modifiers { ctrl: true, shift: true, ..egui::Modifiers::NONE },
                        egui::Key::C,
                    )
                });
                if ctrl_shift_c {
                    if let Some(p) = self.st.current_path().map(Path::to_path_buf) {
                        match crate::platform::copy_text_to_clipboard(&p.to_string_lossy()) {
                            Ok(()) => self.st.toast("已复制文件路径"),
                            Err(e) => self.st.toast_error(e),
                        }
                    }
                }
                let ctrl_r = ctx.input_mut(|i| {
                    i.consume_key(egui::Modifiers::CTRL, egui::Key::R)
                });
                if ctrl_r {
                    self.st.reload_directory();
                }
                let ctrl_z = ctx.input_mut(|i| {
                    i.consume_key(egui::Modifiers::CTRL, egui::Key::Z)
                });
                if ctrl_z {
                    self.st.undo_last_action();
                }
            }
            if ctx.text_edit_focused() {
                // 文本框聚焦时 Ctrl+W 留给输入框/系统习惯，不穿透成 close_to_home 关掉当前图片。
                ctx.input_mut(|i| {
                    i.consume_key(egui::Modifiers::CTRL, egui::Key::W);
                });
            }
            self.st.handle_shortcuts(
                ctx,
                &mut self.fullscreen,
                cursor_rel,
                self.canvas_ctx_menu_open || widgets::menu_keyboard_active(ctx),
            );
            // 打开使用说明（F1 常被截图软件全局占用，同时支持 / 与 ?）
            if !menu_or_goto_blocked
                && !ctx.text_edit_focused()
                && ctx.input(|i| {
                    i.key_pressed(egui::Key::F1)
                        || i.key_pressed(egui::Key::Slash)
                        || i.key_pressed(egui::Key::Questionmark)
                })
            {
                self.st.show_help = true;
            }
        }

    }

    fn ui(&mut self, ui: &mut Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        let win_rect = ui.max_rect();

        match self.st.canvas_bg {
            CanvasBg::Glass | CanvasBg::Ambient => {
                self.ambient.paint(ui, win_rect, self.st.config.ui_theme);
            }
            CanvasBg::White => {
                let (_, dark_t) = Self::xfade_palette(&ctx);
                let fill = Self::lerp_color(
                    Color32::WHITE,
                    theme::palette(config::UiTheme::Dark).canvas,
                    dark_t,
                );
                ui.painter().rect_filled(win_rect, CornerRadius::ZERO, fill);
            }
            CanvasBg::Checkerboard => {
                let (_, dark_t) = Self::xfade_palette(&ctx);
                let dark_base = theme::palette(config::UiTheme::Dark).paper;
                let base = Self::lerp_color(Color32::WHITE, dark_base, dark_t);
                ui.painter().rect_filled(win_rect, CornerRadius::ZERO, base);
                crate::theme::draw_checkerboard(ui.painter(), win_rect, 18.0);
            }
        }

        let canvas_rect = win_rect;
        if self.st.thumb_open
            && self.st.info_open
            && ViewerState::panels_must_exclude(win_rect.width())
        {
            self.st.set_info_panel(false, win_rect.width());
        }
        self.draw_canvas(ui, canvas_rect);

        let top_overlay_h = if self.fullscreen { 14.0 } else { 54.0 };
        let bottom_overlay_h = 84.0;
        self.draw_overlay_thumb_drawer(ui, win_rect, top_overlay_h, bottom_overlay_h);
        self.draw_overlay_info_drawer(ui, win_rect, top_overlay_h, bottom_overlay_h);
        if !self.st.thumb_open {
            self.st.focus_thumb_search = false;
        }

        if !self.fullscreen {
            ui_chrome::draw_top_overlay(self, ui, win_rect);
        } else {
            window_shell::set_caption_width(0.0);
            window_shell::set_caption_extra_bands(&[]);
            window_shell::set_caption_exclusions(&[]);
        }

        ui_toolbar::draw_toolbar(self, ui, canvas_rect);
        ui_toolbar::draw_goto_page_card(self, &ctx);

        self.draw_toast(ui, win_rect);
        self.draw_transform_hud(ui, win_rect);
        if !self.clean_mode {
            self.draw_birdseye(ui, canvas_rect);
        }
        self.draw_drop_overlay(ui, win_rect);
        self.draw_edge_escape_pill(&ctx);
        self.draw_png_export_window(&ctx);
        self.draw_confirm_delete_window(&ctx);
        self.draw_rename_window(&ctx);
        self.draw_rotate_save_window(&ctx);
        self.draw_pdf_password_window(&ctx);
        ui_settings::draw_settings_window(self, &ctx);
        ui_settings::draw_about_window(self, &ctx);
        self.draw_update_window(&ctx);
        self.draw_help_window(&ctx);
        self.draw_assoc_window(&ctx);
        self.ui_frames_drawn += 1;
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        if !self.isolated {
            self.st.config.save();
        }
    }
}

fn restore_window_geometry(
    hwnd: Option<HWND>,
    config: &config::AppConfig,
    pixels_per_point: f32,
) {
    let Some(hwnd) = hwnd else { return };
    let Some((w, h)) = config.window_w.zip(config.window_h) else {
        return;
    };
    if w < 640.0 || h < 480.0 {
        return;
    }
    let ppp = pixels_per_point.max(0.5);
    let pw = (w * ppp).round() as i32;
    let ph = (h * ppp).round() as i32;
    let (px, py) = match config.window_x.zip(config.window_y) {
        Some((x, y)) => ((x * ppp).round() as i32, (y * ppp).round() as i32),
        None => {
            if let Some((ww, wh)) = window_shell::primary_work_area_logical() {
                (((ww - w).max(0.0) * 0.5 * ppp) as i32, ((wh - h).max(0.0) * 0.5 * ppp) as i32)
            } else {
                (100, 100)
            }
        }
    };
    if !window_shell::rect_intersects_any_monitor(px, py, pw, ph) {
        return;
    }
    window_shell::set_window_pos_physical(hwnd, px, py, pw, ph);
    if config.window_maximized {
        unsafe {
            let _ = windows::Win32::UI::WindowsAndMessaging::ShowWindow(
                hwnd,
                windows::Win32::UI::WindowsAndMessaging::SW_MAXIMIZE,
            );
        }
    }
}

fn main() -> eframe::Result<()> {
    let args: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();

    // 内部子命令（资源嵌入 worker / 手动执行资源嵌入）
    if args.first().is_some_and(|s| s == "--embed-worker") {
        let target = args.get(1).map(PathBuf::from).unwrap_or_default();
        let ico = args.get(2).map(PathBuf::from).unwrap_or_default();
        let extra = args.get(3).map(PathBuf::from).unwrap_or_default();
        let code = kakaview_core::embed::embed_worker(&target, &ico, &extra);
        std::process::exit(code);
    }
    if args.first().is_some_and(|s| s == "--embed") {
        let ico = args
            .get(1)
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("assets/kakaview-logo.ico"));
        let exe = args
            .get(2)
            .map(PathBuf::from)
            .unwrap_or_else(|| std::env::current_exe().unwrap_or_default());
        match kakaview_core::embed::post_build_embed(&exe, &ico) {
            Ok(()) => println!("EMBED_OK"),
            Err(e) => {
                eprintln!("EMBED_ERR: {e}");
                std::process::exit(1);
            }
        }
        std::process::exit(0);
    }
    if args.first().is_some_and(|s| s == "--register-default") {
        let with_thumb = !args.iter().any(|a| a == "--no-thumb");
        let r = kakaview_core::assoc::register_all_association(with_thumb);
        println!("REGISTER_DEFAULT: {r:?}");
        std::process::exit(if r.is_ok() { 0 } else { 1 });
    }
    // 提权子命令：由界面「启用缩略图」通过 UAC 以管理员身份拉起，只做机器级缩略图注册。
    if args.first().is_some_and(|s| s == "--register-thumb") {
        let r = kakaview_core::assoc::register_thumbnail_handler();
        std::process::exit(if r.is_ok() { 0 } else { 1 });
    }
    if args.first().is_some_and(|s| s == "--unregister-thumb") {
        let r = kakaview_core::assoc::unregister_thumbnail_handler();
        std::process::exit(if r.is_ok() { 0 } else { 1 });
    }

    // 安装：把程序本体与预览组件（pdfium.dll 等）整套复制到目标目录（Ghostscript 按需下载），
    // 注册文件关联并创建快捷方式。可选参数：目标目录、--silent（装完不自动启动）。
    if args.iter().any(|a| a == "--install") {
        let (target, silent) = match install_target_from_os_args(&args) {
            Ok(Some(pair)) => pair,
            Ok(None) => (None, false),
            Err(e) => {
                show_message("KakaView 安装失败", &e);
                std::process::exit(1);
            }
        };
        let code = match kakaview_core::install::install(target.as_deref()) {
            Ok(report) => {
                show_message("KakaView 安装完成", &report.summary());
                if !silent && !report.already_installed {
                    let _ = std::process::Command::new(&report.installed_exe).spawn();
                }
                0
            }
            Err(e) => {
                show_message("KakaView 安装失败", &e);
                1
            }
        };
        std::process::exit(code);
    }
    if args.first().is_some_and(|s| s == "--uninstall") {
        let code = match kakaview_core::install::uninstall() {
            Ok(msg) => {
                show_message("KakaView 已卸载", &msg);
                0
            }
            Err(e) => {
                show_message("KakaView 卸载失败", &e);
                1
            }
        };
        std::process::exit(code);
    }

    // 关键：在创建任何窗口之前启用 PerMonitorV2 高清 DPI，字体在 150% 缩放下锐利不虚
    window_shell::enable_high_dpi();
    // 崩溃诊断：把未捕获 panic 的线程、位置与原因写入 %TEMP%/kakaview-panic.log，便于排查回调内异常
    std::panic::set_hook(Box::new(|info| {
        use std::io::Write;
        let path = std::env::temp_dir().join("kakaview-panic.log");
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
        {
            let bt = std::backtrace::Backtrace::force_capture().to_string();
            let _ = writeln!(
                f,
                "=== {:?} thread={:?} ===
{}
{}",
                std::time::SystemTime::now(),
                std::thread::current().name(),
                info,
                bt
            );
        }
    }));

    let demo = args.iter().any(|a| a == "--demo");
    let isolated =
        args.iter().any(|a| a == "--isolated") || std::env::var_os("KAKAVIEW_ISOLATED").is_some();
    if isolated {
        // 隔离实例使用独立命名管道、互斥体与默认配置目录，避免抢占正常实例或污染正式配置
        unsafe {
            std::env::set_var("KAKAVIEW_ISOLATED", "1");
            if std::env::var_os("KAKAVIEW_CONFIG_DIR").is_none_or(|v| v.is_empty()) {
                std::env::set_var(
                    "KAKAVIEW_CONFIG_DIR",
                    std::env::temp_dir().join("KakaView.Isolated"),
                );
            }
            if std::env::var_os("KAKAVIEW_PIPE_NAME").is_none() {
                std::env::set_var(
                    "KAKAVIEW_PIPE_NAME",
                    format!(r"\\.\pipe\KakaView.SingleInstance.isolated.{}", std::process::id()),
                );
            }
        }
    }
    let app_config = config::AppConfig::load();
    let new_window_flag = args.iter().any(|a| a == "--new-window");
    let open_in_new_window_cfg = !isolated && app_config.open_in_new_window;
    let force_new_window = !isolated && (new_window_flag || open_in_new_window_cfg);
    if force_new_window {
        // 新窗口仍使用正常用户配置目录，但拥有独立管道与互斥体，既不劫持主窗口 IPC，也不转发给主窗口
        unsafe {
            std::env::set_var(
                "KAKAVIEW_PIPE_NAME",
                format!(r"\\.\pipe\KakaView.SingleInstance.window.{}", std::process::id()),
            );
        }
    }
    // 普通文件路径全程保留 OsString/PathBuf，避免非 UTF-8 文件名在 std::env::args() 中 panic 或被截断。
    let mut raw_paths: Vec<PathBuf> = Vec::new();
    for a in &args {
        let lossy = a.to_string_lossy();
        if lossy.starts_with("--") {
            continue;
        }
        let trimmed: &str = lossy.trim_matches('"');
        let p = if trimmed.len() == lossy.len() {
            PathBuf::from(a)
        } else {
            PathBuf::from(trimmed)
        };
        if p.exists() {
            raw_paths.push(kakaview_core::single_instance::normalize_canonical(&p));
        }
    }

    // 单实例合并：已有咔看窗口在运行时，把文件交给它并退出本进程
    if !demo && !isolated && !force_new_window {
        if !raw_paths.is_empty() {
            if kakaview_core::single_instance::try_forward(&raw_paths) {
                std::process::exit(0);
            }
        } else if kakaview_core::single_instance::existing_instance_running() {
            kakaview_core::single_instance::activate_existing_window();
            std::process::exit(0);
        }
    }

    let icon = load_app_icon();
    // 初始 / 最小尺寸按主显示器工作区换算：小屏（如 1366×768 @150%）不会被裁掉底栏
    let (mut init_w, mut init_h) = (1280.0f32, 800.0f32);
    let (mut min_w, mut min_h) = (780.0f32, 540.0f32);
    if let Some((ww, wh)) = window_shell::primary_work_area_logical() {
        init_w = init_w.min(ww - 96.0).max(640.0);
        init_h = init_h.min(wh - 96.0).max(480.0);
        min_w = min_w.min(ww - 48.0).max(560.0).min(init_w);
        min_h = min_h.min(wh - 48.0).max(400.0).min(init_h);
    }
    let mut viewport = egui::ViewportBuilder::default()
        .with_title("KakaView")
        .with_decorations(false)
        .with_transparent(false)
        .with_inner_size(vec2(init_w, init_h))
        .with_min_inner_size(vec2(min_w, min_h))
        .with_active(true);
    if let Some(icon) = icon {
        viewport = viewport.with_icon(std::sync::Arc::new(icon));
    }
    viewport = viewport.with_window_level(egui::WindowLevel::Normal);

    let options = eframe::NativeOptions {
        viewport,
        renderer: eframe::Renderer::Glow,
        multisampling: 0,
        dithering: false,
        persist_window: false,
        centered: true,
        ..Default::default()
    };

    // AppUserModelID：任务栏图标分组与右键跳转列表显示“咔看 KakaView”
    unsafe {
        use windows::core::PCWSTR;
        let id: Vec<u16> = "KK.KakaView"
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        let _ =
            windows::Win32::UI::Shell::SetCurrentProcessExplicitAppUserModelID(PCWSTR(id.as_ptr()));
    }

    eframe::run_native(
        "KakaView",
        options,
        Box::new(move |cc| Ok(Box::new(KakaViewApp::new(cc, raw_paths, demo, app_config)))),
    )
}

fn top_overlay_top(fullscreen: bool) -> f32 {
    if fullscreen { 14.0 } else { 54.0 }
}

/// 与 `install::resolve_install_target` 同规则，但直接在 OsString 上解析以保留非 UTF-8 目录路径。
fn install_target_from_os_args(
    args: &[std::ffi::OsString],
) -> Result<Option<(Option<PathBuf>, bool)>, String> {
    let Some(pos) = args.iter().position(|a| a == "--install") else {
        return Ok(None);
    };
    let mut target: Option<PathBuf> = None;
    let mut silent = false;
    let mut i = pos + 1;
    while i < args.len() {
        let lossy = args[i].to_string_lossy();
        let arg = lossy.as_ref();
        if arg == "--silent" {
            silent = true;
            i += 1;
            continue;
        }
        if arg.starts_with("--") {
            return Err(format!("无法识别的安装参数：{arg}"));
        }
        if target.is_none() {
            if arg.trim().is_empty() {
                return Err("安装目录不能为空".into());
            }
            let trimmed = arg.trim_matches('"');
            let dir = if trimmed.len() == arg.len() {
                PathBuf::from(&args[i])
            } else {
                PathBuf::from(trimmed)
            };
            kakaview_core::install::validate_install_dir(&dir)?;
            target = Some(dir);
        } else {
            return Err(format!("安装目录参数重复或多余：{arg}"));
        }
        i += 1;
    }
    Ok(Some((target, silent)))
}

fn load_app_icon() -> Option<egui::IconData> {
    let rgba = load_logo_rgba()?;
    let (w, h) = (rgba.width(), rgba.height());
    Some(egui::IconData {
        rgba: rgba.into_raw(),
        width: w,
        height: h,
    })
}

/// 命令行子命令（安装 / 卸载）没有控制台，用系统消息框反馈结果。
fn show_message(title: &str, text: &str) {
    use windows::Win32::UI::WindowsAndMessaging::{
        MB_ICONERROR, MB_ICONINFORMATION, MB_OK, MessageBoxW,
    };
    use windows::core::PCWSTR;
    let to_wide = |s: &str| -> Vec<u16> { s.encode_utf16().chain(std::iter::once(0)).collect() };
    let t = to_wide(title);
    let m = to_wide(text);
    let style = if title.contains("失败") {
        MB_ICONERROR
    } else {
        MB_ICONINFORMATION
    } | MB_OK;
    unsafe {
        MessageBoxW(None, PCWSTR(m.as_ptr()), PCWSTR(t.as_ptr()), style);
    }
}

#[cfg(test)]
mod escape_tests {
    use super::*;

    fn key_ev(pressed: bool, modifiers: egui::Modifiers, repeat: bool) -> egui::Event {
        egui::Event::Key {
            key: egui::Key::Escape,
            physical_key: None,
            pressed,
            repeat,
            modifiers,
        }
    }

    #[test]
    fn plain_press_triggers_once_and_strips_press_keeps_release() {
        let mut evs = vec![
            egui::Event::Text("a".into()),
            key_ev(true, egui::Modifiers::NONE, false),
            key_ev(false, egui::Modifiers::NONE, false),
        ];
        let (held, trigger) = scan_escape_events(&mut evs, false);
        assert!(trigger);
        assert!(!held);
        assert_eq!(evs.len(), 2);
        assert!(matches!(evs[0], egui::Event::Text(_)));
        assert!(matches!(
            evs[1],
            egui::Event::Key { key: egui::Key::Escape, pressed: false, .. }
        ));
    }

    #[test]
    fn held_escape_auto_repeat_does_not_retrigger_across_frames() {
        // egui-winit 推入的事件 repeat 恒为 false，必须靠按住状态去重
        let mut f1 = vec![key_ev(true, egui::Modifiers::NONE, false)];
        let (held1, t1) = scan_escape_events(&mut f1, false);
        assert!(t1 && held1);
        assert!(f1.is_empty());

        for _ in 0..10 {
            let mut rep = vec![key_ev(true, egui::Modifiers::NONE, false)];
            let (held, t) = scan_escape_events(&mut rep, held1);
            assert!(!t, "按住连发不应重复触发");
            assert!(held);
            assert!(rep.is_empty(), "连发按下事件必须拦截，不能漏给 Popup");
        }

        let mut rel = vec![key_ev(false, egui::Modifiers::NONE, false)];
        let (held_after_rel, t_rel) = scan_escape_events(&mut rel, true);
        assert!(!held_after_rel && !t_rel);
        assert_eq!(rel.len(), 1, "松开事件必须放行以清理按键状态");

        // 松开后再次按下可正常触发下一次分层
        let mut next = vec![key_ev(true, egui::Modifiers::NONE, false)];
        let (held_next, t_next) = scan_escape_events(&mut next, false);
        assert!(t_next && held_next);
    }

    #[test]
    fn window_focus_loss_clears_stuck_escape_held() {
        let mut evs = vec![egui::Event::WindowFocused(false)];
        let (held, trigger) = scan_escape_events(&mut evs, true);
        assert!(!held && !trigger);
        assert_eq!(evs.len(), 1);
    }

    #[test]
    fn modified_escape_is_left_untouched() {
        for mods in [
            egui::Modifiers {
                alt: true,
                ..egui::Modifiers::NONE
            },
            egui::Modifiers {
                ctrl: true,
                command: true,
                ..egui::Modifiers::NONE
            },
            egui::Modifiers {
                shift: true,
                ..egui::Modifiers::NONE
            },
        ] {
            let mut evs = vec![key_ev(true, mods, false), key_ev(false, mods, false)];
            let snapshot = evs.clone();
            let (held, trigger) = scan_escape_events(&mut evs, false);
            assert!(!held && !trigger, "{mods:?} 不应触发 Esc 分层退出");
            assert_eq!(evs.len(), snapshot.len(), "带修饰键的 Esc 不应被吞掉");
        }
    }

    #[test]
    fn menu_step_beats_everything_else() {
        let all_open = EscLayers {
            menu_open: true,
            assoc_open: true,
            show_help: true,
            about_open: true,
            update_open: true,
            settings_open: true,
            pdf_password_open: true,
            rotate_save_confirm: true,
            rename_open: true,
            pending_delete: true,
            png_export_open: true,
            png_export_preparing: false,
            goto_page_open: true,
            thumb_search_focused: true,
            tag_edit_active: true,
            tag_add_active: true,
            widget_focused: true,
            slideshow_active: true,
            clean_mode: true,
            fullscreen: true,
            info_open: true,
            thumb_open: true,
            back_home: true,
        };
        assert_eq!(choose_esc_action(all_open), EscAction::MenuStep);

        let without_menu = EscLayers {
            menu_open: false,
            ..all_open
        };
        assert_eq!(choose_esc_action(without_menu), EscAction::CloseAssoc);
    }

    #[test]
    fn modals_close_in_reverse_z_order_before_inline_text() {
        let base = EscLayers {
            assoc_open: true,
            show_help: true,
            about_open: true,
            update_open: true,
            settings_open: true,
            pdf_password_open: true,
            rotate_save_confirm: true,
            rename_open: true,
            pending_delete: true,
            png_export_open: true,
            png_export_preparing: false,
            thumb_search_focused: true,
            tag_edit_active: true,
            tag_add_active: true,
            widget_focused: true,
            ..Default::default()
        };
        let order = [
            EscAction::CloseAssoc,
            EscAction::CloseHelp,
            EscAction::CloseAbout,
            EscAction::CloseUpdate,
            EscAction::CloseSettings,
            EscAction::ClosePdfPassword,
            EscAction::CloseRotateSave,
            EscAction::CloseRename,
            EscAction::CancelPendingDelete,
            EscAction::CancelPngExport,
        ];
        let mut cur = base;
        for expected in order {
            let got = choose_esc_action(cur);
            assert_eq!(got, expected);
            cur = match got {
                EscAction::CloseAssoc => EscLayers {
                    assoc_open: false,
                    ..cur
                },
                EscAction::CloseHelp => EscLayers {
                    show_help: false,
                    ..cur
                },
                EscAction::CloseAbout => EscLayers {
                    about_open: false,
                    ..cur
                },
                EscAction::CloseUpdate => EscLayers {
                    update_open: false,
                    ..cur
                },
                EscAction::CloseSettings => EscLayers {
                    settings_open: false,
                    ..cur
                },
                EscAction::ClosePdfPassword => EscLayers {
                    pdf_password_open: false,
                    ..cur
                },
                EscAction::CloseRotateSave => EscLayers {
                    rotate_save_confirm: false,
                    ..cur
                },
                EscAction::CloseRename => EscLayers {
                    rename_open: false,
                    ..cur
                },
                EscAction::CancelPendingDelete => EscLayers {
                    pending_delete: false,
                    ..cur
                },
                EscAction::CancelPngExport => EscLayers {
                    png_export_open: false,
                    ..cur
                },
                _ => unreachable!(),
            };
        }
        assert_eq!(choose_esc_action(cur), EscAction::ExitThumbSearch);
    }

    #[test]
    fn modal_closes_even_when_its_text_field_is_focused() {
        let rename_focused = EscLayers {
            rename_open: true,
            widget_focused: true,
            ..Default::default()
        };
        assert_eq!(choose_esc_action(rename_focused), EscAction::CloseRename);

        let pw_focused = EscLayers {
            pdf_password_open: true,
            widget_focused: true,
            ..Default::default()
        };
        assert_eq!(choose_esc_action(pw_focused), EscAction::ClosePdfPassword);

        let export_focused = EscLayers {
            png_export_open: true,
            png_export_preparing: false,
            widget_focused: true,
            ..Default::default()
        };
        assert_eq!(choose_esc_action(export_focused), EscAction::CancelPngExport);
    }

    #[test]
    fn inline_inputs_and_focus_release_before_slideshow_and_panels() {
        let tail = EscLayers {
            goto_page_open: true,
            thumb_search_focused: true,
            tag_edit_active: true,
            tag_add_active: true,
            widget_focused: true,
            slideshow_active: true,
            clean_mode: true,
            fullscreen: true,
            info_open: true,
            thumb_open: true,
            back_home: true,
            ..Default::default()
        };
        assert_eq!(choose_esc_action(tail), EscAction::CloseGotoPage);
        assert_eq!(
            choose_esc_action(EscLayers {
                goto_page_open: false,
                ..tail
            }),
            EscAction::ExitThumbSearch
        );
        assert_eq!(
            choose_esc_action(EscLayers {
                goto_page_open: false,
                thumb_search_focused: false,
                ..tail
            }),
            EscAction::CancelTagBatchEdit
        );
        assert_eq!(
            choose_esc_action(EscLayers {
                goto_page_open: false,
                thumb_search_focused: false,
                tag_edit_active: false,
                ..tail
            }),
            EscAction::CancelTagAdd
        );
        assert_eq!(
            choose_esc_action(EscLayers {
                goto_page_open: false,
                thumb_search_focused: false,
                tag_edit_active: false,
                tag_add_active: false,
                ..tail
            }),
            EscAction::ReleaseFocus
        );
    }

    #[test]
    fn non_text_widget_focus_releases_before_view_modes() {
        let l = EscLayers {
            widget_focused: true,
            slideshow_active: true,
            clean_mode: true,
            fullscreen: true,
            info_open: true,
            thumb_open: true,
            ..Default::default()
        };
        assert_eq!(choose_esc_action(l), EscAction::ReleaseFocus);
    }

    #[test]
    fn view_modes_then_panels_then_home_or_window_order() {
        let base = EscLayers {
            slideshow_active: true,
            clean_mode: true,
            fullscreen: true,
            info_open: true,
            thumb_open: true,
            back_home: true,
            ..Default::default()
        };
        let mut cur = base;
        for expected in [
            EscAction::StopSlideshow,
            EscAction::ExitCleanMode,
            EscAction::ExitFullscreen,
            EscAction::CloseInfoPanel,
            EscAction::CloseThumbPanel,
            EscAction::CloseToHome,
        ] {
            let got = choose_esc_action(cur);
            assert_eq!(got, expected);
            cur = match got {
                EscAction::StopSlideshow => EscLayers {
                    slideshow_active: false,
                    ..cur
                },
                EscAction::ExitCleanMode => EscLayers {
                    clean_mode: false,
                    ..cur
                },
                EscAction::ExitFullscreen => EscLayers {
                    fullscreen: false,
                    ..cur
                },
                EscAction::CloseInfoPanel => EscLayers {
                    info_open: false,
                    ..cur
                },
                EscAction::CloseThumbPanel => EscLayers {
                    thumb_open: false,
                    ..cur
                },
                EscAction::CloseToHome => EscLayers {
                    back_home: false,
                    ..cur
                },
                _ => unreachable!(),
            };
        }
        assert_eq!(choose_esc_action(cur), EscAction::CloseWindow);
    }

    #[test]
    fn stop_text_input_clears_text_edit_and_button_focus_in_egui() {
        let ctx = egui::Context::default();
        let mut text = String::from("hello");
        let text_id = Id::new("test-text");
        let mut btn_id = Id::new("unused");

        let mut run_frame = |ctx: &egui::Context, focus_text: bool, focus_btn: bool| {
            let mut raw = egui::RawInput::default();
            raw.screen_rect = Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(400.0, 200.0)));
            let _ = ctx.run_ui(raw, |root_ui| {
                egui::CentralPanel::default().show(root_ui, |ui| {
                    let r = ui.add(egui::TextEdit::singleline(&mut text).id(text_id));
                    if focus_text {
                        r.request_focus();
                    }
                    let b = ui.add(egui::Button::new("确定"));
                    btn_id = b.id;
                    if focus_btn {
                        b.request_focus();
                    }
                });
            });
        };

        run_frame(&ctx, true, false);
        run_frame(&ctx, false, false);
        assert_eq!(ctx.memory(|m| m.focused()), Some(text_id));
        ctx.memory_mut(|m| m.stop_text_input());
        assert_eq!(ctx.memory(|m| m.focused()), None);

        run_frame(&ctx, false, true);
        run_frame(&ctx, false, false);
        assert_eq!(ctx.memory(|m| m.focused()), Some(btn_id));
        ctx.memory_mut(|m| m.stop_text_input());
        assert_eq!(ctx.memory(|m| m.focused()), None);
    }

    #[test]
    fn png_preparing_esc_is_consumed_without_falling_through() {
        let l = EscLayers {
            png_export_preparing: true,
            goto_page_open: true,
            widget_focused: true,
            slideshow_active: true,
            clean_mode: true,
            fullscreen: true,
            info_open: true,
            thumb_open: true,
            back_home: true,
            ..Default::default()
        };
        assert_eq!(choose_esc_action(l), EscAction::IgnorePngPreparing);

        let l_with_open_modal = EscLayers {
            png_export_open: true,
            ..l
        };
        assert_eq!(choose_esc_action(l_with_open_modal), EscAction::CancelPngExport);
    }
}

#[cfg(test)]
mod right_click_tests {
    use super::*;

    fn test_app() -> KakaViewApp {
        let mut st = ViewerState::new(config::AppConfig::default());
        st.toolbar_pinned = false;
        st.lift_active = true;
        KakaViewApp {
            st,
            hwnd: None,
            ambient: ambient::AmbientBg::new(),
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
            last_saved_at: Instant::now(),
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
            last_pointer_move_time: Instant::now(),
            cursor_hidden_by_app: false,
            update: kakaview_core::updater::UpdateUi::new(),
            update_notified: false,
            gs_install_pending: false,
            gs_install_seen_progress: false,
            qa: None,
        }
    }

    fn btn_ev(pos: Pos2, pressed: bool) -> egui::Event {
        egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Secondary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        }
    }

    #[derive(Debug)]
    struct RightClickOutcome {
        canvas_ctx_menu_open: bool,
        ctx_menu_pos: Pos2,
        rbtn_press_pos: Option<Pos2>,
        panning_active: bool,
        lift_active: bool,
    }

    fn run_frames(frames: Vec<Vec<egui::Event>>, rect: Rect) -> RightClickOutcome {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut app = test_app();
            let ctx = egui::Context::default();
            install_fonts(&ctx);
            theme::apply_visuals(&ctx, config::UiTheme::Light);
            for evs in frames {
                let mut raw = egui::RawInput {
                    screen_rect: Some(rect),
                    ..Default::default()
                };
                raw.events = evs;
                raw.time = Some(ctx.input(|i| i.time) + 0.05);
                let _ = ctx.run_ui(raw, |root_ui| {
                    egui::CentralPanel::default().show(root_ui, |ui| {
                        let ui_rect = ui.max_rect();
                        app.handle_right_mouse(ui, ui_rect);
                    });
                });
            }
            let _ = tx.send(RightClickOutcome {
                canvas_ctx_menu_open: app.canvas_ctx_menu_open,
                ctx_menu_pos: app.ctx_menu_pos,
                rbtn_press_pos: app.rbtn_press_pos,
                panning_active: app.st.panning_active,
                lift_active: app.st.lift_active,
            });
        });
        rx.recv_timeout(Duration::from_secs(5))
            .expect("右键处理超时：疑似在 ctx.input 闭包内重入调用了 ctx（锁自死锁）")
    }

    #[test]
    fn short_right_click_on_canvas_opens_menu_without_deadlock() {
        let rect = Rect::from_min_size(pos2(0.0, 0.0), vec2(1280.0, 800.0));
        let p = pos2(600.0, 400.0);
        let app = run_frames(
            vec![
                vec![egui::Event::PointerMoved(p), btn_ev(p, true)],
                vec![egui::Event::PointerMoved(p), btn_ev(p, false)],
            ],
            rect,
        );
        assert!(app.canvas_ctx_menu_open, "短按右键必须打开画布右键菜单");
        assert_eq!(app.ctx_menu_pos, p);
        assert!(app.rbtn_press_pos.is_none());
    }

    #[test]
    fn right_click_on_chrome_does_not_open_menu_and_does_not_deadlock() {
        let rect = Rect::from_min_size(pos2(0.0, 0.0), vec2(1280.0, 800.0));
        // 顶栏（y=20 < top_overlay_top 54）
        let p_top = pos2(640.0, 20.0);
        let app = run_frames(
            vec![
                vec![egui::Event::PointerMoved(p_top), btn_ev(p_top, true)],
                vec![egui::Event::PointerMoved(p_top), btn_ev(p_top, false)],
            ],
            rect,
        );
        assert!(!app.canvas_ctx_menu_open);
        assert!(app.rbtn_press_pos.is_none());
    }

    #[test]
    fn right_drag_pans_without_opening_menu() {
        let rect = Rect::from_min_size(pos2(0.0, 0.0), vec2(1280.0, 800.0));
        let p0 = pos2(600.0, 400.0);
        let p1 = pos2(640.0, 430.0);
        let app = run_frames(
            vec![
                vec![egui::Event::PointerMoved(p0), btn_ev(p0, true)],
                vec![egui::Event::PointerMoved(p1)],
                vec![egui::Event::PointerMoved(p1), btn_ev(p1, false)],
            ],
            rect,
        );
        assert!(!app.canvas_ctx_menu_open, "右键拖动平移后松开不应弹菜单");
        assert!(app.rbtn_press_pos.is_none());
        assert!(!app.lift_active);
        assert!(!app.panning_active);
    }

    #[test]
    fn repeated_right_clicks_with_ctx_data_reads_do_not_deadlock() {
        let mut frames = Vec::new();
        for i in 0..20 {
            let p = if i % 2 == 0 { pos2(600.0, 400.0) } else { pos2(640.0, 420.0) };
            frames.push(vec![egui::Event::PointerMoved(p), btn_ev(p, true)]);
            frames.push(vec![egui::Event::PointerMoved(p), btn_ev(p, false)]);
        }
        let app = run_frames(frames, Rect::from_min_size(pos2(0.0, 0.0), vec2(1280.0, 800.0)));
        assert!(app.canvas_ctx_menu_open);
    }
}
