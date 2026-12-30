use kakaview_core::icons::Icon;
use kakaview_core::{icons, theme, widgets};

use std::path::{Path, PathBuf};
use std::time::Duration;

use eframe::egui::{
    self, Align, Align2, Color32, CornerRadius, FontId, Frame, Id, Layout, Margin, Pos2, Rect,
    Sense, Stroke, StrokeKind, Ui, pos2, vec2,
};

const CARD_H: f32 = 126.0;
const CARD_GAP: f32 = 12.0;
const RECENTS_W: f32 = 560.0;

fn ellipsize(painter: &egui::Painter, text: &str, font: FontId, max_w: f32) -> String {
    if max_w <= 0.0 {
        return String::new();
    }
    if painter
        .layout_no_wrap(text.to_string(), font.clone(), Color32::WHITE)
        .size()
        .x
        <= max_w
    {
        return text.to_string();
    }
    let chars: Vec<char> = text.chars().collect();
    let mut lo = 0usize;
    let mut hi = chars.len();
    while lo < hi {
        let mid = (lo + hi).div_ceil(2);
        let candidate: String = chars[..mid].iter().collect::<String>() + "…";
        let w = painter
            .layout_no_wrap(candidate, font.clone(), Color32::WHITE)
            .size()
            .x;
        if w <= max_w {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    chars[..lo].iter().collect::<String>() + "…"
}

fn mix_color(a: Color32, b: Color32, t: f32) -> Color32 {
    let t = t.clamp(0.0, 1.0);
    let lerp = |x: u8, y: u8| (x as f32 + (y as f32 - x as f32) * t).round() as u8;
    Color32::from_rgba_premultiplied(
        lerp(a.r(), b.r()),
        lerp(a.g(), b.g()),
        lerp(a.b(), b.b()),
        lerp(a.a(), b.a()),
    )
}

fn format_size(size: Option<u64>) -> Option<String> {
    let bytes = size?;
    if bytes >= 1024 * 1024 {
        Some(format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0)))
    } else if bytes >= 1024 {
        Some(format!("{} KB", (bytes / 1024).max(1)))
    } else {
        Some(format!("{bytes} B"))
    }
}

fn file_meta_line(path: &Path, size: Option<u64>) -> String {
    let ext = path
        .extension()
        .map(|s| s.to_string_lossy().to_uppercase())
        .unwrap_or_default();
    let sz = format_size(size);
    match (ext.is_empty(), sz) {
        (false, Some(sz)) => format!("{ext} · {sz}"),
        (false, None) => ext,
        (true, Some(sz)) => sz,
        (true, None) => String::new(),
    }
}

impl super::KakaViewApp {
    pub fn draw_welcome(&mut self, ui: &mut egui::Ui, rect: egui::Rect) {
        let pal = theme::active_palette();
        let painter = ui.painter().clone();
        let cx = rect.center().x;

        let recents_stale = self
            .recents_probe
            .as_ref()
            .map(|(snapshot, _, at)| {
                snapshot.as_slice() != self.st.config.recents.as_slice()
                    || at.elapsed() > Duration::from_secs(2)
            })
            .unwrap_or(true);
        if recents_stale {
            let entries: Vec<(PathBuf, Option<u64>)> = self
                .st
                .config
                .recents
                .iter()
                .map(PathBuf::from)
                .filter(|p| p.is_file())
                .take(4)
                .map(|p| {
                    let size = std::fs::metadata(&p).map(|m| m.len()).ok();
                    (p, size)
                })
                .collect();
            self.recents_probe = Some((
                self.st.config.recents.clone(),
                entries,
                std::time::Instant::now(),
            ));
        }
        let recents: Vec<(PathBuf, Option<u64>)> = self
            .recents_probe
            .as_ref()
            .map(|(_, entries, _)| entries.clone())
            .unwrap_or_default();
        for (p, _) in &recents {
            if self.st.thumb_for_path(p).is_none() {
                self.st.submit_thumb_job(p, 0, 2);
            }
        }

        let compact = rect.height() < 560.0;
        let s: f32 = if compact { 0.8 } else { 1.0 };

        let logo = 64.0 * s;
        let logo_to_title = 18.0 * s;
        let title_font = theme::font_semibold(26.0);
        let title_h = painter
            .layout_no_wrap("KakaView".to_string(), title_font.clone(), pal.ink)
            .size()
            .y;
        let title_to_sub = 8.0 * s;
        let sub_font = theme::font_regular(13.0);
        let sub_h = painter
            .layout_no_wrap(
                "轻量、纯粹地看清每一张图".to_string(),
                sub_font.clone(),
                pal.muted,
            )
            .size()
            .y;
        let sub_to_btn = 30.0 * s;
        let btn_h = theme::size::BUTTON_LG * s.max(0.9f32);

        let w_recents = if rect.width() < 600.0 {
            (rect.width() - 40.0).max(200.0)
        } else {
            RECENTS_W
        };
        let card_w = (w_recents - CARD_GAP * 3.0) / 4.0;
        let card_h = CARD_H * s;

        let btn_to_sec = 34.0 * s;
        let sec_title_h = 20.0;
        let sec_gap = 10.0 * s;
        let sec_to_footer = 26.0 * s;

        let has_recents = !recents.is_empty();
        let recents_total_h = sec_title_h + sec_gap + card_h;

        let footer_text =
            "拖入图片或文件夹即可查看   ·   支持 PSD / PSB / AI / PDF / EPS   ·   按 / 查看快捷键";
        let footer_font = theme::font_regular(11.0);

        let block_h_with_recents = logo
            + logo_to_title
            + title_h
            + title_to_sub
            + sub_h
            + sub_to_btn
            + btn_h
            + btn_to_sec
            + recents_total_h
            + sec_to_footer
            + 16.0;

        let mut top = rect.center().y - 12.0 - block_h_with_recents * 0.5;
        if has_recents && top + block_h_with_recents - 16.0 > rect.max.y - 56.0 {
            let shifted_top = rect.max.y
                - 56.0
                - 16.0
                - sec_to_footer
                - recents_total_h
                - btn_to_sec
                - btn_h
                - sub_to_btn
                - sub_h
                - title_to_sub
                - title_h
                - logo_to_title
                - logo;
            if shifted_top >= rect.min.y + 8.0 {
                top = shifted_top;
            }
        }

        let show_recents = has_recents
            && top
                + logo
                + logo_to_title
                + title_h
                + title_to_sub
                + sub_h
                + sub_to_btn
                + btn_h
                + btn_to_sec
                + recents_total_h
                <= rect.max.y - 56.0;

        let block_h = if show_recents {
            block_h_with_recents
        } else {
            logo + logo_to_title
                + title_h
                + title_to_sub
                + sub_h
                + sub_to_btn
                + btn_h
                + 80.0 * s
                + 16.0
        };
        top = (rect.center().y - 12.0 - block_h * 0.5).max(rect.min.y + 8.0);

        let mut y = top;
        if let Some(tex) = &self.brand_tex {
            let logo_rect = Rect::from_center_size(pos2(cx, y + logo * 0.5), vec2(logo, logo));
            let mut sh = pal.shadow_card;
            sh.blur = 20;
            sh.offset = [0, 6];
            painter.add(sh.as_shape(logo_rect, CornerRadius::same(16)));
            painter.image(
                tex.id(),
                logo_rect,
                Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)),
                Color32::WHITE,
            );
        }
        y += logo + logo_to_title;

        painter.text(
            pos2(cx, y + title_h * 0.5),
            Align2::CENTER_CENTER,
            "KakaView",
            title_font,
            pal.ink,
        );
        y += title_h + title_to_sub;

        painter.text(
            pos2(cx, y + sub_h * 0.5),
            Align2::CENTER_CENTER,
            "轻量、纯粹地看清每一张图",
            sub_font,
            pal.muted,
        );
        y += sub_h + sub_to_btn;

        let btn_file = widgets::Button::new("打开文件")
            .variant(widgets::ButtonVariant::Primary)
            .size(widgets::ButtonSize::Lg)
            .icon(Icon::FolderOpen)
            .shortcut("Ctrl+O");
        let btn_dir = widgets::Button::new("打开文件夹")
            .variant(widgets::ButtonVariant::Secondary)
            .size(widgets::ButtonSize::Lg)
            .icon(Icon::Folder);
        let row_w = btn_file.desired_width(ui) + 12.0 + btn_dir.desired_width(ui);
        let btn_rect = Rect::from_min_size(pos2(cx - row_w * 0.5, y), vec2(row_w, btn_h));
        ui.scope_builder(egui::UiBuilder::new().max_rect(btn_rect), |ui| {
            ui.horizontal(|ui| {
                if btn_file.show(ui, Id::new("new-home-open-file")).clicked() {
                    self.st.open_dialog();
                }
                ui.add_space(12.0);
                if btn_dir.show(ui, Id::new("new-home-open-folder")).clicked() {
                    if let Some(dir) = rfd::FileDialog::new()
                        .set_title("选择包含图片的文件夹")
                        .pick_folder()
                    {
                        self.st.open_target(&dir);
                    }
                }
            });
        });
        y += btn_h;

        if show_recents {
            y += btn_to_sec;
            painter.text(
                pos2(cx - w_recents * 0.5, y + sec_title_h * 0.5),
                Align2::LEFT_CENTER,
                "最近查看",
                theme::font_medium(11.5),
                pal.muted,
            );

            const CONFIRM_SECS: f64 = 3.0;
            let armed_id = Id::new("new-welcome-clear-recents-armed");
            let now = ui.ctx().input(|i| i.time);
            let armed_at = ui.ctx().data(|d| d.get_temp::<f64>(armed_id));
            let armed = armed_at.is_some_and(|t| now - t < CONFIRM_SECS);
            if let Some(t) = armed_at {
                if armed {
                    ui.ctx()
                        .request_repaint_after(Duration::from_secs_f64(CONFIRM_SECS - (now - t)));
                } else {
                    ui.ctx().data_mut(|d| d.remove_temp::<f64>(armed_id));
                }
            }

            let clear_right = cx + w_recents * 0.5;
            let clear_rect = Rect::from_min_max(
                pos2(clear_right - 96.0, y + sec_title_h * 0.5 - 14.0),
                pos2(clear_right, y + sec_title_h * 0.5 + 14.0),
            );
            let clear_font = theme::font_regular(11.0);
            let clear_label = if armed { "确认清空？" } else { "清空" };
            let press = widgets::pressable(
                ui,
                Id::new("new-welcome-clear-btn"),
                clear_rect,
                CornerRadius::same(6),
            );
            if press.hover_t > 0.01 {
                painter.rect_filled(
                    clear_rect,
                    CornerRadius::same(6),
                    pal.surface_hover.gamma_multiply(press.hover_t),
                );
            }
            painter.text(
                pos2(clear_right, clear_rect.center().y),
                Align2::RIGHT_CENTER,
                clear_label,
                clear_font,
                if armed {
                    pal.danger
                } else if press.response.hovered() {
                    pal.ink_soft
                } else {
                    pal.muted
                },
            );
            if press.response.clicked() {
                if armed {
                    self.st.config.recents.clear();
                    self.st.save_config_async();
                    ui.ctx().data_mut(|d| d.remove_temp::<f64>(armed_id));
                } else {
                    ui.ctx().data_mut(|d| d.insert_temp(armed_id, now));
                }
            }

            y += sec_title_h + sec_gap;
            for (i, (p, file_size)) in recents.iter().enumerate() {
                let x0 = cx - w_recents * 0.5 + i as f32 * (card_w + CARD_GAP);
                self.draw_recent_card(
                    ui,
                    &painter,
                    &pal,
                    p,
                    *file_size,
                    card_w,
                    card_h,
                    pos2(x0, y),
                    s,
                );
            }
            y += card_h + sec_to_footer;
        } else {
            let hint_y = y + 80.0 * s;
            painter.text(
                pos2(cx, hint_y),
                Align2::CENTER_CENTER,
                "将图片或文件夹拖到这里即可开始查看",
                theme::font_regular(12.5),
                pal.muted,
            );
            y += 80.0 * s + 40.0 * s;
        }

        painter.text(
            pos2(cx, y),
            Align2::CENTER_CENTER,
            footer_text,
            footer_font,
            pal.faint,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_recent_card(
        &mut self,
        ui: &mut Ui,
        painter: &egui::Painter,
        pal: &theme::Palette,
        path: &Path,
        file_size: Option<u64>,
        card_w: f32,
        card_h: f32,
        origin: Pos2,
        s: f32,
    ) {
        let base_card = Rect::from_min_size(origin, vec2(card_w, card_h));
        let press = widgets::pressable(
            ui,
            Id::new(("new-recent-card", path.to_string_lossy().to_string())),
            base_card,
            CornerRadius::same(10),
        );
        let h = press.hover_t;
        let lift = -2.0 * h * (1.0 - press.press_t);
        let card = base_card.translate(vec2(0.0, lift));

        let mut sh = pal.shadow_card;
        sh.color = sh.color.gamma_multiply(0.8 + 0.6 * h);
        painter.add(sh.as_shape(card, CornerRadius::same(10)));
        painter.rect_filled(card, CornerRadius::same(10), pal.card_bg);
        let border_col = mix_color(pal.glass_stroke, pal.border_strong, h);
        painter.rect_stroke(
            card,
            CornerRadius::same(10),
            Stroke::new(1.0, border_col),
            StrokeKind::Inside,
        );

        let thumb_h = 74.0 * s;
        let tr = Rect::from_min_size(card.min + vec2(6.0, 6.0), vec2(card_w - 12.0, thumb_h));
        painter.rect_filled(tr, CornerRadius::same(6), pal.chip_bg);
        let tex_info = self
            .st
            .thumb_for_path(path)
            .map(|t| (t.id(), t.size_vec2()));
        if let Some((tex_id, size_vec)) = tex_info {
            let uv_rect = tr.shrink(4.0);
            if size_vec.x > 0.0 && size_vec.y > 0.0 {
                let scale = (uv_rect.width() / size_vec.x).min(uv_rect.height() / size_vec.y);
                let draw_size = size_vec * scale;
                let dst = Rect::from_center_size(uv_rect.center(), draw_size);
                painter.image(
                    tex_id,
                    dst,
                    Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)),
                    Color32::WHITE,
                );
            }
        } else {
            icons::draw(painter, Icon::Image, tr.center(), 16.0, pal.faint);
        }

        let text_left = card.min.x + 8.0;
        let text_max_w = card_w - 16.0;
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| path.to_string_lossy().to_string());
        let name_font = theme::font_medium(11.0);
        let name_str = ellipsize(painter, &name, name_font.clone(), text_max_w);
        let name_y = tr.max.y + (card_h - thumb_h - 12.0) * 0.30 + 5.0;
        painter.text(
            pos2(text_left, name_y),
            Align2::LEFT_CENTER,
            name_str,
            name_font,
            pal.ink,
        );

        let meta = file_meta_line(path, file_size);
        if !meta.is_empty() {
            let meta_str = ellipsize(painter, &meta, theme::font_regular(11.0), text_max_w);
            painter.text(
                pos2(text_left, name_y + 15.0),
                Align2::LEFT_CENTER,
                meta_str,
                theme::font_regular(11.0),
                pal.muted,
            );
        }

        if press.response.hovered() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        }
        if press.response.clicked() {
            self.st.open_target(path);
        }
        widgets::tooltip(press.response, &path.to_string_lossy(), "");
    }

    pub fn draw_help_window(&mut self, ctx: &egui::Context) {
        let anim_id = Id::new("help-modal-anim");
        let shown_id = Id::new("help-modal-shown");
        if !self.st.show_help {
            ctx.data_mut(|d| {
                d.remove_temp::<bool>(shown_id);
                d.remove_temp::<f32>(anim_id);
            });
            return;
        }

        if !ctx.data_mut(|d| d.get_temp::<bool>(shown_id).unwrap_or(false)) {
            let _ = theme::anim_value(ctx, anim_id, 0.0, theme::Motion::Base);
            ctx.data_mut(|d| d.insert_temp(shown_id, true));
        }
        let t = theme::anim_value(ctx, anim_id, 1.0, theme::Motion::Base);
        let pal = theme::active_palette();
        let screen = ctx.content_rect();
        let width = 700.0f32.min((screen.width() - 48.0).max(280.0));

        type HelpItem = (&'static str, &'static [&'static str]);
        let group_browse: [HelpItem; 9] = [
            ("上一项 / 下一项（含页，↑↓同向）", &["←", "→"]),
            ("仅文档内翻页（不跨文件）", &["PgUp", "PgDn"]),
            ("强制切换上 / 下一个文件", &["Ctrl+←", "Ctrl+→"]),
            ("跳转到指定页（或点底栏页码）", &["G"]),
            ("空格短按下一张（Shift+空格上一张）", &["空格"]),
            ("列表首 / 末个文件（单文档内跳首末页）", &["Home", "End"]),
            ("平移图片", &["空格+拖动", "右键拖动"]),
            ("返回首页", &["Ctrl+W"]),
            ("逐层退出（Esc 末级行为可选）", &["Esc"]),
        ];
        let group_edit: [HelpItem; 9] = [
            ("右旋 / 左旋（亦 Shift+R）", &["R", "L"]),
            ("水平翻转 / 垂直翻转", &["H", "V"]),
            ("重命名文件", &["F2"]),
            ("保存旋转到原文件", &["S"]),
            ("撤销删除、重命名或覆盖保存", &["Ctrl+Z"]),
            ("复制图片", &["Ctrl+C"]),
            ("导出 PNG / 导出 JPG", &["Ctrl+S", "Ctrl+Shift+S"]),
            ("移入回收站 / 收藏", &["Del", "Ctrl+D"]),
            ("在 Photoshop 中打开", &["P"]),
        ];
        let group_zoom: [HelpItem; 7] = [
            ("放大 / 缩小（Ctrl++ / Ctrl+- 同效）", &["+", "-"]),
            ("适应窗口 / 1:1 实际大小（Ctrl+0 亦适应）", &["F", "0", "1"]),
            ("双击：以点击处为中心 1:1 / 还原", &["双击"]),
            ("锁定缩放（切图保持倍率）", &["Ctrl+K"]),
            ("切换全屏（Ctrl+F 同效）", &["F11", "Enter"]),
            ("纯净看图", &["Shift+H"]),
            ("幻灯片放映", &["F5"]),
        ];
        let group_ui: [HelpItem; 9] = [
            ("缩略图面板", &["B", "Ctrl+T"]),
            ("信息面板", &["I"]),
            ("鹰眼导航", &["Ctrl+B"]),
            ("切换左键习惯（平移/拎图）", &["M"]),
            ("搜索文件名", &["Ctrl+Shift+F"]),
            ("键盘快捷键帮助", &["/", "F1"]),
            ("打开文件 / 粘贴剪贴板", &["Ctrl+O", "Ctrl+V"]),
            ("复制文件路径", &["Ctrl+Shift+C"]),
            ("刷新当前目录列表", &["Ctrl+R"]),
        ];

        const ESC_TIP: &str = "Esc 依次：关弹窗/菜单 → 退出输入 → 停止放映 → 退纯净/全屏 → 收起面板（每次一个）→ 返回首页或关窗（可在设置选）";
        const WHEEL_TIP: &str = "滚轮默认缩放画面（可在设置改为翻图） · S 保存旋转支持 JPG/PNG/BMP/WebP（仅限静态图，动图不支持覆盖） · Del 默认弹确认，Ctrl+Z 可撤销";
        const DRAG_TIP: &str = "提示：长按图片约 0.35–0.4 秒不动再拖可拎图到 PS/桌面；M 键切换平移/拎图习惯";

        let mut close_clicked = false;
        let scale = 0.985 + 0.015 * t;
        let xform = egui::emath::TSTransform::new(screen.center().to_vec2() * (1.0 - scale), scale);

        egui::Modal::new(Id::new("help-modal"))
            .backdrop_color(pal.scrim.gamma_multiply(t))
            .frame(Frame::new())
            .area(egui::Modal::default_area(Id::new("help-modal")).fade_in(false))
            .show(ctx, |ui| {
                let mut content = |ui: &mut Ui| {
                    Frame::new()
                        .fill(pal.surface.gamma_multiply(t))
                        .stroke(Stroke::new(1.0, pal.border_strong.gamma_multiply(t)))
                        .corner_radius(theme::RADIUS_PANEL)
                        .inner_margin(Margin::symmetric(20, 14))
                        .shadow(egui::Shadow {
                            color: pal.shadow_dialog.color.gamma_multiply(t),
                            ..pal.shadow_dialog
                        })
                        .show(ui, |ui| {
                            ui.set_opacity(t);
                            ui.set_width((width - 40.0).max(120.0));
                            ui.spacing_mut().item_spacing.y = 0.0;

                            ui.allocate_ui_with_layout(
                                vec2(ui.available_width(), 32.0),
                                Layout::left_to_right(Align::Center),
                                |ui| {
                                    ui.label(
                                        egui::RichText::new("键盘快捷键")
                                            .font(theme::font_semibold(15.0))
                                            .color(pal.ink),
                                    );
                                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                        let (rect, response) = ui.allocate_exact_size(
                                            vec2(28.0, 28.0),
                                            Sense::click(),
                                        );
                                        let hovered = response.hovered();
                                        let press = ui.ctx().animate_bool(
                                            Id::new("help-v2-close-hover"),
                                            hovered,
                                        );
                                        if press > 0.01 {
                                            ui.painter().rect_filled(
                                                rect,
                                                CornerRadius::same(8),
                                                pal.surface_hover.gamma_multiply(press),
                                            );
                                        }
                                        if hovered {
                                            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                                        }
                                        icons::draw(
                                            ui.painter(),
                                            Icon::Close,
                                            rect.center(),
                                            15.0,
                                            mix_color(pal.muted, pal.ink, press),
                                        );
                                        if response.clicked() {
                                            close_clicked = true;
                                        }
                                    });
                                },
                            );

                            ui.add_space(12.0);

                            let inner_w = ui.available_width();
                            let caption_font = theme::font_caption();
                            let body_font = theme::font_body();
                            let label_h = |text: &str, font: egui::FontId| {
                                ui.painter()
                                    .layout(text.to_string(), font, pal.muted, inner_w)
                                    .size()
                                    .y
                            };
                            // footer 与弹窗边距单独预留真实测量高度，滚动区只占剩余空间，避免底部裁字或压扁。
                            let tips_h = label_h(ESC_TIP, caption_font.clone())
                                + theme::space::XS
                                + label_h(WHEEL_TIP, caption_font)
                                + 4.0;
                            let footer_actions_h = if inner_w < 660.0 {
                                label_h(DRAG_TIP, body_font)
                                    + theme::space::S
                                    + theme::size::CONTROL
                            } else {
                                theme::size::CONTROL.max(label_h("提示", body_font))
                            };
                            let footer_h = theme::space::S
                                + 1.0
                                + theme::space::M
                                + tips_h
                                + theme::space::S
                                + 1.0
                                + theme::space::S
                                + footer_actions_h;
                            let header_h = 32.0 + theme::space::M + 28.0 + theme::space::S;
                            let avail_total_h = (screen.height() - 32.0).max(240.0);
                            let body_max_h = (avail_total_h - header_h - footer_h).max(80.0);
                            let scroll = &mut ui.spacing_mut().scroll;
                            scroll.floating = false;
                            scroll.bar_width = 6.0;
                            scroll.bar_inner_margin = 4.0;
                            scroll.bar_outer_margin = 2.0;
                            egui::ScrollArea::vertical()
                                .id_salt(Id::new("help-modal-body-scroll"))
                                .max_height(body_max_h)
                                .auto_shrink([false, true])
                                .scroll_bar_visibility(
                                    egui::scroll_area::ScrollBarVisibility::VisibleWhenNeeded,
                                )
                                .show(ui, |ui| {
                                    let content_w = (ui.available_width() - 4.0).max(120.0);
                                    ui.set_width(content_w);
                                    ui.spacing_mut().item_spacing.y = 0.0;

                                    if content_w < 600.0 {
                                        draw_help_group(ui, "浏览与翻页", &group_browse, &pal);
                                        draw_help_group(ui, "图像处理", &group_edit, &pal);
                                        draw_help_group(ui, "缩放与视图", &group_zoom, &pal);
                                        draw_help_group(ui, "界面与操作", &group_ui, &pal);
                                    } else {
                                        let col_gap = 24.0;
                                        let col_w = ((content_w - col_gap) * 0.5).max(180.0);
                                        ui.horizontal_top(|ui| {
                                            ui.spacing_mut().item_spacing.x = 0.0;
                                            ui.allocate_ui_with_layout(
                                                vec2(col_w, 1.0),
                                                Layout::top_down(Align::Min),
                                                |ui| {
                                                    ui.set_width(col_w);
                                                    draw_help_group(ui, "浏览与翻页", &group_browse, &pal);
                                                    ui.add_space(8.0);
                                                    draw_help_group(ui, "界面与操作", &group_ui, &pal);
                                                },
                                            );
                                            ui.add_space(col_gap);
                                            ui.allocate_ui_with_layout(
                                                vec2(col_w, 1.0),
                                                Layout::top_down(Align::Min),
                                                |ui| {
                                                    ui.set_width(col_w);
                                                    draw_help_group(ui, "图像处理", &group_edit, &pal);
                                                    ui.add_space(8.0);
                                                    draw_help_group(ui, "缩放与视图", &group_zoom, &pal);
                                                },
                                            );
                                        });
                                    }
                                    ui.add_space(8.0);
                                });

                            ui.add_space(theme::space::S);
                            ui.painter().rect_filled(
                                Rect::from_min_size(ui.cursor().min, vec2(ui.available_width(), 1.0)),
                                0.0,
                                pal.border,
                            );
                            ui.add_space(theme::space::M);
                            ui.add(
                                egui::Label::new(
                                    egui::RichText::new(ESC_TIP)
                                        .font(theme::font_caption())
                                        .color(pal.muted),
                                )
                                .wrap(),
                            );
                            ui.add_space(theme::space::XS);
                            ui.add(
                                egui::Label::new(
                                    egui::RichText::new(WHEEL_TIP)
                                        .font(theme::font_caption())
                                        .color(pal.muted),
                                )
                                .wrap(),
                            );
                            ui.add_space(theme::space::S);
                            ui.painter().rect_filled(
                                Rect::from_min_size(ui.cursor().min, vec2(ui.available_width(), 1.0)),
                                0.0,
                                pal.border,
                            );
                            ui.add_space(theme::space::S);

                            let footer_w = ui.available_width();
                            if footer_w < 660.0 {
                                ui.add(
                                    egui::Label::new(
                                        egui::RichText::new(DRAG_TIP)
                                            .font(theme::font_body())
                                            .color(pal.muted),
                                    )
                                    .wrap(),
                                );
                                ui.add_space(theme::space::S);
                                if widgets::Button::new("默认看图器与右键菜单设置")
                                    .variant(widgets::ButtonVariant::Secondary)
                                    .size(widgets::ButtonSize::Sm)
                                    .icon(Icon::External)
                                    .show(ui, Id::new("help-v2-assoc-settings"))
                                    .clicked()
                                {
                                    self.assoc_open = true;
                                    self.assoc_stats_cache = None;
                                    self.st.show_help = false;
                                }
                            } else {
                                ui.horizontal(|ui| {
                                    ui.spacing_mut().item_spacing.x = theme::space::S;
                                    let right_w = 200.0;
                                    let tip_w = (ui.available_width() - right_w - theme::space::S).max(120.0);
                                    ui.allocate_ui_with_layout(
                                        vec2(tip_w, theme::size::CONTROL),
                                        Layout::left_to_right(Align::Center),
                                        |ui| {
                                            ui.add(
                                                egui::Label::new(
                                                    egui::RichText::new(DRAG_TIP)
                                                        .font(theme::font_body())
                                                        .color(pal.muted),
                                                )
                                                .truncate(),
                                            );
                                        },
                                    );
                                    ui.allocate_ui_with_layout(
                                        vec2(right_w, theme::size::CONTROL),
                                        Layout::right_to_left(Align::Center),
                                        |ui| {
                                            if widgets::Button::new("默认看图器与右键菜单设置")
                                                .variant(widgets::ButtonVariant::Secondary)
                                                .size(widgets::ButtonSize::Sm)
                                                .icon(Icon::External)
                                                .show(ui, Id::new("help-v2-assoc-settings"))
                                                .clicked()
                                            {
                                                self.assoc_open = true;
                                                self.assoc_stats_cache = None;
                                                self.st.show_help = false;
                                            }
                                        },
                                    );
                                });
                            }
                        });
                };
                if t < 1.0 {
                    ui.with_visual_transform(xform, content);
                } else {
                    content(ui);
                }
            });
        self.st.show_help = !close_clicked;
    }
}

fn draw_help_group(ui: &mut Ui, title: &str, items: &[(&str, &[&str])], pal: &theme::Palette) {
    ui.add_space(6.0);
    ui.label(
        egui::RichText::new(title)
            .font(theme::font_semibold(11.0))
            .color(pal.muted),
    );
    ui.add_space(6.0);
    draw_help_rows(ui, items, pal);
}

fn draw_help_rows(ui: &mut Ui, items: &[(&str, &[&str])], pal: &theme::Palette) {
    let key_font = theme::font_medium(11.0);
    let label_font = theme::font_regular(12.0);
    let row_h = 29.0f32;
    for (label, keys) in items {
        let width = ui.available_width();
        let (rect, _) = ui.allocate_exact_size(vec2(width, row_h), Sense::hover());

        let mut chips: Vec<(String, FontId, f32)> = Vec::with_capacity(keys.len());
        for k in keys.iter() {
            let font = if k.chars().count() == 1 {
                theme::font_number(11.0)
            } else {
                key_font.clone()
            };
            let text_w = ui
                .painter()
                .layout_no_wrap((*k).to_string(), font.clone(), pal.ink_soft)
                .size()
                .x;
            let cw = (text_w + 10.0).max(22.0);
            chips.push(((*k).to_string(), font, cw));
        }

        let chips_w: f32 = if chips.is_empty() {
            0.0
        } else {
            chips.iter().map(|(_, _, cw)| cw + 4.0).sum::<f32>() - 4.0
        };
        let label_max_w = (width - chips_w - 10.0).max(24.0);
        let label_str = ellipsize(ui.painter(), label, label_font.clone(), label_max_w);
        ui.painter().text(
            pos2(rect.min.x, rect.center().y),
            Align2::LEFT_CENTER,
            label_str,
            label_font.clone(),
            pal.ink,
        );

        let mut right_x = rect.max.x;
        for (text, font, cw) in chips.into_iter().rev() {
            let chip_rect = Rect::from_min_max(
                pos2(right_x - cw, rect.center().y - 10.0),
                pos2(right_x, rect.center().y + 10.0),
            );
            ui.painter()
                .rect_filled(chip_rect, CornerRadius::same(5), pal.chip_bg);
            ui.painter().rect_stroke(
                chip_rect,
                CornerRadius::same(5),
                Stroke::new(1.0, pal.border),
                StrokeKind::Inside,
            );
            ui.painter().text(
                chip_rect.center(),
                Align2::CENTER_CENTER,
                text,
                font,
                pal.ink_soft,
            );
            right_x -= cw + 4.0;
        }

        ui.painter().rect_filled(
            Rect::from_min_max(
                pos2(rect.min.x, rect.max.y - 1.0),
                pos2(rect.max.x, rect.max.y),
            ),
            0.0,
            pal.border.gamma_multiply(0.65),
        );
    }
}
