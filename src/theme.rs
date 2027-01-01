//! 中性灰阶浅色与暗色的共享样式、字体、调色板与过渡辅助。
//! 设计原则：中性灰阶、零蓝偏色，暖色仅保留给收藏琥珀星与语义状态色。
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use crate::config::UiTheme;
use eframe::egui::{
    self, Color32, CornerRadius, FontData, FontDefinitions, FontFamily, FontId, Frame, Margin,
    Painter, Rect, Shadow, Stroke, StrokeKind, TextFormat, Vec2, pos2,
};

pub const fn rgba_pm(r: u32, g: u32, b: u32, a: u32) -> Color32 {
    Color32::from_rgba_premultiplied(
        ((r * a + 127) / 255) as u8,
        ((g * a + 127) / 255) as u8,
        ((b * a + 127) / 255) as u8,
        a as u8,
    )
}

// ── 浅色中性灰阶常量（仅作默认回退；绘制时请优先用下方同名函数，自动跟随当前主题） ──
pub const INK: Color32 = Color32::from_rgb(20, 20, 20);
pub const INK_SOFT: Color32 = Color32::from_rgb(72, 72, 70);
pub const MUTED: Color32 = Color32::from_rgb(112, 112, 108);
pub const FAINT: Color32 = Color32::from_rgb(150, 150, 146);

pub const ACCENT: Color32 = Color32::from_rgb(24, 24, 24);
pub const ACCENT_HOVER: Color32 = Color32::from_rgb(0, 0, 0);
pub const ACCENT_SOFT: Color32 = rgba_pm(0, 0, 0, 22);
pub const ACCENT_TEXT: Color32 = Color32::from_rgb(32, 32, 32);

pub const PAPER: Color32 = Color32::from_rgb(236, 236, 233);
pub const CANVAS_BG: Color32 = Color32::from_rgb(236, 236, 233);
pub const HEADER_BG: Color32 = rgba_pm(236, 236, 233, 0);
pub const SURFACE: Color32 = Color32::from_rgb(250, 250, 248);
pub const SURFACE_STRONG: Color32 = SURFACE;
pub const SURFACE_MUTED: Color32 = rgba_pm(0, 0, 0, 10);
pub const THUMB_BG: Color32 = SURFACE_MUTED;
pub const SURFACE_HOVER: Color32 = rgba_pm(0, 0, 0, 12);
pub const SURFACE_ACTIVE: Color32 = rgba_pm(0, 0, 0, 20);

pub const BORDER: Color32 = rgba_pm(0, 0, 0, 18);
pub const BORDER_STRONG: Color32 = rgba_pm(0, 0, 0, 30);
pub const CARD_BG: Color32 = rgba_pm(255, 255, 255, 220);

pub const RADIUS_CONTROL: CornerRadius = CornerRadius::same(8);
pub const RADIUS_CARD: CornerRadius = CornerRadius::same(8);
pub const RADIUS_PANEL: CornerRadius = CornerRadius::same(12);
pub const RADIUS_WINDOW: CornerRadius = CornerRadius::same(10);
pub const RADIUS_LG: CornerRadius = CornerRadius::same(16);

/// 左侧缩略图抽屉与右侧信息抽屉的统一宽度。
pub const DRAWER_W: f32 = 272.0;

pub const SHADOW_CARD: Shadow = Shadow {
    offset: [0, 2],
    blur: 12,
    spread: 0,
    color: rgba_pm(0, 0, 0, 20),
};
pub const SHADOW_PANEL: Shadow = Shadow {
    offset: [0, 10],
    blur: 32,
    spread: 0,
    color: rgba_pm(0, 0, 0, 32),
};

pub const DANGER: Color32 = Color32::from_rgb(214, 69, 80);
pub const OK_GREEN: Color32 = Color32::from_rgb(22, 163, 122);

pub const MONO: FontFamily = FontFamily::Monospace;

// ── 设计 token：间距 / 尺寸 / 字号 / 动效 ──────────────────────────────────
// 约定：新增界面代码的间距、控件高度、字号、圆角、动效时长一律取自这里，
// 不再在 main.rs / widgets.rs 里写裸字面量。

/// 间距尺度（逻辑像素）。
pub mod space {
    pub const XXS: f32 = 2.0;
    pub const XS: f32 = 4.0;
    pub const S: f32 = 8.0;
    pub const M: f32 = 12.0;
    pub const L: f32 = 16.0;
    pub const XL: f32 = 24.0;
}

/// 控件尺寸。
pub mod size {
    /// 标签胶囊高度
    pub const CHIP: f32 = 20.0;
    /// 小控件（行内按钮、面板收起钮）
    pub const CONTROL: f32 = 28.0;
    /// 标准按钮
    pub const BUTTON: f32 = 32.0;
    /// 主按钮
    pub const BUTTON_LG: f32 = 40.0;
    /// 最小可点击区域（边长）
    pub const HIT_MIN: f32 = 28.0;
    /// 图标三档
    pub const ICON_SM: f32 = 16.0;
    pub const ICON_MD: f32 = 20.0;
    pub const ICON_LG: f32 = 24.0;
}

/// 字号五级。
pub const TYPE_CAPTION: f32 = 11.0;
pub const TYPE_BODY: f32 = 12.0;
pub const TYPE_LABEL: f32 = 13.0;
pub const TYPE_TITLE: f32 = 15.0;
pub const TYPE_HEADING: f32 = 20.0;
pub const TYPE_DISPLAY: f32 = 30.0;

/// 圆角：控件 8 / 卡片 8 / 面板 12；胶囊 = 高 ÷ 2。
pub fn radius_pill(height: f32) -> CornerRadius {
    CornerRadius::same((height * 0.5).round() as u8)
}

/// 动效时长三档 + 进/出两条缓动。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Motion {
    /// 悬停、按压、选中态
    Fast,
    /// 面板开合、工具栏显隐、toast
    Base,
    /// 换图、色晕、对话框
    Slow,
}

impl Motion {
    pub fn secs(self) -> f32 {
        match self {
            Motion::Fast => 0.10,
            Motion::Base => 0.16,
            Motion::Slow => 0.20,
        }
    }
}

static REDUCE_MOTION: AtomicBool = AtomicBool::new(false);

pub fn set_reduce_motion(on: bool) {
    REDUCE_MOTION.store(on, Ordering::Relaxed);
}

pub fn reduce_motion() -> bool {
    REDUCE_MOTION.load(Ordering::Relaxed)
}

#[derive(Clone, Copy)]
struct AnimState {
    from: f32,
    to: f32,
    t0: f64,
}

/// 统一的布尔过渡：进入用 ease_out_cubic，退出用 ease_in_quad。
/// `reduce_motion` 打开时直接返回目标值。所有面板开合、悬停淡入都应走这里。
pub fn anim_bool(ctx: &egui::Context, id: egui::Id, target: bool, motion: Motion) -> f32 {
    anim_value(ctx, id, if target { 1.0 } else { 0.0 }, motion)
}

/// 统一的数值过渡（0..1 或任意标量）。
pub fn anim_value(ctx: &egui::Context, id: egui::Id, target: f32, motion: Motion) -> f32 {
    if reduce_motion() {
        ctx.data_mut(|d| {
            d.insert_temp(
                id,
                AnimState {
                    from: target,
                    to: target,
                    t0: 0.0,
                },
            )
        });
        return target;
    }
    let now = ctx.input(|i| i.time);
    let mut st = ctx.data_mut(|d| {
        d.get_temp::<AnimState>(id).unwrap_or(AnimState {
            from: target,
            to: target,
            t0: now,
        })
    });
    if (st.to - target).abs() > 1e-6 {
        // 目标变了：从当前插值结果重新起算
        let p = ((now - st.t0) / motion.secs() as f64).clamp(0.0, 1.0) as f32;
        let cur = st.from + (st.to - st.from) * ease(p, st.to >= st.from);
        st = AnimState {
            from: cur,
            to: target,
            t0: now,
        };
    }
    let p = ((now - st.t0) / motion.secs() as f64).clamp(0.0, 1.0) as f32;
    let v = st.from + (st.to - st.from) * ease(p, st.to >= st.from);
    ctx.data_mut(|d| d.insert_temp(id, st));
    if (v - target).abs() <= 1e-4 {
        return target;
    }
    ctx.request_repaint();
    v
}

fn ease(p: f32, entering: bool) -> f32 {
    if entering {
        ease_out_cubic(p)
    } else {
        ease_in_quad(p)
    }
}

pub fn ease_in_quad(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    t * t
}

#[derive(Clone, Copy)]
pub struct Palette {
    pub ink: Color32,
    pub ink_soft: Color32,
    pub muted: Color32,
    pub faint: Color32,
    pub accent: Color32,
    pub accent_hover: Color32,
    pub accent_soft: Color32,
    pub accent_text: Color32,
    pub paper: Color32,
    pub canvas: Color32,
    pub header: Color32,
    pub surface: Color32,
    pub surface_muted: Color32,
    pub surface_hover: Color32,
    pub surface_active: Color32,
    pub border: Color32,
    pub border_strong: Color32,
    pub card_bg: Color32,
    pub shadow_card: Shadow,
    pub shadow_panel: Shadow,
    pub shadow_dialog: Shadow,
    // 语义色
    pub success: Color32,
    pub warning: Color32,
    pub danger: Color32,
    pub focus: Color32,
    // 浮层与遮罩
    pub scrim: Color32,
    pub glass_fill: Color32,
    pub glass_stroke: Color32,
    pub highlight: Color32,
    /// 压在图片上的文字/图标颜色（始终浅色）
    pub on_image: Color32,
    // 扩展语义色（面板、选中态、信息卡、按钮）
    pub panel_bg: Color32,
    pub info_card_bg: Color32,
    pub chip_bg: Color32,
    pub thumb_placeholder: Color32,
    pub on_accent: Color32,
    pub dark_btn_bg: Color32,
    pub dark_btn_hover: Color32,
    pub dark_btn_text: Color32,
    pub selection_bg: Color32,
    pub ambient_opacity: f32,
    pub ambient_tint: Color32,
}

pub fn palette(theme: UiTheme) -> Palette {
    match theme {
        UiTheme::Light => Palette {
            ink: rgba_pm(20, 20, 20, 224),
            ink_soft: Color32::from_rgb(72, 72, 70),
            muted: Color32::from_rgb(96, 96, 92),
            faint: Color32::from_rgb(106, 106, 102),
            accent: Color32::from_rgb(24, 24, 24),
            accent_hover: Color32::from_rgb(0, 0, 0),
            accent_soft: rgba_pm(0, 0, 0, 22),
            accent_text: Color32::from_rgb(32, 32, 32),
            paper: Color32::from_rgb(236, 236, 233),
            canvas: Color32::from_rgb(236, 236, 233),
            // 顶栏透明，由 main.rs 画悬浮胶囊
            header: rgba_pm(236, 236, 233, 0),
            surface: Color32::from_rgb(250, 250, 248),
            surface_muted: rgba_pm(0, 0, 0, 10),
            surface_hover: rgba_pm(0, 0, 0, 12),
            surface_active: rgba_pm(0, 0, 0, 20),
            border: rgba_pm(0, 0, 0, 18),
            border_strong: rgba_pm(0, 0, 0, 30),
            card_bg: rgba_pm(255, 255, 255, 220),
            shadow_card: SHADOW_CARD,
            shadow_panel: SHADOW_PANEL,
            shadow_dialog: Shadow {
                offset: [0, 18],
                blur: 48,
                spread: 0,
                color: rgba_pm(0, 0, 0, 48),
            },
            success: Color32::from_rgb(13, 112, 82),
            warning: Color32::from_rgb(152, 76, 0),
            danger: Color32::from_rgb(186, 38, 50),
            focus: Color32::from_rgb(24, 24, 24),
            scrim: rgba_pm(0, 0, 0, 90),
            glass_fill: rgba_pm(255, 255, 255, 218),
            glass_stroke: rgba_pm(0, 0, 0, 18),
            highlight: rgba_pm(255, 255, 255, 120),
            on_image: Color32::WHITE,
            panel_bg: rgba_pm(250, 250, 248, 222),
            info_card_bg: rgba_pm(255, 255, 255, 150),
            chip_bg: rgba_pm(0, 0, 0, 10),
            thumb_placeholder: Color32::from_rgb(228, 228, 224),
            on_accent: Color32::WHITE,
            dark_btn_bg: Color32::from_rgb(24, 24, 24),
            dark_btn_hover: Color32::from_rgb(0, 0, 0),
            dark_btn_text: Color32::WHITE,
            selection_bg: rgba_pm(0, 0, 0, 18),
            ambient_opacity: 0.0,
            ambient_tint: rgba_pm(236, 236, 233, 255),
        },
        UiTheme::Dark => Palette {
            ink: rgba_pm(255, 255, 255, 235),
            ink_soft: rgba_pm(255, 255, 255, 170),
            muted: rgba_pm(255, 255, 255, 153),
            faint: rgba_pm(255, 255, 255, 150),
            accent: Color32::from_rgb(232, 232, 232),
            accent_hover: Color32::from_rgb(255, 255, 255),
            accent_soft: rgba_pm(255, 255, 255, 30),
            accent_text: Color32::from_rgb(235, 235, 235),
            paper: Color32::from_rgb(14, 14, 14),
            canvas: Color32::from_rgb(14, 14, 14),
            // 顶栏透明，由 main.rs 画悬浮胶囊
            header: rgba_pm(14, 14, 14, 0),
            surface: Color32::from_rgb(30, 30, 30),
            surface_muted: rgba_pm(255, 255, 255, 18),
            surface_hover: rgba_pm(255, 255, 255, 20),
            surface_active: rgba_pm(255, 255, 255, 34),
            border: rgba_pm(255, 255, 255, 22),
            border_strong: rgba_pm(255, 255, 255, 38),
            card_bg: rgba_pm(28, 28, 28, 220),
            shadow_card: Shadow {
                offset: [0, 3],
                blur: 14,
                spread: 0,
                color: rgba_pm(0, 0, 0, 100),
            },
            shadow_panel: Shadow {
                offset: [0, 12],
                blur: 34,
                spread: 0,
                color: rgba_pm(0, 0, 0, 135),
            },
            shadow_dialog: Shadow {
                offset: [0, 20],
                blur: 52,
                spread: 0,
                color: rgba_pm(0, 0, 0, 170),
            },
            success: Color32::from_rgb(52, 211, 153),
            warning: Color32::from_rgb(251, 191, 36),
            danger: Color32::from_rgb(248, 113, 113),
            focus: Color32::from_rgb(232, 232, 232),
            scrim: rgba_pm(0, 0, 0, 120),
            glass_fill: rgba_pm(26, 26, 26, 204),
            glass_stroke: rgba_pm(255, 255, 255, 22),
            highlight: rgba_pm(255, 255, 255, 14),
            on_image: Color32::WHITE,
            panel_bg: rgba_pm(24, 24, 24, 204),
            info_card_bg: rgba_pm(255, 255, 255, 12),
            chip_bg: rgba_pm(255, 255, 255, 15),
            thumb_placeholder: Color32::from_rgb(28, 28, 28),
            on_accent: Color32::from_rgb(18, 18, 18),
            dark_btn_bg: Color32::from_rgb(242, 242, 242),
            dark_btn_hover: Color32::from_rgb(255, 255, 255),
            dark_btn_text: Color32::from_rgb(18, 18, 18),
            selection_bg: rgba_pm(255, 255, 255, 30),
            ambient_opacity: 0.0,
            ambient_tint: rgba_pm(14, 14, 14, 255),
        },
    }
}

static ACTIVE_THEME: AtomicU8 = AtomicU8::new(0);
static ACTIVE_THEME_INIT: AtomicBool = AtomicBool::new(false);

struct ThemeTransition {
    from: Palette,
    to_theme: UiTheme,
    started: Instant,
}

static THEME_TRANSITION: OnceLock<Mutex<Option<ThemeTransition>>> = OnceLock::new();

fn theme_transition_slot() -> &'static Mutex<Option<ThemeTransition>> {
    THEME_TRANSITION.get_or_init(|| Mutex::new(None))
}

pub fn set_active_theme(theme: UiTheme) {
    let prev = active_theme();
    if ACTIVE_THEME_INIT.load(Ordering::Relaxed) && prev != theme {
        let from = active_palette();
        if let Ok(mut guard) = theme_transition_slot().lock() {
            *guard = Some(ThemeTransition {
                from,
                to_theme: theme,
                started: Instant::now(),
            });
        }
    } else if let Ok(mut guard) = theme_transition_slot().lock() {
        *guard = None;
    }
    ACTIVE_THEME.store(matches!(theme, UiTheme::Dark) as u8, Ordering::Relaxed);
    ACTIVE_THEME_INIT.store(true, Ordering::Relaxed);
}

pub fn active_theme() -> UiTheme {
    if ACTIVE_THEME.load(Ordering::Relaxed) == 1 {
        UiTheme::Dark
    } else {
        UiTheme::Light
    }
}

pub fn is_dark() -> bool {
    matches!(active_theme(), UiTheme::Dark)
}

pub fn lerp_color(a: Color32, b: Color32, t: f32) -> Color32 {
    let t = t.clamp(0.0, 1.0);
    let mix = |x: u8, y: u8| (x as f32 + (y as f32 - x as f32) * t).round() as u8;
    Color32::from_rgba_premultiplied(
        mix(a.r(), b.r()),
        mix(a.g(), b.g()),
        mix(a.b(), b.b()),
        mix(a.a(), b.a()),
    )
}

fn lerp_shadow(a: Shadow, b: Shadow, t: f32) -> Shadow {
    Shadow {
        offset: [
            (a.offset[0] as f32 + (b.offset[0] as f32 - a.offset[0] as f32) * t).round() as i8,
            (a.offset[1] as f32 + (b.offset[1] as f32 - a.offset[1] as f32) * t).round() as i8,
        ],
        blur: (a.blur as f32 + (b.blur as f32 - a.blur as f32) * t).round() as u8,
        spread: (a.spread as f32 + (b.spread as f32 - a.spread as f32) * t).round() as u8,
        color: lerp_color(a.color, b.color, t),
    }
}

pub fn lerp_palette(a: &Palette, b: &Palette, t: f32) -> Palette {
    let t = t.clamp(0.0, 1.0);
    if t <= 0.0 {
        return *a;
    }
    if t >= 1.0 {
        return *b;
    }
    let c = |x: Color32, y: Color32| lerp_color(x, y, t);
    Palette {
        ink: c(a.ink, b.ink),
        ink_soft: c(a.ink_soft, b.ink_soft),
        muted: c(a.muted, b.muted),
        faint: c(a.faint, b.faint),
        accent: c(a.accent, b.accent),
        accent_hover: c(a.accent_hover, b.accent_hover),
        accent_soft: c(a.accent_soft, b.accent_soft),
        accent_text: c(a.accent_text, b.accent_text),
        paper: c(a.paper, b.paper),
        canvas: c(a.canvas, b.canvas),
        header: c(a.header, b.header),
        surface: c(a.surface, b.surface),
        surface_muted: c(a.surface_muted, b.surface_muted),
        surface_hover: c(a.surface_hover, b.surface_hover),
        surface_active: c(a.surface_active, b.surface_active),
        border: c(a.border, b.border),
        border_strong: c(a.border_strong, b.border_strong),
        card_bg: c(a.card_bg, b.card_bg),
        shadow_card: lerp_shadow(a.shadow_card, b.shadow_card, t),
        shadow_panel: lerp_shadow(a.shadow_panel, b.shadow_panel, t),
        shadow_dialog: lerp_shadow(a.shadow_dialog, b.shadow_dialog, t),
        success: c(a.success, b.success),
        warning: c(a.warning, b.warning),
        danger: c(a.danger, b.danger),
        focus: c(a.focus, b.focus),
        scrim: c(a.scrim, b.scrim),
        glass_fill: c(a.glass_fill, b.glass_fill),
        glass_stroke: c(a.glass_stroke, b.glass_stroke),
        highlight: c(a.highlight, b.highlight),
        on_image: c(a.on_image, b.on_image),
        panel_bg: c(a.panel_bg, b.panel_bg),
        info_card_bg: c(a.info_card_bg, b.info_card_bg),
        chip_bg: c(a.chip_bg, b.chip_bg),
        thumb_placeholder: c(a.thumb_placeholder, b.thumb_placeholder),
        on_accent: c(a.on_accent, b.on_accent),
        dark_btn_bg: c(a.dark_btn_bg, b.dark_btn_bg),
        dark_btn_hover: c(a.dark_btn_hover, b.dark_btn_hover),
        dark_btn_text: c(a.dark_btn_text, b.dark_btn_text),
        selection_bg: c(a.selection_bg, b.selection_bg),
        ambient_opacity: a.ambient_opacity + (b.ambient_opacity - a.ambient_opacity) * t,
        ambient_tint: c(a.ambient_tint, b.ambient_tint),
    }
}

pub fn active_palette() -> Palette {
    let target = active_theme();
    let target_pal = palette(target);
    if reduce_motion() {
        if let Ok(mut guard) = theme_transition_slot().lock() {
            *guard = None;
        }
        return target_pal;
    }
    let Ok(mut guard) = theme_transition_slot().lock() else {
        return target_pal;
    };
    let Some(tr) = guard.as_ref() else {
        return target_pal;
    };
    let t = (tr.started.elapsed().as_secs_f32() / Motion::Base.secs()).clamp(0.0, 1.0);
    if t >= 1.0 || tr.to_theme != target {
        *guard = None;
        return target_pal;
    }
    lerp_palette(&tr.from, &target_pal, ease_out_cubic(t))
}

/// 在控件外侧绘制键盘焦点描边环（不遮挡文字与图标；内外双色环保证与 Primary 底色分离）。
pub fn paint_focus_ring(painter: &Painter, rect: Rect, radius: u8, color: Color32) {
    let pal = active_palette();
    let gap = if is_dark() { pal.paper } else { pal.surface };
    painter.rect_stroke(
        rect.expand(1.0),
        CornerRadius::same(radius.saturating_add(1)),
        Stroke::new(2.5, gap),
        StrokeKind::Middle,
    );
    painter.rect_stroke(
        rect.expand(3.0),
        CornerRadius::same(radius.saturating_add(4)),
        Stroke::new(1.5, color),
        StrokeKind::Middle,
    );
}

/// 收藏星标的琥珀色：仅在收藏标记使用，中性灰阶主题里唯一的暖色点缀。
pub fn star_amber() -> Color32 {
    if is_dark() {
        Color32::from_rgb(229, 180, 92)
    } else {
        Color32::from_rgb(196, 138, 34)
    }
}

// ── 跟随主题的快捷颜色函数（供 main.rs / widgets.rs 调用） ──
pub fn c_ink() -> Color32 {
    active_palette().ink
}
pub fn c_ink_soft() -> Color32 {
    active_palette().ink_soft
}
pub fn c_muted() -> Color32 {
    active_palette().muted
}
pub fn c_faint() -> Color32 {
    active_palette().faint
}
pub fn c_accent() -> Color32 {
    active_palette().accent
}
pub fn c_accent_hover() -> Color32 {
    active_palette().accent_hover
}
pub fn c_accent_soft() -> Color32 {
    active_palette().accent_soft
}
pub fn c_accent_text() -> Color32 {
    active_palette().accent_text
}
pub fn c_paper() -> Color32 {
    active_palette().paper
}
pub fn c_surface() -> Color32 {
    active_palette().surface
}
pub fn c_surface_strong() -> Color32 {
    active_palette().surface
}
pub fn c_surface_muted() -> Color32 {
    active_palette().surface_muted
}
pub fn c_surface_hover() -> Color32 {
    active_palette().surface_hover
}
pub fn c_surface_active() -> Color32 {
    active_palette().surface_active
}
pub fn c_border() -> Color32 {
    active_palette().border
}
pub fn c_border_strong() -> Color32 {
    active_palette().border_strong
}

/// Apply the application chrome palette to egui. Call after changing the
/// persisted UI theme so all built-in widgets update on the next frame.
pub fn apply_visuals(ctx: &egui::Context, theme: UiTheme) {
    let p = palette(theme);
    let base_theme = match theme {
        UiTheme::Light => egui::Theme::Light,
        UiTheme::Dark => egui::Theme::Dark,
    };
    let mut style = (*ctx.style_of(base_theme)).clone();
    style.animation_time = if reduce_motion() { 0.0 } else { 0.12 };
    // Debug builds of egui enable layout diagnostics by default. Their red
    // rect warnings are useful while developing widgets, but they should not
    // appear during normal viewer use or flicker as panels animate.
    #[cfg(debug_assertions)]
    {
        style.debug.debug_on_hover = false;
        style.debug.debug_on_hover_with_all_modifiers = false;
        style.debug.show_expand_width = false;
        style.debug.show_expand_height = false;
        style.debug.show_resize = false;
        style.debug.show_interactive_widgets = false;
        style.debug.show_widget_hits = false;
        style.debug.warn_if_rect_changes_id = false;
        style.debug.show_unaligned = false;
        style.debug.show_focused_widget = false;
    }
    style.visuals = match theme {
        UiTheme::Light => egui::Visuals::light(),
        UiTheme::Dark => egui::Visuals::dark(),
    };
    style.visuals.window_fill = p.surface;
    style.visuals.panel_fill = Color32::TRANSPARENT;
    style.visuals.extreme_bg_color = p.surface_muted;
    style.visuals.faint_bg_color = p.surface_hover;
    style.visuals.override_text_color = Some(p.ink);
    style.visuals.hyperlink_color = p.accent_text;
    style.visuals.selection.bg_fill = p.accent_soft;
    style.visuals.selection.stroke = Stroke::new(1.0, p.border_strong);
    style.visuals.window_stroke = Stroke::new(1.0, p.border);
    style.visuals.window_corner_radius = RADIUS_PANEL;
    style.visuals.menu_corner_radius = RADIUS_PANEL;
    style.visuals.window_shadow = p.shadow_panel;
    style.visuals.popup_shadow = p.shadow_panel;
    style.visuals.striped = false;

    for widget in [
        &mut style.visuals.widgets.noninteractive,
        &mut style.visuals.widgets.inactive,
        &mut style.visuals.widgets.hovered,
        &mut style.visuals.widgets.active,
        &mut style.visuals.widgets.open,
    ] {
        widget.corner_radius = RADIUS_CONTROL;
        widget.bg_stroke = Stroke::new(1.0, p.border);
    }
    style.visuals.widgets.noninteractive.bg_fill = Color32::TRANSPARENT;
    style.visuals.widgets.noninteractive.fg_stroke = Stroke::new(1.0, p.ink);
    style.visuals.widgets.inactive.bg_fill = p.surface;
    style.visuals.widgets.inactive.weak_bg_fill = p.surface;
    style.visuals.widgets.inactive.fg_stroke = Stroke::new(1.0, p.ink_soft);
    style.visuals.widgets.hovered.bg_fill = p.surface_hover;
    style.visuals.widgets.hovered.weak_bg_fill = p.surface_hover;
    style.visuals.widgets.hovered.bg_stroke = Stroke::new(1.0, p.border_strong);
    style.visuals.widgets.hovered.fg_stroke = Stroke::new(1.0, p.ink);
    style.visuals.widgets.active.bg_fill = p.surface_active;
    style.visuals.widgets.active.weak_bg_fill = p.surface_active;
    style.visuals.widgets.active.fg_stroke = Stroke::new(1.0, p.ink);
    style.visuals.widgets.open.bg_fill = p.surface_hover;
    style.visuals.widgets.open.fg_stroke = Stroke::new(1.0, p.ink);

    style.spacing.item_spacing = Vec2::new(8.0, 8.0);
    style.spacing.button_padding = Vec2::new(10.0, 6.0);
    style.spacing.menu_margin = Margin::same(6);
    style.spacing.interact_size = Vec2::new(40.0, 28.0);
    style.spacing.scroll.bar_width = 5.0;
    style.spacing.scroll.bar_inner_margin = 2.0;
    style.spacing.scroll.bar_outer_margin = 3.0;
    style
        .text_styles
        .insert(egui::TextStyle::Body, font_regular(TYPE_BODY));
    style
        .text_styles
        .insert(egui::TextStyle::Button, font_medium(TYPE_LABEL));
    style
        .text_styles
        .insert(egui::TextStyle::Small, font_regular(TYPE_CAPTION));
    style
        .text_styles
        .insert(egui::TextStyle::Heading, font_semibold(TYPE_HEADING));
    style
        .text_styles
        .insert(egui::TextStyle::Monospace, font_number(TYPE_BODY));
    ctx.set_theme(match theme {
        UiTheme::Light => egui::ThemePreference::Light,
        UiTheme::Dark => egui::ThemePreference::Dark,
    });
    ctx.set_style_of(base_theme, style.clone());
    ctx.style_mut_of(base_theme, |s| {
        s.visuals.panel_fill = Color32::TRANSPARENT;
    });
}

pub fn fam_medium() -> FontFamily {
    FontFamily::Name(std::sync::Arc::from("inter-medium"))
}
pub fn fam_semibold() -> FontFamily {
    FontFamily::Name(std::sync::Arc::from("inter-semibold"))
}

pub fn font_medium(size: f32) -> FontId {
    FontId::new(size, fam_medium())
}
pub fn font_semibold(size: f32) -> FontId {
    FontId::new(size, fam_semibold())
}
pub fn font_regular(size: f32) -> FontId {
    FontId::new(size, FontFamily::Proportional)
}

/// 字号 token（推荐新代码用这些，而不是 `font_*(字面量)`）。
pub fn font_caption() -> FontId {
    font_regular(TYPE_CAPTION)
}
pub fn font_body() -> FontId {
    font_regular(TYPE_BODY)
}
pub fn font_label() -> FontId {
    font_medium(TYPE_LABEL)
}
pub fn font_title() -> FontId {
    font_semibold(TYPE_TITLE)
}
pub fn font_heading() -> FontId {
    font_semibold(TYPE_HEADING)
}
pub fn font_display() -> FontId {
    font_semibold(TYPE_DISPLAY)
}
/// 数字字段（缩放%、尺寸、计数、文件大小）用等宽，避免数值变化时左右抖。
pub fn font_number(size: f32) -> FontId {
    FontId::new(size, MONO)
}

fn shared_font_data(bytes: Vec<u8>) -> FontData {
    static POOL: std::sync::OnceLock<std::sync::Mutex<Vec<&'static [u8]>>> = std::sync::OnceLock::new();
    let pool = POOL.get_or_init(|| std::sync::Mutex::new(Vec::new()));
    let slice: &'static [u8] = Box::leak(bytes.into_boxed_slice());
    pool.lock().unwrap_or_else(|e| e.into_inner()).push(slice);
    FontData::from_static(slice)
}

fn build_font_definitions() -> FontDefinitions {
    let mut fonts = FontDefinitions::default();

    let inter_reg: &[u8] = include_bytes!("../assets/fonts/Inter-Regular.ttf");
    let inter_med: &[u8] = include_bytes!("../assets/fonts/Inter-Medium.ttf");
    let inter_sb: &[u8] = include_bytes!("../assets/fonts/Inter-SemiBold.ttf");
    fonts
        .font_data
        .insert("inter".into(), FontData::from_static(inter_reg).into());
    fonts.font_data.insert(
        "inter-medium".into(),
        FontData::from_static(inter_med).into(),
    );
    fonts.font_data.insert(
        "inter-semibold".into(),
        FontData::from_static(inter_sb).into(),
    );

    // 中文：常规体优先 msyh.ttc，粗体优先 msyhbd.ttc，最后兜底内置思源黑体子集
    let windir = std::env::var("WINDIR").unwrap_or_else(|_| r"C:\Windows".to_string());
    let fonts_dir = PathBuf::from(windir).join("Fonts");

    let mut reg_keys = Vec::new();
    for name in ["msyh.ttc", "msyhl.ttc", "simhei.ttf"] {
        if let Ok(bytes) = std::fs::read(fonts_dir.join(name)) {
            fonts
                .font_data
                .insert("cjk-reg".into(), shared_font_data(bytes).into());
            reg_keys.push("cjk-reg".to_string());
            break;
        }
    }

    if let Ok(bytes) = std::fs::read(fonts_dir.join("msyhbd.ttc")) {
        fonts
            .font_data
            .insert("cjk-bold".into(), shared_font_data(bytes).into());
    }

    fonts.font_data.insert(
        "noto-subset".into(),
        FontData::from_static(include_bytes!("../assets/NotoSansSC-subset.ttf")).into(),
    );
    reg_keys.push("noto-subset".to_string());

    // 符号与 Emoji 回退使用 egui 内置字体（default_fonts 已包含），避免读入数 MB~20MB 的系统大字体
    let tail_chain: Vec<String> = ["NotoEmoji-Regular", "emoji-icon-font"]
        .into_iter()
        .filter(|k| fonts.font_data.contains_key(*k))
        .map(str::to_string)
        .collect();

    // Proportional = Inter Regular + CJK Regular + 思源黑体子集 + 内置符号/Emoji 兜底
    let mut prop_chain = vec!["inter".to_string()];
    prop_chain.extend(reg_keys.iter().cloned());
    prop_chain.extend(tail_chain.iter().cloned());
    prop_chain.retain(|k| fonts.font_data.contains_key(k));
    fonts.families.insert(FontFamily::Proportional, prop_chain);

    // Medium = Inter Medium + CJK Regular（中文走微软雅黑 Regular，仅拉丁 Medium 稍粗）
    let mut med_chain = vec!["inter-medium".to_string()];
    med_chain.extend(reg_keys.iter().cloned());
    med_chain.extend(tail_chain.iter().cloned());
    med_chain.retain(|k| fonts.font_data.contains_key(k));
    fonts.families.insert(fam_medium(), med_chain);

    // SemiBold = Inter SemiBold + 微软雅黑 Bold + CJK Regular 兜底
    let mut sb_chain = vec!["inter-semibold".to_string()];
    if fonts.font_data.contains_key("cjk-bold") {
        sb_chain.push("cjk-bold".to_string());
    }
    sb_chain.extend(reg_keys.iter().cloned());
    sb_chain.extend(tail_chain.iter().cloned());
    sb_chain.retain(|k| fonts.font_data.contains_key(k));
    fonts.families.insert(fam_semibold(), sb_chain);

    // 等宽数字：优先系统自带的 Consolas，失败再回退到 Inter。
    // 缩放百分比、尺寸、计数这类会变的数字用等宽字体才不会出现左右抖动。
    let mut mono_chain = Vec::new();
    for name in ["consola.ttf", "cour.ttf"] {
        if let Ok(bytes) = std::fs::read(fonts_dir.join(name)) {
            fonts
                .font_data
                .insert("mono-digits".into(), shared_font_data(bytes).into());
            mono_chain.push("mono-digits".to_string());
            break;
        }
    }
    mono_chain.push("inter".to_string());
    mono_chain.extend(reg_keys.iter().cloned());
    mono_chain.extend(tail_chain.iter().cloned());
    fonts.families.insert(MONO, mono_chain);
    if let Some(m) = fonts.families.get_mut(&FontFamily::Monospace) {
        m.retain(|name| name != "Hack");
    }
    let referenced: std::collections::BTreeSet<String> = fonts
        .families
        .values()
        .flat_map(|chain| chain.iter().cloned())
        .collect();
    fonts.font_data.retain(|name, _| referenced.contains(name));
    fonts
}

/// 注册 Inter（英文/数字）+ 系统微软雅黑（中文 Regular / Bold 分离）+ 内置思源黑体子集。
/// 不整包加载 simsunb / seguisym / seguiemj 等大型系统兜底字体（合计约 25MB，双份驻留会吃掉 ~60MB），
/// 符号与 Emoji 使用 egui 内置轻量字体兜底，字体字节通过 Cow::Borrowed 共享避免二次拷贝。
pub fn install_fonts(ctx: &egui::Context) {
    static TEMPLATE: std::sync::OnceLock<FontDefinitions> = std::sync::OnceLock::new();
    let installed = ctx.data_mut(|d| {
        if d.get_temp::<bool>(egui::Id::new("kakaview-fonts-installed")).unwrap_or(false) {
            true
        } else {
            d.insert_temp(egui::Id::new("kakaview-fonts-installed"), true);
            false
        }
    });
    if !installed {
        ctx.set_fonts(TEMPLATE.get_or_init(build_font_definitions).clone());
    }
    apply_visuals(ctx, active_theme());
}

#[cfg(test)]
mod font_tests {
    use super::*;

    #[test]
    fn font_definitions_are_lightweight_and_every_family_resolves() {
        let fonts = build_font_definitions();
        assert!(!fonts.font_data.contains_key("cjk-extb"));
        assert!(!fonts.font_data.contains_key("sym-fallback"));
        assert!(!fonts.font_data.contains_key("emoji-fallback"));
        assert!(fonts.font_data.contains_key("inter"));
        assert!(fonts.font_data.contains_key("noto-subset"));

        for (family, chain) in &fonts.families {
            assert!(!chain.is_empty(), "{family:?} font chain is empty");
            for name in chain {
                assert!(
                    fonts.font_data.contains_key(name),
                    "{family:?} references missing {name}"
                );
            }
        }
        for (name, data) in &fonts.font_data {
            assert!(
                matches!(data.font, std::borrow::Cow::Borrowed(_)),
                "{name} must use borrowed bytes to avoid duplicate copies"
            );
        }

        let ctx = egui::Context::default();
        ctx.set_fonts(fonts);
        ctx.begin_pass(egui::RawInput::default());
        ctx.fonts_mut(|f| {
            let g1 = f.layout(
                "KakaView 中文 123 % !?".to_string(),
                FontId::new(14.0, FontFamily::Proportional),
                Color32::WHITE,
                f32::INFINITY,
            );
            let g2 = f.layout(
                "KakaView 中文粗体".to_string(),
                FontId::new(14.0, fam_semibold()),
                Color32::WHITE,
                f32::INFINITY,
            );
            let g3 = f.layout(
                "100.0%".to_string(),
                FontId::new(14.0, MONO),
                Color32::WHITE,
                f32::INFINITY,
            );
            assert!(g1.size().x > 0.0 && g2.size().x > 0.0 && g3.size().x > 0.0);
        });
        let _ = ctx.end_pass();
    }
}

pub fn frame_card() -> Frame {
    let p = active_palette();
    Frame::new()
        .fill(p.surface)
        .stroke(Stroke::new(1.0, p.border))
        .corner_radius(RADIUS_CARD)
        .shadow(p.shadow_card)
        .inner_margin(Margin::symmetric(14, 12))
}

pub fn frame_pill() -> Frame {
    let p = active_palette();
    Frame::new()
        .fill(p.surface)
        .stroke(Stroke::new(1.0, p.border))
        .corner_radius(RADIUS_PANEL)
        .shadow(p.shadow_panel)
        .inner_margin(Margin::symmetric(8, 6))
}

pub fn subtle_shadow() -> Shadow {
    active_palette().shadow_panel
}

/// 绘制浮层外框、背景、投影，使转场中同步淡入淡出。
pub fn paint_elevated(
    painter: &Painter,
    rect: Rect,
    radius: CornerRadius,
    fill: Color32,
    alpha: f32,
) {
    let alpha = alpha.clamp(0.0, 1.0);
    if alpha == 0.0 {
        return;
    }
    let p = active_palette();
    let shadow = Shadow {
        color: p.shadow_panel.color.gamma_multiply(alpha),
        ..p.shadow_panel
    };
    painter.add(shadow.as_shape(rect, radius));
    painter.rect_filled(rect, radius, fill.gamma_multiply(alpha));
    painter.rect_stroke(
        rect,
        radius,
        Stroke::new(1.0, p.border.gamma_multiply(alpha)),
        StrokeKind::Inside,
    );
}

/// 浮层"玻璃"三件套：半透明底 + 1px 外描边 + 投影（无顶部高光白线）。
/// 所有浮层（面板、工具栏、抽屉、缩略图条、toast）共用，保证质感一致。
pub fn paint_glass(painter: &Painter, rect: Rect, radius: CornerRadius, alpha: f32) {
    paint_glass_with_shadow(painter, rect, radius, alpha, active_palette().shadow_panel);
}

/// 小型悬浮按钮使用卡片级阴影，避免面板级长阴影在圆形按钮下方形成大片暗边。
pub fn paint_glass_compact(painter: &Painter, rect: Rect, radius: CornerRadius, alpha: f32) {
    paint_glass_with_shadow(painter, rect, radius, alpha, active_palette().shadow_card);
}

fn paint_glass_with_shadow(
    painter: &Painter,
    rect: Rect,
    radius: CornerRadius,
    alpha: f32,
    base_shadow: Shadow,
) {
    let alpha = alpha.clamp(0.0, 1.0);
    if alpha == 0.0 {
        return;
    }
    let p = active_palette();
    let shadow = Shadow {
        color: base_shadow.color.gamma_multiply(alpha),
        ..base_shadow
    };
    painter.add(shadow.as_shape(rect, radius));
    painter.rect_filled(rect, radius, p.glass_fill.gamma_multiply(alpha));
    painter.rect_stroke(
        rect,
        radius,
        Stroke::new(1.0, p.glass_stroke.gamma_multiply(alpha)),
        StrokeKind::Inside,
    );
}

pub fn accent_text(text: &str, size: f32) -> egui::RichText {
    egui::RichText::new(text)
        .font(font_medium(size))
        .color(active_palette().accent_text)
}

/// 指数阻尼平滑（帧率无关）：从当前值朝目标值逼近。
pub fn damp(current: f32, target: f32, sharpness: f32, dt: f32) -> f32 {
    if (target - current).abs() < 1e-4 {
        return target;
    }
    let t = 1.0 - (-sharpness * dt).exp();
    current + (target - current) * t
}

pub fn ease_out_cubic(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    1.0 - (1.0 - t).powi(3)
}

pub fn ease_out_quart(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    1.0 - (1.0 - t).powi(4)
}

pub fn ease_out_back(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    let c1 = 1.35;
    let c3 = c1 + 1.0;
    1.0 + c3 * (t - 1.0).powi(3) + c1 * (t - 1.0).powi(2)
}

/// 创建一段基于时间的过渡动画辅助器。
pub struct TimedAnim {
    started: Option<std::time::Instant>,
    duration: Duration,
}

impl TimedAnim {
    pub fn new(duration_secs: f32) -> Self {
        Self {
            started: None,
            duration: Duration::from_secs_f32(duration_secs),
        }
    }
    pub fn trigger(&mut self) {
        self.started = Some(std::time::Instant::now());
    }
    pub fn t(&self) -> f32 {
        match self.started {
            Some(t0) => {
                let elapsed = t0.elapsed().as_secs_f32();
                (elapsed / self.duration.as_secs_f32()).clamp(0.0, 1.0)
            }
            None => 1.0,
        }
    }
    pub fn running(&self) -> bool {
        self.t() < 1.0
    }
}

pub fn draw_checkerboard(painter: &egui::Painter, rect: egui::Rect, cell: f32) {
    let visible = rect.intersect(painter.clip_rect());
    if !visible.is_positive() || !cell.is_finite() || cell <= 0.0 {
        return;
    }
    let (c1, c2) = if is_dark() {
        (Color32::from_rgb(42, 42, 42), Color32::from_rgb(28, 28, 28))
    } else {
        (
            Color32::from_rgb(255, 255, 255),
            Color32::from_rgb(230, 230, 226),
        )
    };
    painter.rect_filled(visible, 0.0, c1);

    let cell = cell.max((visible.area() / 120_000.0).sqrt());
    let first = (visible.min - rect.min) / cell;
    let last = (visible.max - rect.min) / cell;
    let first_col = first.x.floor() as i64;
    let last_col = last.x.ceil() as i64;
    let mut mesh = egui::Mesh::default();
    for row in (first.y.floor() as i64)..(last.y.ceil() as i64) {
        let start = first_col + ((row ^ first_col) & 1);
        let y = rect.min.y + row as f32 * cell;
        for col in (start..last_col).step_by(2) {
            let x = rect.min.x + col as f32 * cell;
            let tile = Rect::from_min_size(pos2(x, y), Vec2::splat(cell)).intersect(visible);
            if tile.is_positive() {
                mesh.add_colored_rect(tile, c2);
            }
        }
    }
    if !mesh.is_empty() {
        painter.add(mesh);
    }
}

pub fn aspect_label(w: u32, h: u32) -> String {
    if w == 0 || h == 0 {
        return "-".into();
    }
    fn gcd(a: u32, b: u32) -> u32 {
        if b == 0 { a } else { gcd(b, a % b) }
    }
    let g = gcd(w, h);
    if w / g <= 64 && h / g <= 64 {
        format!("{} : {}", w / g, h / g)
    } else {
        format!("{:.2} : 1", w as f32 / h as f32)
    }
}

pub fn format_bytes(bytes: u64) -> String {
    if bytes < 1024 {
        format!("{bytes} B")
    } else if bytes < 1024 * 1024 {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    } else if bytes < 1024 * 1024 * 1024 {
        format!("{:.2} MB", bytes as f64 / (1024.0 * 1024.0))
    } else {
        format!("{:.2} GB", bytes as f64 / (1024.0 * 1024.0 * 1024.0))
    }
}

pub fn hex_rgb(hex: u32) -> String {
    format!("#{:06X}", hex & 0xFFFFFF)
}

pub fn layout_label(text: &str, size: f32, color: Color32) -> egui::WidgetText {
    let mut job = egui::text::LayoutJob::default();
    job.append(
        text,
        0.0,
        TextFormat {
            font_id: font_regular(size),
            color,
            ..Default::default()
        },
    );
    job.into()
}
