//! 共用的按钮、提示、分段选择器和菜单控件（中性灰阶、跟随浅色/深色主题）。
use eframe::egui::{
    self, Align2, Color32, CornerRadius, CursorIcon, Frame, Id, Rect, Response, Sense, Stroke,
    StrokeKind, Ui, Vec2, pos2, vec2,
};

use crate::icons::{self, Icon};
use crate::theme;

/// 带悬停渐显的图标按钮。返回 Response（可接 tooltip 与右键菜单）。
#[allow(clippy::too_many_arguments)]
pub fn icon_button(
    ui: &mut Ui,
    id: Id,
    icon: Icon,
    size: Vec2,
    icon_size: f32,
    bg: Color32,
    icon_color: Color32,
    tip: &str,
    shortcut: &str,
) -> Response {
    let pal = theme::active_palette();
    let (rect, response) = ui.allocate_exact_size(size, Sense::click());
    let hover_t = ui.ctx().animate_bool(id.with("hover"), response.hovered());
    let active = response.is_pointer_button_down_on();

    let painter = ui.painter();
    if active || hover_t > 0.01 {
        let fill = if active {
            pal.surface_active
        } else {
            blend_color(pal.surface_hover, bg, hover_t)
        };
        painter.rect_filled(rect, theme::RADIUS_CONTROL, fill);
    }
    let scale = if active { 0.95 } else { 1.0 };
    let icon_col = if response.hovered() && icon_color != pal.ink {
        blend_color(icon_color, pal.ink, hover_t * 0.7)
    } else {
        icon_color
    };
    icons::draw(&painter, icon, rect.center(), icon_size * scale, icon_col);

    if response.hovered() {
        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
    }
    if response.has_focus() {
        theme::paint_focus_ring(
            painter,
            rect,
            theme::RADIUS_CONTROL.ne,
            pal.focus,
        );
    }
    response.widget_info(|| {
        egui::WidgetInfo::labeled(egui::WidgetType::Button, true, tip)
    });

    if !tip.is_empty() {
        tooltip(response.clone(), tip, shortcut);
    }
    response
}

/// 干净的卡片式气泡提示（跟随浅色/深色主题，带快捷键右列与细边框）。
pub fn tooltip(response: Response, text: &str, shortcut: &str) -> Response {
    let pal = theme::active_palette();
    let ctx = &response.ctx;
    let key = response.id.with("tip-since");
    let menu_open = egui::Popup::is_any_open(ctx)
        || !menu_submenu_stack(ctx).is_empty()
        || ctx.data(|d| d.get_temp::<bool>(Id::new("kv-ctx-menu-open")).unwrap_or(false));
    if !response.hovered() || text.is_empty() || menu_open {
        ctx.data_mut(|d| d.remove::<f64>(key));
        return response;
    }
    let now = ctx.input(|i| i.time);
    let since: f64 = ctx.data_mut(|d| {
        let cur = d.get_temp::<f64>(key).unwrap_or(now);
        d.insert_temp(key, cur);
        cur
    });
    const DELAY: f64 = 0.35;
    let elapsed = now - since;
    if elapsed < DELAY {
        ctx.request_repaint_after(std::time::Duration::from_secs_f64(DELAY - elapsed));
        return response;
    }
    let duration = if theme::reduce_motion() {
        0.0
    } else {
        f64::from(ctx.global_style().animation_time.min(0.13))
    };
    let fade = if duration > 0.0 {
        theme::ease_out_cubic(((elapsed - DELAY) / duration) as f32)
    } else {
        1.0
    };
    if fade < 1.0 {
        ctx.request_repaint();
    }
    let screen = ctx.content_rect();
    let font_main = theme::font_medium(theme::TYPE_BODY);
    let font_short = theme::font_caption();
    let painter = ctx.layer_painter(egui::LayerId::new(
        egui::Order::Tooltip,
        response.id.with("kk-tip"),
    ));

    let lines: Vec<&str> = text.split('\n').collect();
    let mut max_w = 0.0f32;
    let mut line_h = 19.0f32;
    let mut gals = Vec::new();
    for (idx, line) in lines.iter().enumerate() {
        let g = painter.layout_no_wrap(line.to_string(), font_main.clone(), pal.ink);
        let gs = if idx == 0 && !shortcut.is_empty() {
            Some(painter.layout_no_wrap(shortcut.to_string(), font_short.clone(), pal.muted))
        } else {
            None
        };
        line_h = line_h.max(g.size().y + 4.0);
        let w = g.size().x + gs.as_ref().map(|s| 12.0 + s.size().x).unwrap_or(0.0);
        max_w = max_w.max(w);
        gals.push((g, gs));
    }
    let box_w = max_w + 22.0;
    let box_h = line_h * gals.len() as f32 + 14.0;
    let mut top = response.rect.min.y - box_h - 8.0;
    if top < screen.min.y + 4.0 {
        top = (response.rect.max.y + 8.0).min(screen.max.y - box_h - 4.0);
    }
    let cx = response.rect.center().x.clamp(
        screen.min.x + box_w * 0.5 + 6.0,
        screen.max.x - box_w * 0.5 - 6.0,
    );
    let rect = Rect::from_center_size(pos2(cx, top + box_h * 0.5), vec2(box_w, box_h));

    let mut shadow = pal.shadow_card;
    shadow.offset = [0, 4];
    shadow.blur = 14;
    shadow.color = shadow.color.gamma_multiply(fade * 0.8);
    painter.add(shadow.as_shape(rect, theme::RADIUS_CARD));
    painter.rect_filled(rect, theme::RADIUS_CARD, pal.surface.gamma_multiply(fade));
    painter.rect_stroke(
        rect,
        theme::RADIUS_CARD,
        Stroke::new(1.0, pal.border_strong.gamma_multiply(fade)),
        StrokeKind::Inside,
    );

    for (i, (g, gs)) in gals.into_iter().enumerate() {
        let w = g.size().x + gs.as_ref().map(|s| 12.0 + s.size().x).unwrap_or(0.0);
        let x0 = rect.min.x + 11.0 + (max_w - w) * 0.5;
        let y = rect.min.y + 7.0 + i as f32 * line_h + (line_h - g.size().y) * 0.5;
        painter.galley_with_override_text_color(
            pos2(x0, y),
            g.clone(),
            pal.ink.gamma_multiply(fade),
        );
        if let Some(s) = &gs {
            let sy = y + (g.size().y - s.size().y) * 0.5;
            painter.galley_with_override_text_color(
                pos2(x0 + g.size().x + 12.0, sy),
                s.clone(),
                pal.muted.gamma_multiply(fade),
            );
        }
    }
    response
}

fn blend_color(a: Color32, b: Color32, t: f32) -> Color32 {
    let t = t.clamp(0.0, 1.0);
    let lerp = |x: u8, y: u8| (x as f32 + (y as f32 - x as f32) * t).round() as u8;
    Color32::from_rgba_premultiplied(
        lerp(a.r(), b.r()),
        lerp(a.g(), b.g()),
        lerp(a.b(), b.b()),
        lerp(a.a(), b.a()),
    )
}

/// 统一的按压反馈结果。
pub struct Press {
    pub response: Response,
    pub rect: Rect,
    /// 悬停过渡 0..1
    pub hover_t: f32,
    /// 按下过渡 0..1
    pub press_t: f32,
}

/// 统一的"可按压"反馈：悬停浅底 + 按下加深 + 手型光标 + 统一动效。
/// 所有自绘按钮、缩略图、页签、面板收起钮都应通过它绘制底色与光标，
/// 不要各自手写 `animate_bool` / `set_cursor_icon`。
pub fn pressable(ui: &mut Ui, id: Id, rect: Rect, radius: CornerRadius) -> Press {
    let pal = theme::active_palette();
    let response = ui.interact(rect, id, Sense::click());
    let hover_t = theme::anim_bool(
        ui.ctx(),
        id.with("hover"),
        response.hovered(),
        theme::Motion::Fast,
    );
    let press_t = theme::anim_bool(
        ui.ctx(),
        id.with("press"),
        response.is_pointer_button_down_on(),
        theme::Motion::Fast,
    );
    let painter = ui.painter();
    if press_t > 0.01 {
        painter.rect_filled(rect, radius, pal.surface_active.gamma_multiply(press_t));
    } else if hover_t > 0.01 {
        painter.rect_filled(rect, radius, pal.surface_hover.gamma_multiply(hover_t));
    }
    if response.hovered() {
        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
    }
    Press {
        response,
        rect,
        hover_t,
        press_t,
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ButtonVariant {
    /// 实心强调色主按钮
    Primary,
    /// 白底描边次按钮
    Secondary,
    /// 无底描边按钮（悬停才有底）
    Ghost,
    /// 危险操作
    Danger,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ButtonSize {
    /// 28 高，行内与面板内
    Sm,
    /// 32 高，对话框与常规操作
    Md,
    /// 40 高，首页与主操作
    Lg,
}

/// 统一的按钮：4 种变体 × 3 档尺寸。
/// 新的按钮一律用它，不再新写 `xxx_button` 函数。
pub struct Button {
    variant: ButtonVariant,
    size: ButtonSize,
    icon: Option<Icon>,
    label: String,
    shortcut: Option<String>,
    enabled: bool,
    full_width: bool,
}

impl Button {
    pub fn new(label: impl Into<String>) -> Self {
        Self {
            variant: ButtonVariant::Secondary,
            size: ButtonSize::Md,
            icon: None,
            label: label.into(),
            shortcut: None,
            enabled: true,
            full_width: false,
        }
    }
    pub fn variant(mut self, v: ButtonVariant) -> Self {
        self.variant = v;
        self
    }
    pub fn size(mut self, s: ButtonSize) -> Self {
        self.size = s;
        self
    }
    pub fn icon(mut self, icon: Icon) -> Self {
        self.icon = Some(icon);
        self
    }
    pub fn shortcut(mut self, s: impl Into<String>) -> Self {
        self.shortcut = Some(s.into());
        self
    }
    pub fn enabled(mut self, on: bool) -> Self {
        self.enabled = on;
        self
    }
    pub fn full_width(mut self, on: bool) -> Self {
        self.full_width = on;
        self
    }

    /// 按钮的理想宽度（不含 full_width）。需要手动居中 / 右对齐时先量宽再排版。
    pub fn desired_width(&self, ui: &Ui) -> f32 {
        let (text_w, short_w, icon_w) = self.measure(ui.painter());
        (text_w + icon_w + theme::space::M * 2.0 + short_w.unwrap_or(0.0)).max(theme::size::HIT_MIN)
    }

    fn font(&self) -> eframe::egui::FontId {
        match self.size {
            ButtonSize::Sm => theme::font_medium(theme::TYPE_CAPTION),
            ButtonSize::Md => theme::font_medium(theme::TYPE_BODY),
            ButtonSize::Lg => theme::font_label(),
        }
    }

    fn icon_size(&self) -> f32 {
        match self.size {
            ButtonSize::Sm => 14.0,
            ButtonSize::Md => theme::size::ICON_SM,
            ButtonSize::Lg => 18.0,
        }
    }

    /// (文字宽, 快捷键宽, 图标占位宽)
    fn measure(&self, painter: &egui::Painter) -> (f32, Option<f32>, f32) {
        let text_w = painter
            .layout_no_wrap(self.label.clone(), self.font(), Color32::WHITE)
            .size()
            .x;
        let short_w = self.shortcut.as_ref().map(|s| {
            painter
                .layout_no_wrap(s.clone(), theme::font_caption(), Color32::WHITE)
                .size()
                .x
                + theme::space::M
        });
        let icon_size = self.icon_size();
        let icon_w = match (&self.icon, self.label.is_empty()) {
            (Some(_), false) => icon_size + theme::space::S,
            (Some(_), true) => icon_size,
            (None, _) => 0.0,
        };
        (text_w, short_w, icon_w)
    }

    pub fn show(self, ui: &mut Ui, id: Id) -> Response {
        use theme::{size as sz, space};
        let pal = theme::active_palette();
        let (height, font, icon_size, radius) = match self.size {
            ButtonSize::Sm => (
                sz::CONTROL,
                theme::font_medium(theme::TYPE_CAPTION),
                14.0,
                theme::RADIUS_CONTROL,
            ),
            ButtonSize::Md => (
                sz::BUTTON,
                theme::font_medium(theme::TYPE_BODY),
                sz::ICON_SM,
                theme::RADIUS_CONTROL,
            ),
            ButtonSize::Lg => (sz::BUTTON_LG, theme::font_label(), 18.0, theme::RADIUS_CARD),
        };
        let pad_x = space::M;
        let gap = space::S;
        let painter = ui.painter();
        let text_w = painter
            .layout_no_wrap(self.label.clone(), font.clone(), Color32::WHITE)
            .size()
            .x;
        let short_font = theme::font_caption();
        let short_w = self.shortcut.as_ref().map(|s| {
            painter
                .layout_no_wrap(s.clone(), short_font.clone(), Color32::WHITE)
                .size()
                .x
                + space::M
        });
        let icon_w = match (&self.icon, self.label.is_empty()) {
            (Some(_), false) => icon_size + gap,
            (Some(_), true) => icon_size,
            (None, _) => 0.0,
        };
        let ideal = text_w + icon_w + pad_x * 2.0 + short_w.unwrap_or(0.0);
        let avail = ui.available_width();
        let width = if self.full_width && avail > 0.0 {
            avail
        } else {
            ideal.max(sz::HIT_MIN)
        };
        let (rect, response) = ui.allocate_exact_size(vec2(width, height), Sense::click());
        let enabled = self.enabled;
        let hover_t = theme::anim_bool(
            ui.ctx(),
            id.with("hover"),
            enabled && response.hovered(),
            theme::Motion::Fast,
        );
        let press_t = theme::anim_bool(
            ui.ctx(),
            id.with("press"),
            enabled && response.is_pointer_button_down_on(),
            theme::Motion::Fast,
        );
        let dim = if enabled { 1.0 } else { 0.45 };
        let painter = ui.painter();

        // 底色与描边
        let (bg, stroke, text_col, icon_col) = match self.variant {
            ButtonVariant::Primary => (
                blend_color(pal.accent, pal.accent_hover, hover_t.max(press_t)),
                Stroke::NONE,
                pal.on_accent,
                pal.on_accent,
            ),
            ButtonVariant::Secondary => (
                pal.surface,
                Stroke::new(
                    1.0,
                    blend_color(pal.border_strong, pal.accent, hover_t.max(press_t)),
                ),
                blend_color(pal.ink_soft, pal.ink, hover_t.max(press_t)),
                blend_color(pal.ink_soft, pal.ink, hover_t),
            ),
            ButtonVariant::Ghost => (
                pal.surface_hover.gamma_multiply(hover_t.max(press_t)),
                Stroke::NONE,
                blend_color(pal.ink_soft, pal.ink, hover_t),
                blend_color(pal.muted, pal.ink, hover_t),
            ),
            ButtonVariant::Danger => {
                let danger_fg = if theme::is_dark() {
                    pal.danger
                } else {
                    Color32::from_rgb(192, 50, 62)
                };
                (
                    pal.danger.gamma_multiply(0.08 + 0.06 * hover_t.max(press_t)),
                    Stroke::new(1.0, pal.danger.gamma_multiply(0.45)),
                    danger_fg,
                    danger_fg,
                )
            }
        };
        if matches!(self.variant, ButtonVariant::Primary) && enabled {
            let mut sh = pal.shadow_card;
            sh.color = pal.accent.gamma_multiply(0.18 + 0.08 * hover_t);
            painter.add(sh.as_shape(rect, radius));
        }
        if bg.a() > 0 {
            painter.rect_filled(rect, radius, bg.gamma_multiply(dim));
        }
        if stroke.width > 0.0 {
            painter.rect_stroke(rect, radius, stroke, StrokeKind::Inside);
        }

        // 内容：按下时整体下沉 1px
        let dy = press_t * 1.0;
        let content_w = text_w + icon_w + short_w.unwrap_or(0.0);
        let mut x = rect.center().x - content_w * 0.5;
        let cy = rect.center().y + dy;
        if let Some(icon) = self.icon {
            icons::draw(
                painter,
                icon,
                pos2(x + icon_size * 0.5, cy),
                icon_size,
                icon_col.gamma_multiply(dim),
            );
            x += icon_w;
        }
        painter.text(
            pos2(x, cy),
            Align2::LEFT_CENTER,
            &self.label,
            font,
            text_col.gamma_multiply(dim),
        );
        if let (Some(s), Some(sw)) = (&self.shortcut, short_w) {
            let sc_col = if matches!(self.variant, ButtonVariant::Primary) {
                text_col.gamma_multiply(0.55 * dim)
            } else {
                pal.muted.gamma_multiply(dim)
            };
            painter.text(
                pos2(x + text_w + space::M + (sw - space::M), cy),
                Align2::RIGHT_CENTER,
                s,
                short_font,
                sc_col,
            );
        }
        if enabled && response.hovered() {
            ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
        }
        if enabled && response.has_focus() {
            let in_menu = ui.stack().iter().any(|s| {
                matches!(s.kind(), Some(egui::UiKind::Menu) | Some(egui::UiKind::Popup))
                    || s.info.tags.contains(egui::containers::menu::MenuConfig::MENU_CONFIG_TAG)
            });
            if in_menu {
                painter.rect_stroke(
                    rect.shrink2(vec2(1.0, 1.5)),
                    radius,
                    Stroke::new(1.0, pal.accent.gamma_multiply(0.75)),
                    egui::StrokeKind::Inside,
                );
            } else {
                theme::paint_focus_ring(
                    painter,
                    rect,
                    radius.ne,
                    pal.focus,
                );
            }
        }
        if enabled && menu_area_ui_id(ui).is_some() {
            let parent_ui_id = menu_area_ui_id(ui).unwrap_or_else(|| ui.id());
            let label_clone = self.label.clone();
            menu_nav_register_with(ui, &response, false, &label_clone, parent_ui_id);
        }
        response.widget_info(|| {
            egui::WidgetInfo::labeled(egui::WidgetType::Button, enabled, &self.label)
        });
        response
    }
}

#[derive(Clone)]
pub struct MenuNavEntry {
    pub id: Id,
    pub rect: Rect,
    pub parent_ui_id: Id,
    pub is_submenu: bool,
    pub label: String,
}

const MENU_NAV_KEY: &str = "kv-menu-nav-entries";

fn menu_root_key() -> Id {
    Id::new("kv-menu-nav-root")
}

/// 找到菜单项所属的菜单弹层 `Ui`（Area 根 Ui，其 stack.id 等于弹层 Area id）。
fn menu_area_ui_id(ui: &Ui) -> Option<Id> {
    let mut found = None;
    for stack in ui.stack().iter() {
        if matches!(
            stack.kind(),
            Some(egui::UiKind::Menu) | Some(egui::UiKind::Popup)
        ) {
            found = Some(stack.id);
            break;
        }
    }
    found
}

fn menu_nav_register(ui: &Ui, resp: &Response, is_submenu: bool, label: &str) {
    let parent_id = menu_area_ui_id(ui).unwrap_or_else(|| ui.id());
    menu_nav_register_with(ui, resp, is_submenu, label, parent_id);
}

fn menu_nav_register_with(ui: &Ui, resp: &Response, is_submenu: bool, label: &str, parent_id: Id) {
    let layer_id = ui.layer_id();
    let ctx = ui.ctx().clone();
    let entry = MenuNavEntry {
        id: resp.id,
        rect: resp.rect,
        parent_ui_id: parent_id,
        is_submenu,
        label: label.to_string(),
    };
    let submenu_stack = menu_submenu_stack(&ctx);
    let pass = ctx.cumulative_frame_nr();
    ctx.data_mut(|d| {
        let map_key = Id::new(MENU_NAV_KEY);
        let (mut by_parent, mut last_pass) = d
            .get_temp::<(std::collections::HashMap<Id, Vec<MenuNavEntry>>, u64)>(map_key)
            .unwrap_or_default();
        if last_pass != pass {
            by_parent.clear();
            last_pass = pass;
        }
        let list = by_parent.entry(parent_id).or_default();
        if let Some(existing) = list.iter_mut().find(|e| e.id == entry.id) {
            existing.rect = entry.rect;
        } else {
            list.push(entry);
        }
        d.insert_temp(map_key, (by_parent, last_pass));
        let drawn_key = Id::new("kv-menu-drawn-parents");
        let mut drawn = d
            .get_temp::<(u64, std::collections::HashSet<Id>)>(drawn_key)
            .unwrap_or_default();
        if drawn.0 != pass {
            drawn = (pass, std::collections::HashSet::new());
        }
        drawn.1.insert(parent_id);
        d.insert_temp(drawn_key, drawn);
        if !submenu_stack.contains(&parent_id) {
            let key = menu_root_key();
            if d.get_temp::<Id>(key).is_none() {
                d.insert_temp(key, parent_id);
                d.insert_temp(Id::new("kv-menu-root-layer"), layer_id);
            }
        }
    });
}

pub fn menu_nav_begin_frame(ctx: &egui::Context, any_menu_open: bool) {
    let any_submenu_open = !menu_submenu_stack(ctx).is_empty();
    let open_now = any_menu_open || any_submenu_open;
    let was_open = ctx.data_mut(|d| {
        let prev = d.get_temp::<bool>(Id::new("kv-menu-any-open-prev")).unwrap_or(false);
        d.insert_temp(Id::new("kv-menu-any-open-prev"), open_now);
        prev
    });
    if !open_now {
        close_all_submenus(ctx);
        ctx.data_mut(|d| {
            d.remove::<(std::collections::HashMap<Id, Vec<MenuNavEntry>>, u64)>(Id::new(MENU_NAV_KEY));
            d.remove::<Id>(menu_root_key());
            d.remove::<std::collections::HashSet<Id>>(Id::new("kv-esc-suppressed-subs"));
        });
        if was_open {
            ctx.memory_mut(|m| {
                if let Some(id) = m.focused() {
                    m.surrender_focus(id);
                }
            });
        }
    }
}

pub fn menu_nav_entries_for(ctx: &egui::Context, parent_id: Id) -> Vec<MenuNavEntry> {
    ctx.data(|d| {
        d.get_temp::<(std::collections::HashMap<Id, Vec<MenuNavEntry>>, u64)>(Id::new(MENU_NAV_KEY))
            .and_then(|(map, _)| map.get(&parent_id).cloned())
            .unwrap_or_default()
    })
}

pub fn menu_nav_root_parent(ctx: &egui::Context) -> Option<Id> {
    ctx.data(|d| d.get_temp::<Id>(menu_root_key()))
}

fn submenu_open_key(sub_id: Id) -> Id {
    sub_id.with("kv-open")
}

fn menu_submenu_stack(ctx: &egui::Context) -> Vec<Id> {
    ctx.data(|d| {
        d.get_temp::<Vec<Id>>(Id::new("kv-open-submenu-stack"))
            .unwrap_or_default()
    })
}

fn clear_menu_state_open_item(ctx: &egui::Context, menu_area_id: Id, child_sub_id: Id) {
    egui::containers::menu::MenuState::from_id(ctx, menu_area_id, |s| {
        if s.open_item == Some(child_sub_id) {
            s.open_item = None;
        }
    });
}

fn surrender_focus_in_submenus(ctx: &egui::Context, removed: &[Id]) {
    if removed.is_empty() {
        return;
    }
    let Some(focused) = ctx.memory(|m| m.focused()) else {
        return;
    };
    let entries_key = Id::new(MENU_NAV_KEY);
    let in_removed = ctx.data(|d| {
        d.get_temp::<(std::collections::HashMap<Id, Vec<MenuNavEntry>>, u64)>(entries_key)
            .map(|(map, _)| {
                removed.iter().any(|sub_id| {
                    map.get(sub_id)
                        .is_some_and(|list| list.iter().any(|e| e.id == focused))
                })
            })
            .unwrap_or(false)
    });
    if in_removed {
        ctx.memory_mut(|m| m.surrender_focus(focused));
    }
}

fn set_submenu_open(ctx: &egui::Context, sub_id: Id, open: bool) {
    let mut removed = Vec::new();
    let mut parent_area = None;
    ctx.data_mut(|d| {
        let mut stack: Vec<Id> = d
            .get_temp(Id::new("kv-open-submenu-stack"))
            .unwrap_or_default();
        if open {
            if !stack.contains(&sub_id) {
                stack.push(sub_id);
            }
            d.insert_temp(submenu_open_key(sub_id), true);
        } else {
            parent_area = d.get_temp::<Id>(sub_id.with("kv-parent-area"));
            if let Some(pos) = stack.iter().position(|id| *id == sub_id) {
                removed = stack.split_off(pos);
                for id in &removed {
                    d.insert_temp(submenu_open_key(*id), false);
                }
            } else {
                d.insert_temp(submenu_open_key(sub_id), false);
            }
        }
        d.insert_temp(Id::new("kv-open-submenu-stack"), stack);
    });
    if let Some(pid) = parent_area {
        clear_menu_state_open_item(ctx, pid, sub_id);
    }
    for id in &removed {
        egui::containers::menu::MenuState::from_id(ctx, *id, |s| s.open_item = None);
        clear_menu_state_open_item(ctx, *id, *id);
        egui::Popup::close_id(ctx, *id);
    }
    surrender_focus_in_submenus(ctx, &removed);
}

pub fn close_all_submenus(ctx: &egui::Context) {
    let stack = menu_submenu_stack(ctx);
    let parent_ids: Vec<Id> = ctx.data(|d| {
        stack
            .iter()
            .filter_map(|id| d.get_temp::<Id>(id.with("kv-parent-area")))
            .collect()
    });
    ctx.data_mut(|d| {
        for sub_id in &stack {
            d.insert_temp(submenu_open_key(*sub_id), false);
        }
        d.insert_temp(Id::new("kv-open-submenu-stack"), Vec::<Id>::new());
    });
    for (sub_id, pid) in stack.iter().zip(parent_ids.iter()) {
        clear_menu_state_open_item(ctx, *pid, *sub_id);
    }
    for sub_id in &stack {
        egui::containers::menu::MenuState::from_id(ctx, *sub_id, |s| s.open_item = None);
        egui::Popup::close_id(ctx, *sub_id);
    }
    surrender_focus_in_submenus(ctx, &stack);
}

pub fn close_all_menus(ctx: &egui::Context) {
    close_all_submenus(ctx);
    egui::Popup::close_all(ctx);
    ctx.data_mut(|d| d.remove::<Id>(menu_root_key()));
    ctx.memory_mut(|m| m.stop_text_input());
}



/// 菜单是否正在接管键盘（任意菜单、右键菜单或自绘子菜单打开）。
pub fn menu_keyboard_active(ctx: &egui::Context) -> bool {
    egui::Popup::is_any_open(ctx)
        || !menu_submenu_stack(ctx).is_empty()
        || ctx.data(|d| d.get_temp::<bool>(Id::new("kv-ctx-menu-open")).unwrap_or(false))
}

fn active_menu_parent(ctx: &egui::Context) -> Option<Id> {
    let stack = menu_submenu_stack(ctx);
    for id in stack.into_iter().rev() {
        if ctx.data(|d| d.get_temp::<bool>(submenu_open_key(id)).unwrap_or(false)) {
            return Some(id);
        }
    }
    menu_nav_root_parent(ctx)
}

pub fn menu_esc_step(ctx: &egui::Context) -> bool {
    let stack: Vec<Id> = menu_submenu_stack(ctx)
        .into_iter()
        .filter(|id| ctx.data(|d| d.get_temp::<bool>(submenu_open_key(*id)).unwrap_or(false)))
        .collect();
    if let Some(last) = stack.last().copied() {
        set_submenu_open(ctx, last, false);
        // 在上一层菜单里找回指向该子菜单的按钮并恢复焦点，同时抑制悬停自动重开直到鼠标移出该行
        let parent_of_last = parent_menu_of_submenu(ctx, last);
        if let Some(pid) = parent_of_last {
            if let Some(parent_entry) = menu_nav_entries_for(ctx, pid)
                .into_iter()
                .find(|e| egui::containers::menu::SubMenu::id_from_widget_id(e.id) == last)
            {
                set_esc_sub_suppress(ctx, last, true);
                ctx.memory_mut(|m| m.request_focus(parent_entry.id));
            }
        }
        ctx.request_repaint();
        return true;
    }
    false
}

fn parent_menu_of_submenu(ctx: &egui::Context, sub_id: Id) -> Option<Id> {
    menu_parent_area_of(ctx, sub_id).or_else(|| menu_nav_root_parent(ctx))
}

pub fn menu_focus_step(ctx: &egui::Context, delta: i32) {
    let Some(parent) = active_menu_parent(ctx) else { return };
    let items = menu_nav_entries_for(ctx, parent);
    if items.is_empty() {
        return;
    }
    let current = ctx.memory(|m| m.focused());
    let cur_idx = current.and_then(|cid| items.iter().position(|e| e.id == cid));
    let next_idx = match cur_idx {
        Some(i) => ((i as i32 + delta).rem_euclid(items.len() as i32)) as usize,
        None if delta < 0 => items.len() - 1,
        None => 0,
    };
    ctx.memory_mut(|m| m.request_focus(items[next_idx].id));
}

pub fn menu_nav_focused_entry(ctx: &egui::Context) -> Option<MenuNavEntry> {
    let parent = active_menu_parent(ctx)?;
    let cur = ctx.memory(|m| m.focused())?;
    menu_nav_entries_for(ctx, parent).into_iter().find(|e| e.id == cur)
}

/// 键盘 → 或 Enter：展开指定子菜单，并把焦点移到其第一项。
pub fn menu_open_submenu_and_focus(ctx: &egui::Context, parent_id: Id) {
    let sub_id = egui::containers::menu::SubMenu::id_from_widget_id(parent_id);
    let parent_area = active_menu_parent(ctx).unwrap_or(parent_id);
    open_submenu_branch(ctx, parent_area, sub_id);
    ctx.data_mut(|d| {
        d.insert_temp(sub_id.with("kv-parent-area"), parent_area);
        d.insert_temp(Id::new("kv-pending-submenu-focus"), sub_id);
    });
}

fn menu_parent_area_of(ctx: &egui::Context, sub_id: Id) -> Option<Id> {
    ctx.data(|d| d.get_temp::<Id>(sub_id.with("kv-parent-area")))
}

pub fn menu_flush_pending_focus(ctx: &egui::Context) {
    if let Some(sub_id) = ctx.data(|d| d.get_temp::<Id>(Id::new("kv-pending-submenu-focus"))) {
        menu_flush_pending_focus_for(ctx, sub_id);
    }
}

fn menu_flush_pending_focus_for(ctx: &egui::Context, sub_id: Id) {
    let pending = ctx.data(|d| d.get_temp::<Id>(Id::new("kv-pending-submenu-focus")));
    if pending != Some(sub_id) {
        return;
    }
    let children = menu_nav_entries_for(ctx, sub_id);
    if children.is_empty() {
        return;
    }
    ctx.data_mut(|d| d.remove::<Id>(Id::new("kv-pending-submenu-focus")));
    ctx.memory_mut(|m| m.request_focus(children[0].id));
}

pub fn menu_leave_submenu_to_parent(ctx: &egui::Context) -> bool {
    let stack = menu_submenu_stack(ctx);
    let Some(last) = stack.last().copied() else { return false };
    set_submenu_open(ctx, last, false);
    if let Some(pid) = parent_menu_of_submenu(ctx, last) {
        if let Some(parent_entry) = menu_nav_entries_for(ctx, pid)
            .into_iter()
            .find(|e| egui::containers::menu::SubMenu::id_from_widget_id(e.id) == last)
        {
            ctx.memory_mut(|m| m.request_focus(parent_entry.id));
        }
    }
    true
}

/// 在 raw_input_hook 中处理方向键：直接移除方向键事件再移动焦点，避免 egui 内置焦点导航叠加导致跳格。
/// 返回 true 表示本次方向键已被菜单消费。
pub fn handle_menu_arrows_raw(ctx: &egui::Context, raw: &mut egui::RawInput) -> bool {
    if !menu_keyboard_active(ctx) || ctx.text_edit_focused() {
        return false;
    }
    let has_nav_key = raw.events.iter().any(|e| {
        matches!(
            e,
            egui::Event::Key { key, pressed: true, .. }
                if matches!(
                    key,
                    egui::Key::ArrowDown
                        | egui::Key::ArrowUp
                        | egui::Key::ArrowLeft
                        | egui::Key::ArrowRight
                        | egui::Key::Tab
                )
        )
    });
    if !has_nav_key {
        return false;
    }
    let shift_held = raw.modifiers.shift;
    let keys: Vec<(egui::Key, bool)> = raw
        .events
        .iter()
        .filter_map(|e| match e {
            egui::Event::Key { key, pressed: true, modifiers, .. }
                if matches!(
                    key,
                    egui::Key::ArrowDown
                        | egui::Key::ArrowUp
                        | egui::Key::ArrowLeft
                        | egui::Key::ArrowRight
                        | egui::Key::Tab
                ) =>
            {
                Some((*key, modifiers.shift || (shift_held && *key == egui::Key::Tab)))
            }
            _ => None,
        })
        .collect();
    raw.events.retain(|e| {
        !matches!(
            e,
            egui::Event::Key { key, .. }
                if matches!(
                    key,
                    egui::Key::ArrowDown
                        | egui::Key::ArrowUp
                        | egui::Key::ArrowLeft
                        | egui::Key::ArrowRight
                        | egui::Key::Tab
                )
        )
    });
    for (key, shift) in keys {
        match key {
            egui::Key::ArrowDown => menu_focus_step(ctx, 1),
            egui::Key::ArrowUp => menu_focus_step(ctx, -1),
            egui::Key::Tab => menu_focus_step(ctx, if shift { -1 } else { 1 }),
            egui::Key::ArrowRight => {
                if let Some(entry) = menu_nav_focused_entry(ctx) {
                    if entry.is_submenu {
                        menu_open_submenu_and_focus(ctx, entry.id);
                    }
                }
            }
            egui::Key::ArrowLeft => {
                let _ = menu_leave_submenu_to_parent(ctx);
            }
            _ => {}
        }
    }
    ctx.request_repaint();
    true
}

/// 在 logic() 中调用：清理已关闭菜单的状态并处理待落焦。
pub fn handle_menu_keyboard(ctx: &egui::Context, canvas_ctx_open: bool) {
    menu_nav_begin_frame(ctx, egui::Popup::is_any_open(ctx) || canvas_ctx_open);
    if canvas_ctx_open {
        ctx.data_mut(|d| d.insert_temp(menu_root_key(), Id::new("canvas-ctx-menu")));
    }
    // 若菜单链的祖先层已经不再可见（例如点击画布外部关掉了主菜单），立即收掉所有子菜单。
    let stack = menu_submenu_stack(ctx);
    if !stack.is_empty() {
        let broken = stack.iter().any(|sub_id| {
            let direct_parent = menu_parent_area_of(ctx, *sub_id);
            let alive = match direct_parent {
                Some(pid) => {
                    let lid = egui::LayerId::new(egui::Order::Foreground, pid);
                    ctx.memory(|m| m.areas().is_visible(&lid))
                }
                None => false,
            };
            // 根菜单不在打开栈里时，检查根菜单是否仍可见
            let root_ok = match menu_nav_root_parent(ctx) {
                Some(root_id) => {
                    let rlid = egui::LayerId::new(egui::Order::Foreground, root_id);
                    ctx.memory(|m| m.areas().is_visible(&rlid))
                }
                None => egui::Popup::is_any_open(ctx) || canvas_ctx_open,
            };
            !alive || !root_ok
        });
        if broken {
            close_all_menus(ctx);
            return;
        }
    }
    menu_flush_pending_focus(ctx);
}

pub fn mark_ctx_menu_open(ctx: &egui::Context, open: bool) {
    ctx.data_mut(|d| d.insert_temp(Id::new("kv-ctx-menu-open"), open));
}

/// 在 raw_input_hook 中拦截菜单外部点击：返回 true 表示已吞掉一次菜单外点击，调用方应关闭所有菜单。
/// 点击右上角 `···` 按钮本身会放行给它自己的开关逻辑，避免"先关又开"。
pub fn swallow_menu_outside_press(ctx: &egui::Context, raw: &mut egui::RawInput) -> bool {
    let pending_key = Id::new("kv-swallow-release-btns");
    let mut pending: Vec<egui::PointerButton> = ctx
        .data(|d| d.get_temp::<Vec<egui::PointerButton>>(pending_key).unwrap_or_default());

    let released_now: Vec<egui::PointerButton> = raw
        .events
        .iter()
        .filter_map(|e| match e {
            egui::Event::PointerButton { button, pressed: false, .. } => Some(*button),
            _ => None,
        })
        .collect();
    pending.retain(|b| !released_now.contains(b));

    if !pending.is_empty() {
        raw.events.retain(|e| match e {
            egui::Event::PointerButton { button, .. } => !pending.contains(button),
            _ => true,
        });
    }

    if !menu_keyboard_active(ctx) {
        if !pending.is_empty() {
            ctx.data_mut(|d| d.insert_temp(pending_key, Vec::<egui::PointerButton>::new()));
        }
        return false;
    }

    // 屏幕上当前可见的所有前景菜单弹层矩形（主菜单、右键菜单、子菜单、下拉框都在 Order::Foreground）
    let menu_rects: Vec<Rect> = ctx.memory(|m| {
        m.layer_ids()
            .filter(|lid| lid.order == egui::Order::Foreground && m.areas().is_visible(lid))
            .filter_map(|lid| m.area_rect(lid.id))
            .collect()
    });
    let more_btn_rect = ctx.data(|d| d.get_temp::<Rect>(Id::new("kv-more-menu-btn-rect")));
    let dropdown_btn_rects: Vec<Rect> = ctx.data(|d| {
        d.get_temp::<(Vec<Rect>, u64)>(Id::new("kv-dropdown-btn-rects"))
            .map(|(l, _)| l)
            .unwrap_or_default()
    });

    let outside_presses: Vec<(egui::Pos2, egui::PointerButton)> = raw
        .events
        .iter()
        .filter_map(|e| match e {
            egui::Event::PointerButton { pos, pressed: true, button, .. } => Some((*pos, *button)),
            _ => None,
        })
        .filter(|(pos, _)| {
            if more_btn_rect.is_some_and(|r| r.contains(*pos))
                || dropdown_btn_rects.iter().any(|r| r.contains(*pos))
            {
                return false;
            }
            !menu_rects.iter().any(|r| r.expand(4.0).contains(*pos))
        })
        .collect();

    if outside_presses.is_empty() {
        ctx.data_mut(|d| d.insert_temp(pending_key, pending));
        return false;
    }

    for (pos, btn) in &outside_presses {
        if !pending.contains(btn) {
            pending.push(*btn);
        }
        raw.events.retain(|e| match e {
            egui::Event::PointerButton { pos: ep, button: eb, .. } => {
                eb != btn || (*ep - *pos).length() >= 1.0
            }
            _ => true,
        });
    }
    ctx.data_mut(|d| d.insert_temp(pending_key, pending));
    true
}

pub fn menu_scroll_area(ui: &mut Ui, max_h: Option<f32>, add: impl FnOnce(&mut Ui)) {
    ui.scope(|ui| {
        ui.spacing_mut().scroll.floating = false;
        ui.spacing_mut().scroll.bar_width = 5.0;
        ui.spacing_mut().scroll.bar_inner_margin = 4.0;
        ui.spacing_mut().scroll.bar_outer_margin = 2.0;
        let mut sa = egui::ScrollArea::vertical()
            .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::VisibleWhenNeeded)
            .auto_shrink([false, true]);
        if let Some(h) = max_h {
            sa = sa.max_height(h);
        }
        sa.show(ui, |ui| {
            let w = (ui.available_width() - 4.0).max(120.0);
            ui.set_width(w);
            add(ui);
        });
    });
}

/// 右键/下拉菜单行（图标 + 文本 + 快捷键）
pub fn menu_item(
    ui: &mut Ui,
    icon: Option<Icon>,
    label: &str,
    shortcut: &str,
    danger: bool,
) -> Response {
    let pal = theme::active_palette();
    let width = ui.available_width().max(24.0);
    let height = theme::size::BUTTON;
    let (rect, response) = ui.allocate_exact_size(vec2(width, height), Sense::click());
    menu_nav_register(ui, &response, false, label);
    if response.has_focus() {
        ui.scroll_to_rect(rect, None);
    }
    let active = response.hovered() || response.is_pointer_button_down_on() || response.has_focus();
    let t = theme::anim_bool(ui.ctx(), response.id.with("h"), active, theme::Motion::Fast);
    let danger_t = if danger {
        theme::anim_bool(ui.ctx(), response.id.with("danger"), active, theme::Motion::Fast)
    } else {
        0.0
    };
    let painter = ui.painter();
    if t > 0.01 {
        let bg = if danger {
            pal.danger.gamma_multiply(0.12 * t)
        } else {
            pal.selection_bg.gamma_multiply(t)
        };
        painter.rect_filled(rect.shrink2(vec2(0.0, 1.0)), theme::RADIUS_CONTROL, bg);
    }
    let danger_fg = if theme::is_dark() {
        pal.danger
    } else {
        Color32::from_rgb(192, 53, 64)
    };
    let fg = if danger {
        danger_fg
    } else if response.hovered() {
        pal.ink
    } else {
        pal.ink_soft
    };
    let icon_col = if danger {
        theme::lerp_color(danger_fg.gamma_multiply(0.85), danger_fg, t.max(danger_t))
    } else {
        fg
    };
    if let Some(ic) = icon {
        icons::draw(
            painter,
            ic,
            pos2(rect.min.x + 15.0, rect.center().y),
            15.0,
            icon_col,
        );
    }
    let short_avail = if shortcut.is_empty() {
        (width - 46.0).max(24.0)
    } else {
        let sw = painter
            .layout_no_wrap(shortcut.to_string(), theme::font_regular(11.0), pal.muted)
            .size()
            .x;
        (width - 46.0 - sw - 14.0).max(24.0)
    };
    let lbl = ellipsize_label(painter, label, theme::font_label(), short_avail);
    let text_col = if danger { danger_fg } else { pal.ink };
    painter.text(
        pos2(rect.min.x + 32.0, rect.center().y),
        Align2::LEFT_CENTER,
        lbl,
        theme::font_label(),
        text_col,
    );
    if !shortcut.is_empty() {
        painter.text(
            pos2(rect.max.x - 12.0, rect.center().y),
            Align2::RIGHT_CENTER,
            shortcut,
            theme::font_regular(11.0),
            pal.muted,
        );
    }
    if response.hovered() {
        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
    }
    if response.has_focus() && !response.hovered() {
        painter.rect_stroke(
            rect.shrink2(vec2(1.0, 1.5)),
            theme::RADIUS_CONTROL,
            Stroke::new(1.0, pal.accent.gamma_multiply(0.55)),
            egui::StrokeKind::Inside,
        );
    }
    response.widget_info(|| {
        egui::WidgetInfo::labeled(egui::WidgetType::Button, true, label)
    });
    response
}

pub fn menu_item_sub(ui: &mut Ui, icon: Option<Icon>, label: &str) -> Response {
    let pal = theme::active_palette();
    let response = menu_item(ui, icon, label, "", false);
    let rect = response.rect;
    let color = if response.hovered() { pal.ink } else { pal.muted };
    icons::draw(
        ui.painter(),
        Icon::ChevronRight,
        pos2(rect.max.x - 14.0, rect.center().y),
        14.0,
        color,
    );
    response
}

fn esc_suppressed_subs(ctx: &egui::Context) -> std::collections::HashSet<Id> {
    ctx.data(|d| {
        d.get_temp::<std::collections::HashSet<Id>>(Id::new("kv-esc-suppressed-subs"))
            .unwrap_or_default()
    })
}

fn set_esc_sub_suppress(ctx: &egui::Context, sub_id: Id, on: bool) {
    ctx.data_mut(|d| {
        let mut set = d
            .get_temp::<std::collections::HashSet<Id>>(Id::new("kv-esc-suppressed-subs"))
            .unwrap_or_default();
        if on {
            set.insert(sub_id);
        } else {
            set.remove(&sub_id);
        }
        d.insert_temp(Id::new("kv-esc-suppressed-subs"), set);
    });
}

fn menu_open_delay_elapsed(ui: &Ui, resp: &Response, key: &str, sub_id: Id) -> bool {
    let ctx = ui.ctx();
    let id = resp.id.with(("menu-open", key));
    let now = ctx.input(|i| i.time);
    if esc_suppressed_subs(ctx).contains(&sub_id) {
        ctx.data_mut(|d| d.remove::<f64>(id));
        if !resp.hovered() {
            set_esc_sub_suppress(ctx, sub_id, false);
        }
        return false;
    }
    if !resp.hovered() {
        ctx.data_mut(|d| d.remove::<f64>(id));
        return false;
    }
    let since = ctx.data_mut(|d| {
        let cur = d.get_temp::<f64>(id).unwrap_or(now);
        d.insert_temp(id, cur);
        cur
    });
    let delay = 0.15;
    if now - since >= delay {
        return true;
    }
    ctx.request_repaint_after(std::time::Duration::from_secs_f64(delay - (now - since)));
    false
}

/// 自绘外观的子菜单项：行外观与 `menu_item` 完全一致，右侧画 `>` 箭头。
/// 悬停 0.15s 或点击展开，键盘 → / Enter 由主循环统一展开并聚焦子菜单项；子菜单向左飞出，左侧空间不足自动向右。
pub fn menu_submenu<R>(
    ui: &mut Ui,
    icon: Option<Icon>,
    label: &str,
    add_contents: impl FnOnce(&mut Ui) -> R,
) -> Response {
    let pal = theme::active_palette();
    let parent_ui_id = menu_area_ui_id(ui).unwrap_or_else(|| ui.id());
    let id = ui.id().with(("menu-sub", label));
    let width = ui.available_width().max(120.0);
    let height = theme::size::BUTTON;
    let (rect, _) = ui.allocate_exact_size(vec2(width, height), Sense::click());
    let sub_id = egui::containers::menu::SubMenu::id_from_widget_id(id);
    let mut is_open = ui
        .ctx()
        .data(|d| d.get_temp::<bool>(submenu_open_key(sub_id)).unwrap_or(false));

    let response = ui.interact(rect, id, Sense::click());
    menu_nav_register(ui, &response, true, label);
    if response.has_focus() {
        ui.scroll_to_rect(rect, None);
    }
    let hovered_or_open = response.hovered() || is_open || response.has_focus();
    let t = theme::anim_bool(ui.ctx(), id.with("h"), hovered_or_open, theme::Motion::Fast);
    if t > 0.01 {
        ui.painter().rect_filled(
            rect.shrink2(vec2(0.0, 1.0)),
            theme::RADIUS_CONTROL,
            pal.selection_bg.gamma_multiply(t),
        );
    }
    if let Some(ic) = icon {
        icons::draw(
            ui.painter(),
            ic,
            pos2(rect.min.x + 15.0, rect.center().y),
            15.0,
            if hovered_or_open { pal.ink } else { pal.ink_soft },
        );
    }
    ui.painter().text(
        pos2(rect.min.x + 32.0, rect.center().y),
        Align2::LEFT_CENTER,
        label,
        theme::font_label(),
        pal.ink,
    );
    let arrow_col = if hovered_or_open { pal.ink } else { pal.muted };
    icons::draw(
        ui.painter(),
        Icon::ChevronRight,
        pos2(rect.max.x - 14.0, rect.center().y),
        14.0,
        arrow_col,
    );
    if response.hovered() {
        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
    }
    if response.has_focus() && !response.hovered() {
        ui.painter().rect_stroke(
            rect.shrink2(vec2(1.0, 1.5)),
            theme::RADIUS_CONTROL,
            Stroke::new(1.0, pal.accent.gamma_multiply(0.55)),
            egui::StrokeKind::Inside,
        );
    }

    let ctx = ui.ctx().clone();
    let stack_now = menu_submenu_stack(&ctx);
    if !is_open && !stack_now.contains(&sub_id) {
        // 外部已收起本层
        is_open = false;
    }

    if is_open {
        set_esc_sub_suppress(&ctx, sub_id, false);
    }
    let hover_open = !is_open
        && response.hovered()
        && menu_open_delay_elapsed(ui, &response, label, sub_id);
    let clicked = response.clicked();
    if hover_open || (clicked && !is_open) {
        open_submenu_branch(&ctx, parent_ui_id, sub_id);
        is_open = true;
    } else if clicked && is_open {
        close_submenu_from(&ctx, sub_id);
        is_open = false;
    }

    ctx.data_mut(|d| d.insert_temp(sub_id.with("kv-parent-area"), parent_ui_id));
    egui::containers::menu::MenuState::from_id(&ctx, parent_ui_id, |s| {
        s.open_item = if is_open { Some(sub_id) } else if s.open_item == Some(sub_id) { None } else { s.open_item };
    });
    let frame = Frame::new()
        .fill(pal.surface)
        .stroke(Stroke::new(1.0, pal.border_strong))
        .corner_radius(theme::RADIUS_PANEL)
        .inner_margin(eframe::egui::Margin::same(6))
        .shadow(pal.shadow_panel);

    let was_open = is_open;
    let mut popup_inner: Option<egui::InnerResponse<()>> = None;
    if is_open {
        let prev_size = egui::AreaState::load(&ctx, sub_id)
            .and_then(|s| s.size)
            .unwrap_or(vec2(240.0, 240.0));
        let screen_rect = ctx.content_rect();
        let alts = [
            egui::RectAlign::LEFT_START,
            egui::RectAlign::RIGHT_START,
            egui::RectAlign::LEFT_END,
            egui::RectAlign::RIGHT_END,
        ];
        let best = egui::RectAlign::find_best_align(
            std::iter::once(egui::RectAlign::LEFT_START).chain(alts),
            screen_rect,
            rect,
            2.0,
            prev_size,
        )
        .unwrap_or(egui::RectAlign::LEFT_START);
        let pos = best.align_rect(&rect, prev_size, 2.0).min;
        let menu_cfg = egui::containers::menu::MenuConfig::new()
            .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside);
        let area_resp = egui::Area::new(sub_id)
            .order(egui::Order::Foreground)
            .fixed_pos(pos)
            .constrain_to(screen_rect)
            .layout(egui::Layout::top_down_justified(egui::Align::Min))
            .info(
                egui::UiStackInfo::new(egui::UiKind::Menu)
                    .with_tag_value(egui::containers::menu::MenuConfig::MENU_CONFIG_TAG, menu_cfg),
            )
            .fade_in(false)
            .show(&ctx, |sub_ui| {
                frame.show(sub_ui, |sub_ui| {
                    let screen_h = sub_ui.ctx().content_rect().height();
                    sub_ui.set_min_width(210.0);
                    sub_ui.set_max_width(248.0);
                    sub_ui.spacing_mut().item_spacing = vec2(0.0, 1.0);
                    if screen_h < 520.0 {
                        sub_ui.scope(|sub_ui| {
                            sub_ui.spacing_mut().scroll.floating = false;
                            sub_ui.spacing_mut().scroll.bar_width = 5.0;
                            sub_ui.spacing_mut().scroll.bar_inner_margin = 4.0;
                            sub_ui.spacing_mut().scroll.bar_outer_margin = 2.0;
                            egui::ScrollArea::vertical()
                                .max_height((screen_h - 40.0).max(180.0))
                                .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::VisibleWhenNeeded)
                                .auto_shrink([false, true])
                                .show(sub_ui, |sub_ui| {
                                    let w = (sub_ui.available_width() - 4.0).max(180.0);
                                    sub_ui.set_width(w);
                                    sub_ui.spacing_mut().item_spacing = vec2(0.0, 1.0);
                                    add_contents(sub_ui);
                                });
                        });
                    } else {
                        add_contents(sub_ui);
                    }
                });
            });
        egui::containers::menu::MenuState::mark_shown(&ctx, sub_id);
        popup_inner = Some(egui::InnerResponse {
            inner: (),
            response: area_resp.response,
        });
    }
    menu_flush_pending_focus_for(&ctx, sub_id);

    if was_open || is_open {
        sync_submenu_stack(&ctx, parent_ui_id, sub_id);
        if let Some(popup) = &popup_inner {
            ctx.data_mut(|d| d.insert_temp(sub_id.with("kv-area-rect"), popup.response.rect));
            if popup.response.should_close() {
                close_all_menus(&ctx);
                return response;
            }
        }
    }
    if is_open {
        if let Some(popup) = &popup_inner {
            let sub_rect = popup.response.rect;
            let parent_rect = menu_area_rect(ui).unwrap_or(rect);
            let close_key = sub_id.with("kv-hover-leave");
            let (pos_opt, window_focused, moving_towards) = ctx.input(|i| {
                (
                    i.pointer.hover_pos(),
                    i.focused,
                    i.pointer.is_moving_towards_rect(&sub_rect.expand(8.0)),
                )
            });
            let inside_direct = pos_opt.is_some_and(|pos| {
                rect.expand(4.0).contains(pos)
                    || sub_rect.expand(4.0).contains(pos)
                    || parent_rect.expand(4.0).contains(pos)
            });
            let in_horizontal_gap = pos_opt.is_some_and(|pos| {
                let sub_on_left = sub_rect.center().x < parent_rect.center().x;
                let (gx_min, gx_max) = if sub_on_left {
                    (sub_rect.max.x - 2.0, parent_rect.min.x + 2.0)
                } else {
                    (parent_rect.max.x - 2.0, sub_rect.min.x + 2.0)
                };
                let row_h = rect.height();
                let band_min = rect.min.y.min(sub_rect.min.y) - 8.0;
                let band_max = (rect.max.y + row_h * 2.0).min(sub_rect.max.y) + 8.0;
                pos.x >= gx_min && pos.x <= gx_max && pos.y >= band_min && pos.y <= band_max
            });
            let in_deeper = pos_opt.is_some_and(|pos| deeper_child_contains_pointer(&ctx, sub_id, pos));
            let should_hold = window_focused
                && (inside_direct || in_deeper || (in_horizontal_gap && moving_towards));

            if should_hold {
                ctx.data_mut(|d| d.remove::<f64>(close_key));
            } else {
                let now = ctx.input(|i| i.time);
                let elapsed = ctx.data_mut(|d| {
                    let cur = d.get_temp::<f64>(close_key).unwrap_or(now);
                    d.insert_temp(close_key, cur);
                    now - cur
                });
                let delay = if window_focused { 0.25 } else { 0.05 };
                if elapsed >= delay {
                    ctx.data_mut(|d| d.remove::<f64>(close_key));
                    if menu_submenu_stack(&ctx).contains(&sub_id) {
                        close_submenu_from(&ctx, sub_id);
                        ctx.request_repaint();
                    }
                } else {
                    let rem = (delay - elapsed).max(0.02);
                    ctx.request_repaint_after(std::time::Duration::from_secs_f64(rem));
                }
            }
        }
    }

    response
}

fn menu_area_rect(ui: &Ui) -> Option<Rect> {
    ui.stack().iter().find_map(|stack| {
        if matches!(stack.kind(), Some(egui::UiKind::Menu) | Some(egui::UiKind::Popup)) {
            Some(stack.min_rect)
        } else {
            None
        }
    })
}

fn sync_submenu_stack(ctx: &egui::Context, parent_id: Id, sub_id: Id) {
    ctx.data_mut(|d| {
        let mut stack: Vec<Id> = d
            .get_temp(Id::new("kv-open-submenu-stack"))
            .unwrap_or_default();
        if stack.contains(&sub_id) {
            return;
        }
        let insert_at = stack
            .iter()
            .position(|id| *id == parent_id)
            .map(|p| p + 1)
            .unwrap_or(stack.len());
        let removed: Vec<Id> = stack.split_off(insert_at);
        for id in removed {
            d.insert_temp(submenu_open_key(id), false);
        }
        stack.push(sub_id);
        d.insert_temp(Id::new("kv-open-submenu-stack"), stack);
        d.insert_temp(submenu_open_key(sub_id), true);
    });
}

fn open_submenu_branch(ctx: &egui::Context, parent_id: Id, sub_id: Id) {
    ctx.data_mut(|d| {
        let mut stack: Vec<Id> = d
            .get_temp(Id::new("kv-open-submenu-stack"))
            .unwrap_or_default();
        let keep_len = stack
            .iter()
            .position(|id| *id == parent_id)
            .map(|p| p + 1)
            .unwrap_or(0);
        let removed: Vec<Id> = stack.split_off(keep_len);
        for id in removed {
            d.insert_temp(submenu_open_key(id), false);
        }
        stack.push(sub_id);
        d.insert_temp(Id::new("kv-open-submenu-stack"), stack);
        d.insert_temp(submenu_open_key(sub_id), true);
    });
}

fn close_submenu_from(ctx: &egui::Context, sub_id: Id) {
    set_submenu_open(ctx, sub_id, false);
}

fn deeper_child_contains_pointer(ctx: &egui::Context, sub_id: Id, pos: egui::Pos2) -> bool {
    let stack = menu_submenu_stack(ctx);
    let Some(pos_in_stack) = stack.iter().position(|id| *id == sub_id) else {
        return false;
    };
    for deeper in &stack[pos_in_stack + 1..] {
        let r = ctx.data(|d| d.get_temp::<Rect>(deeper.with("kv-area-rect")));
        if r.is_some_and(|r| r.expand(6.0).contains(pos)) {
            return true;
        }
    }
    false
}

/// 统一样式的单选行（外圈细圆环，选中实心点），点击选中。
pub fn radio(ui: &mut Ui, selected: bool, label: &str) -> Response {
    let pal = theme::active_palette();
    let font = theme::font_regular(theme::TYPE_BODY);
    let lw = ui
        .painter()
        .layout_no_wrap(label.to_string(), font.clone(), pal.ink_soft)
        .size()
        .x;
    let (rect, response) =
        ui.allocate_exact_size(vec2(20.0 + theme::space::S + lw, 26.0), Sense::click());
    let c = pos2(rect.min.x + 9.0, rect.center().y);
    let t = theme::anim_bool(ui.ctx(), response.id.with("sel"), selected, theme::Motion::Fast);
    let ring_col = theme::lerp_color(pal.border_strong, pal.accent, t);
    ui.painter()
        .circle_stroke(c, 8.0, Stroke::new(1.5, ring_col));
    if t > 0.01 {
        ui.painter()
            .circle_filled(c, 4.5, pal.accent.gamma_multiply(t));
    }
    ui.painter().text(
        pos2(c.x + 9.0 + theme::space::S, rect.center().y),
        Align2::LEFT_CENTER,
        label,
        font,
        pal.ink,
    );
    if response.hovered() {
        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
    }
    if response.has_focus() {
        theme::paint_focus_ring(ui.painter(), Rect::from_center_size(c, vec2(18.0, 18.0)), 9, pal.focus);
    }
    response
}

/// 切换开关（外观统一、带过渡动画）。
pub fn toggle_switch(ui: &mut Ui, on: &mut bool, label: &str) -> Response {
    let pal = theme::active_palette();
    let font = theme::font_regular(theme::TYPE_BODY);
    let lw = if label.is_empty() {
        0.0
    } else {
        ui.painter()
            .layout_no_wrap(label.to_string(), font.clone(), pal.ink_soft)
            .size()
            .x + theme::space::M
    };
    let (w, h) = (36.0f32, 20.0f32);
    let total_w = w + lw;
    let (rect, response) = ui.allocate_exact_size(vec2(total_w, 24.0), Sense::click());
    if response.clicked() {
        *on = !*on;
    }
    let t = theme::anim_bool(ui.ctx(), response.id.with("on"), *on, theme::Motion::Fast);
    let track = Rect::from_min_size(
        pos2(rect.min.x, rect.center().y - h * 0.5),
        vec2(w, h),
    );
    let bg = theme::lerp_color(pal.surface_active, pal.accent, t);
    ui.painter().rect_filled(track, theme::radius_pill(h), bg);
    let knob_r = (h - 4.0) * 0.5;
    let knob_x = track.min.x + 2.0 + knob_r + (w - 4.0 - 2.0 * knob_r) * t;
    let knob_col = theme::lerp_color(pal.ink, pal.on_accent, t);
    ui.painter().circle_filled(pos2(knob_x, track.center().y), knob_r, knob_col);
    if !label.is_empty() {
        ui.painter().text(
            pos2(track.max.x + theme::space::M, rect.center().y),
            Align2::LEFT_CENTER,
            label,
            font,
            pal.ink_soft,
        );
    }
    if response.hovered() {
        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
    }
    if response.has_focus() {
        theme::paint_focus_ring(ui.painter(), track, 10, pal.focus);
    }
    response.widget_info(|| {
        let mut info =
            egui::WidgetInfo::selected(egui::WidgetType::Checkbox, ui.is_enabled(), *on, label);
        if label.is_empty() {
            info.label = None;
        }
        info
    });
    response
}

/// 统一自绘复选框（方框 + 勾选勾），返回整行是否被点击改变。
pub fn checkbox(ui: &mut Ui, on: &mut bool, label: &str) -> bool {
    let pal = theme::active_palette();
    let font = theme::font_regular(theme::TYPE_BODY);
    let lw = ui
        .painter()
        .layout_no_wrap(label.to_string(), font.clone(), pal.ink_soft)
        .size()
        .x;
    let (rect, response) =
        ui.allocate_exact_size(vec2(20.0 + theme::space::S + lw, 24.0), Sense::click());
    if response.clicked() {
        *on = !*on;
    }
    let box_r = Rect::from_center_size(
        pos2(rect.min.x + 9.0, rect.center().y),
        vec2(18.0, 18.0),
    );
    let t = theme::anim_bool(ui.ctx(), response.id.with("on"), *on, theme::Motion::Fast);
    let bg = theme::lerp_color(pal.surface, pal.accent, t);
    let border = theme::lerp_color(pal.border_strong, pal.accent, t);
    ui.painter().rect_filled(box_r, CornerRadius::same(5), bg);
    ui.painter().rect_stroke(
        box_r,
        CornerRadius::same(5),
        Stroke::new(1.0, border),
        StrokeKind::Inside,
    );
    if t > 0.05 {
        icons::draw(
            ui.painter(),
            Icon::Check,
            box_r.center(),
            12.0,
            pal.on_accent.gamma_multiply(t),
        );
    }
    ui.painter().text(
        pos2(box_r.max.x + theme::space::S, rect.center().y),
        Align2::LEFT_CENTER,
        label,
        font,
        pal.ink_soft,
    );
    if response.hovered() {
        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
    }
    if response.has_focus() {
        theme::paint_focus_ring(ui.painter(), box_r, 5, pal.focus);
    }
    response.clicked()
}

/// 统一样式的滑条（用于导出质量等），返回是否改变。
pub fn slider(ui: &mut Ui, value: &mut f32, range: std::ops::RangeInclusive<f32>) -> Response {
    let pal = theme::active_palette();
    let (rect, response) = ui.allocate_exact_size(vec2(ui.available_width().max(120.0), 24.0), Sense::click_and_drag());
    let lo = *range.start();
    let hi = *range.end();
    let span = (hi - lo).max(f32::EPSILON);
    if (response.clicked() || response.dragged())
        && let Some(p) = response.interact_pointer_pos()
    {
        let frac = ((p.x - rect.min.x) / rect.width()).clamp(0.0, 1.0);
        *value = lo + span * frac;
    }
    if response.has_focus() {
        let step = (span / 100.0).max(0.01);
        ui.ctx().input_mut(|i| {
            if i.modifiers.alt || i.modifiers.ctrl || i.modifiers.command {
                return;
            }
            let plain = egui::Modifiers {
                shift: i.modifiers.shift,
                ..egui::Modifiers::NONE
            };
            if i.consume_key(plain, egui::Key::ArrowLeft)
                || i.consume_key(plain, egui::Key::ArrowDown)
            {
                *value = (*value - step).clamp(lo, hi);
            } else if i.consume_key(plain, egui::Key::ArrowRight)
                || i.consume_key(plain, egui::Key::ArrowUp)
            {
                *value = (*value + step).clamp(lo, hi);
            }
        });
    }
    if response.has_focus() {
        theme::paint_focus_ring(ui.painter(), rect, theme::RADIUS_CONTROL.ne, pal.focus);
    }
    let frac = ((*value - lo) / span).clamp(0.0, 1.0);
    let cy = rect.center().y;
    let track = Rect::from_min_max(
        pos2(rect.min.x, cy - 2.0),
        pos2(rect.max.x, cy + 2.0),
    );
    ui.painter().rect_filled(track, theme::radius_pill(4.0), pal.surface_active);
    let fill = Rect::from_min_max(pos2(rect.min.x, cy - 2.0), pos2(rect.min.x + rect.width() * frac, cy + 2.0));
    ui.painter().rect_filled(fill, theme::radius_pill(4.0), pal.accent);
    let knob_x = rect.min.x + rect.width() * frac;
    ui.painter().circle_filled(pos2(knob_x, cy), 7.0, pal.accent);
    ui.painter().circle_filled(pos2(knob_x, cy), 5.0, pal.on_accent);
    let current_value = *value;
    response.widget_info(|| {
        let mut info = egui::WidgetInfo::new(egui::WidgetType::Slider);
        info.enabled = ui.is_enabled();
        info.value = Some(current_value as f64);
        info
    });
    response
}

/// 统一风格的下拉选择器按钮（点击弹出与主菜单同款的原生菜单 Popup）。
pub fn dropdown<R>(
    ui: &mut Ui,
    id: Id,
    selected_text: &str,
    width: f32,
    add_contents: impl FnOnce(&mut Ui) -> R,
) -> Response {
    let pal = theme::active_palette();
    let (rect, response) = ui.allocate_exact_size(vec2(width, 26.0), Sense::click());
    let open = egui::Popup::is_id_open(ui.ctx(), id);
    let pass = ui.ctx().cumulative_frame_nr();
    ui.ctx().data_mut(|d| {
        let key = Id::new("kv-dropdown-btn-rects");
        let (mut list, mut last_pass) = d
            .get_temp::<(Vec<Rect>, u64)>(key)
            .unwrap_or_default();
        if last_pass != pass {
            list.clear();
            last_pass = pass;
        }
        if !list.contains(&rect) {
            list.push(rect);
        }
        d.insert_temp(key, (list, last_pass));
    });
    let t = theme::anim_bool(ui.ctx(), id.with("h"), response.hovered() || open, theme::Motion::Fast);
    let bg = theme::lerp_color(pal.surface_muted, pal.surface_hover, t);
    ui.painter().rect_filled(rect, theme::RADIUS_CONTROL, bg);
    ui.painter().rect_stroke(
        rect,
        theme::RADIUS_CONTROL,
        Stroke::new(1.0, if open { pal.accent.gamma_multiply(0.45) } else { pal.border }),
        StrokeKind::Inside,
    );
    let text = ellipsize_label(
        ui.painter(),
        selected_text,
        theme::font_regular(theme::TYPE_CAPTION),
        (width - 28.0).max(16.0),
    );
    ui.painter().text(
        pos2(rect.min.x + 8.0, rect.center().y),
        Align2::LEFT_CENTER,
        text,
        theme::font_regular(theme::TYPE_CAPTION),
        pal.ink_soft,
    );
    icons::draw(
        ui.painter(),
        Icon::ChevronDown,
        pos2(rect.max.x - 12.0, rect.center().y),
        12.0,
        pal.muted,
    );
    if response.hovered() {
        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
    }
    if response.has_focus() {
        theme::paint_focus_ring(ui.painter(), rect, theme::RADIUS_CONTROL.ne, pal.focus);
    }
    egui::Popup::from_toggle_button_response(&response)
        .id(id)
        .kind(egui::PopupKind::Menu)
        .layout(egui::Layout::top_down_justified(egui::Align::Min))
        .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
        .width(192.0)
        .frame(
            Frame::new()
                .fill(pal.surface)
                .stroke(Stroke::new(1.0, pal.border_strong))
                .corner_radius(theme::RADIUS_PANEL)
                .inner_margin(eframe::egui::Margin::same(6))
                .shadow(pal.shadow_panel),
        )
        .show(|ui| {
            ui.set_min_width(192.0);
            ui.set_max_width(192.0);
            ui.spacing_mut().item_spacing = vec2(0.0, 1.0);
            add_contents(ui);
        });
    response
}

/// 文件类型等短标签。
pub fn badge(ui: &mut Ui, text: &str, bg: Color32, fg: Color32) {
    let font = theme::font_caption();
    let gal = ui.painter().layout_no_wrap(text.to_string(), font.clone(), fg);
    let size = gal.size() + vec2(12.0, 5.0);
    let (rect, _) = ui.allocate_exact_size(size, Sense::hover());
    ui.painter().rect_filled(rect, theme::RADIUS_CONTROL, bg);
    ui.painter().text(rect.center(), Align2::CENTER_CENTER, text, font, fg);
}

fn ellipsize_label(
    painter: &eframe::egui::Painter,
    text: &str,
    font: eframe::egui::FontId,
    max_w: f32,
) -> String {
    if painter
        .layout_no_wrap(text.to_string(), font.clone(), Color32::WHITE)
        .size()
        .x
        <= max_w
    {
        return text.to_string();
    }
    let chars: Vec<char> = text.chars().collect();
    let (mut lo, mut hi) = (0usize, chars.len());
    while lo < hi {
        let mid = (lo + hi + 1) / 2;
        let cand: String = chars[..mid].iter().collect();
        let w = painter
            .layout_no_wrap(format!("{}…", cand), font.clone(), Color32::WHITE)
            .size()
            .x;
        if w <= max_w {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    format!("{}…", chars[..lo].iter().collect::<String>())
}
