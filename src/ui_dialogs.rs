//! 画布主窗口内的业务弹窗：导出、重命名、旋转覆盖保存确认、删除确认、PDF 密码、文件关联。
//! 欢迎页与使用说明见 `ui_modals.rs`；设置与关于见 `ui_settings.rs`。

use super::*;

impl KakaViewApp {
    pub(super) fn draw_png_export_window(&mut self, ctx: &egui::Context) {
        let anim_id = Id::new("png-export-modal-anim");
        let shown_id = Id::new("png-export-modal-shown");
        if self.st.png_export_target.is_none() {
            ctx.data_mut(|d| d.remove_temp::<bool>(shown_id));
            return;
        }
        // anim_value 首次调用直接返回目标值：打开的第一帧先把种子置 0，之后每帧向 1 推进
        if !ctx.data_mut(|d| d.get_temp::<bool>(shown_id).unwrap_or(false)) {
            let _ = theme::anim_value(ctx, anim_id, 0.0, theme::Motion::Base);
            ctx.data_mut(|d| d.insert_temp(shown_id, true));
        }
        let t = theme::anim_value(ctx, anim_id, 1.0, theme::Motion::Base);
        let pal = theme::active_palette();
        let source_dims = self.st.png_export_native_dims.or_else(|| {
            self.st.png_export_source.as_ref().map(|img| img.dimensions())
        });
        let is_pdf_source = matches!(
            self.st.kind,
            Some(kakaview_core::decode::FileKind::Pdf | kakaview_core::decode::FileKind::AiPdf)
        );
        let is_gif_source = self.st.gif_frame_count() > 1;
        let mut confirm = false;
        let mut cancel = false;
        let mut quick_original = false;
        let export_size_valid = self.st.png_export_dimensions().is_some();
        let screen = ctx.content_rect();
        // 宽度按屏幕自适应（小屏不超出）
        let width =
            410.0f32.min((screen.width() - 2.0 * theme::space::XL).max(theme::space::XL * 8.0));
        // 正文可滚动：屏幕高度减去四周留白、标题行与底部按钮
        let body_max = (screen.height()
            - 2.0 * theme::space::XL
            - 2.0 * theme::space::L
            - theme::size::CONTROL
            - theme::size::BUTTON
            - 2.0 * theme::space::M)
            .max(theme::space::XL * 4.0);
        let scale = 0.98 + 0.02 * t;
        let xform = egui::emath::TSTransform::new(screen.center().to_vec2() * (1.0 - scale), scale);
        let mut ok_focused = false;
        let mut cancel_focused = false;
        let mut quick_focused = false;
        let modal_resp = egui::Modal::new(Id::new("png-export-modal"))
            .backdrop_color(pal.scrim.gamma_multiply(t))
            .frame(Frame::new())
            .area(egui::Modal::default_area(Id::new("png-export-modal")).fade_in(false))
            .show(ctx, |ui| {
                let mut content = |ui: &mut Ui| {
                    Frame::new()
                        .fill(pal.surface.gamma_multiply(t))
                        .stroke(Stroke::new(1.0, pal.border_strong.gamma_multiply(t)))
                        .corner_radius(RADIUS_PANEL)
                        .inner_margin(Margin::symmetric(
                            theme::space::XL as i8,
                            theme::space::L as i8,
                        ))
                        .shadow(egui::Shadow {
                            color: pal.shadow_dialog.color.gamma_multiply(t),
                            ..pal.shadow_dialog
                        })
                        .show(ui, |ui| {
                            ui.set_opacity(t);
                            let inner_w = (width - theme::space::XL * 2.0)
                                .max(260.0)
                                .min((screen.width() - theme::space::XL * 2.0).max(260.0));
                            ui.set_width(inner_w);
                            let fmt = self.st.png_export_format;
                            let fmt_name = match fmt {
                                kakaview_core::file_ops::ExportFormat::Png => "PNG",
                                kakaview_core::file_ops::ExportFormat::Jpeg { .. } => "JPG",
                                kakaview_core::file_ops::ExportFormat::WebP => "WebP",
                            };
                            ui.horizontal(|ui| {
                                ui.label(
                                    egui::RichText::new(format!("导出为 {fmt_name}"))
                                        .font(theme::font_title())
                                        .color(pal.ink),
                                );
                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    if icon_button(
                                        ui,
                                        Id::new("png-export-close-x"),
                                        Icon::Close,
                                        vec2(theme::size::HIT_MIN, theme::size::HIT_MIN),
                                        theme::size::ICON_SM,
                                        Color32::TRANSPARENT,
                                        pal.muted,
                                        "关闭",
                                        "",
                                    )
                                    .clicked()
                                    {
                                        cancel = true;
                                    }
                                });
                            });
                            ui.add_space(theme::space::XS);
                            let preview = self.st.png_export_dimensions();
                            egui::ScrollArea::vertical()
                                .max_height(body_max)
                                .show(ui, |ui| {
                                    ui.label(
                                        egui::RichText::new(match fmt {
                                            kakaview_core::file_ops::ExportFormat::Png => {
                                                "PNG 无损格式，保留透明通道，大小主要由分辨率决定。"
                                            }
                                            kakaview_core::file_ops::ExportFormat::Jpeg { .. } => {
                                                "JPG 通用格式，透明区域会填充为白色。"
                                            }
                                            kakaview_core::file_ops::ExportFormat::WebP => {
                                                "WebP 无损格式，透明通道完整保留。"
                                            }
                                        })
                                        .font(theme::font_body())
                                        .color(pal.muted),
                                    );
                                    if matches!(fmt, kakaview_core::file_ops::ExportFormat::Jpeg { .. }) {
                                        ui.add_space(theme::space::S);
                                        ui.label(
                                            egui::RichText::new(format!("JPG 质量：{}", self.st.png_export_jpeg_quality))
                                                .font(theme::font_caption())
                                                .color(pal.muted),
                                        );
                                        let mut q = f32::from(self.st.png_export_jpeg_quality);
                                        ui.add_space(theme::space::XS);
                                        widgets::slider(ui, &mut q, 60.0..=100.0);
                                        self.st.png_export_jpeg_quality = q.round() as u8;
                                        ui.add_space(theme::space::S);
                                    }
                                    if is_gif_source {
                                        ui.label(
                                            egui::RichText::new("动图导出仅包含当前静态帧，不会保留动画")
                                                .font(theme::font_caption())
                                                .color(Color32::from_rgb(196, 132, 20)),
                                        );
                                        ui.add_space(theme::space::XS);
                                    }
                                    if let Some((width, height)) = source_dims {
                                        ui.label(
                                            egui::RichText::new(format!(
                                                "原始尺寸：{width} × {height} px"
                                            ))
                                            .font(theme::font_number(theme::TYPE_BODY))
                                            .color(pal.ink_soft),
                                        );
                                        if is_pdf_source {
                                            ui.label(
                                                egui::RichText::new("PDF 按 144 DPI 渲染")
                                                    .font(theme::font_caption())
                                                    .color(pal.muted),
                                            );
                                        }
                                    }
                                    ui.add_space(theme::space::M);
                                    if widgets::radio(
                                        ui,
                                        self.st.png_export_size_mode == PngExportSizeMode::Original,
                                        "保持原始尺寸",
                                    )
                                    .clicked()
                                    {
                                        self.st.png_export_size_mode = PngExportSizeMode::Original;
                                    }
                                    if widgets::radio(
                                        ui,
                                        self.st.png_export_size_mode == PngExportSizeMode::Percent,
                                        "按百分比缩放",
                                    )
                                    .clicked()
                                    {
                                        self.st.png_export_size_mode = PngExportSizeMode::Percent;
                                    }
                                    if self.st.png_export_size_mode == PngExportSizeMode::Percent {
                                        ui.horizontal(|ui| {
                                            for (label, value) in [
                                                ("25%", PngExportPercent::P25),
                                                ("50%", PngExportPercent::P50),
                                                ("75%", PngExportPercent::P75),
                                            ] {
                                                let sel = self.st.png_export_percent == value;
                                                let variant = if sel {
                                                    widgets::ButtonVariant::Primary
                                                } else {
                                                    widgets::ButtonVariant::Secondary
                                                };
                                                if widgets::Button::new(label)
                                                    .variant(variant)
                                                    .size(widgets::ButtonSize::Sm)
                                                    .show(ui, Id::new(("export-pct", label)))
                                                    .clicked()
                                                {
                                                    self.st.png_export_percent = value;
                                                }
                                            }
                                            let custom_sel =
                                                self.st.png_export_percent == PngExportPercent::Custom;
                                            let custom_variant = if custom_sel {
                                                widgets::ButtonVariant::Primary
                                            } else {
                                                widgets::ButtonVariant::Secondary
                                            };
                                            if widgets::Button::new("自定义")
                                                .variant(custom_variant)
                                                .size(widgets::ButtonSize::Sm)
                                                .show(ui, Id::new("export-pct-custom"))
                                                .clicked()
                                            {
                                                self.st.png_export_percent =
                                                    PngExportPercent::Custom;
                                            }
                                            let enabled = self.st.png_export_percent
                                                == PngExportPercent::Custom;
                                            style_export_drag_value(ui, enabled, |ui| {
                                                ui.add(
                                                    egui::DragValue::new(
                                                        &mut self.st.png_export_custom_percent,
                                                    )
                                                    .range(1..=1000)
                                                    .suffix("%"),
                                                );
                                            });
                                        });
                                    }
                                    if widgets::radio(
                                        ui,
                                        self.st.png_export_size_mode == PngExportSizeMode::Width,
                                        "指定宽度（保持比例）",
                                    )
                                    .clicked()
                                    {
                                        self.st.png_export_size_mode = PngExportSizeMode::Width;
                                    }
                                    if self.st.png_export_size_mode == PngExportSizeMode::Width {
                                        ui.horizontal(|ui| {
                                            ui.add_space(theme::space::XL);
                                            style_export_drag_value(ui, true, |ui| {
                                                ui.add(
                                                    egui::DragValue::new(&mut self.st.png_export_width)
                                                        .range(1..=32_768)
                                                        .suffix(" px"),
                                                );
                                            });
                                        });
                                    }
                                    if widgets::radio(
                                        ui,
                                        self.st.png_export_size_mode == PngExportSizeMode::Height,
                                        "指定高度（保持比例）",
                                    )
                                    .clicked()
                                    {
                                        self.st.png_export_size_mode = PngExportSizeMode::Height;
                                    }
                                    if self.st.png_export_size_mode == PngExportSizeMode::Height {
                                        ui.horizontal(|ui| {
                                            ui.add_space(theme::space::XL);
                                            style_export_drag_value(ui, true, |ui| {
                                                ui.add(
                                                    egui::DragValue::new(
                                                        &mut self.st.png_export_height,
                                                    )
                                                    .range(1..=32_768)
                                                    .suffix(" px"),
                                                );
                                            });
                                        });
                                    }
                                    ui.add_space(theme::space::S);
                                    if let Some((width, height)) = preview {
                                        ui.label(
                                            egui::RichText::new(format!(
                                                "输出尺寸：{width} × {height} px"
                                            ))
                                            .font(theme::font_number(theme::TYPE_BODY))
                                            .color(pal.accent_text),
                                        );
                                    } else {
                                        ui.label(
                                            egui::RichText::new("输出尺寸无效，请输入较小的正数。")
                                                .font(theme::font_caption())
                                                .color(pal.muted),
                                        );
                                    }
                                });
                            ui.add_space(theme::space::M);
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                let main_label = if self.st.png_export_size_mode
                                    == PngExportSizeMode::Original
                                {
                                    format!("导出为 {fmt_name}")
                                } else {
                                    "导出缩放尺寸".to_string()
                                };
                                let ok_resp = widgets::Button::new(main_label)
                                    .variant(widgets::ButtonVariant::Primary)
                                    .enabled(preview.is_some())
                                    .show(ui, Id::new("png-export-ok"));
                                ok_focused = ok_resp.has_focus();
                                if ok_resp.clicked() {
                                    confirm = true;
                                }
                                let cancel_resp = widgets::Button::new("取消")
                                    .variant(widgets::ButtonVariant::Secondary)
                                    .show(ui, Id::new("png-export-cancel"));
                                cancel_focused = cancel_resp.has_focus();
                                if cancel_resp.clicked() {
                                    cancel = true;
                                }
                                if self.st.png_export_size_mode != PngExportSizeMode::Original {
                                    let quick_resp = widgets::Button::new("原尺寸直出")
                                        .variant(widgets::ButtonVariant::Secondary)
                                        .show(ui, Id::new("png-export-quick"));
                                    quick_focused = quick_resp.has_focus();
                                    if quick_resp.clicked() {
                                        quick_original = true;
                                    }
                                }
                            });
                        });
                };
                if t < 1.0 {
                    ui.with_visual_transform(xform, content);
                } else {
                    content(ui);
                }
            });
        if modal_resp.backdrop_response.clicked() {
            cancel = true;
        }
        let button_focused = ok_focused || cancel_focused || quick_focused;
        let enter_pressed = ctx.input(|i| {
            i.events.iter().any(|e| {
                matches!(
                    e,
                    egui::Event::Key {
                        key: egui::Key::Enter,
                        pressed: true,
                        repeat: false,
                        ..
                    }
                )
            })
        }) && !button_focused
            && (ctx.text_edit_focused() || ctx.memory(|m| m.focused()).is_none());
        if quick_original {
            self.st.png_export_size_mode = PngExportSizeMode::Original;
            self.st.confirm_png_export();
        } else if cancel {
            ctx.memory_mut(|m| m.stop_text_input());
            self.st.cancel_png_export();
        } else if confirm || (enter_pressed && export_size_valid) {
            ctx.memory_mut(|m| m.stop_text_input());
            self.st.confirm_png_export();
        }
    }

    pub(super) fn draw_rename_window(&mut self, ctx: &egui::Context) {
        let Some(target) = self.st.rename_target.clone() else {
            return;
        };
        let pal = theme::active_palette();
        let mut confirm = false;
        let mut cancel = false;
        let modal_resp = egui::Modal::new(Id::new("rename-file-modal"))
            .area(egui::Modal::default_area(Id::new("rename-file-modal")).fade_in(false))
            .backdrop_color(pal.scrim.gamma_multiply(0.5))
            .frame(Frame::new())
            .show(ctx, |ui| {
                Frame::new()
                    .fill(pal.surface)
                    .stroke(Stroke::new(1.0, pal.border_strong))
                    .corner_radius(RADIUS_PANEL)
                    .inner_margin(Margin::symmetric(theme::space::XL as i8, theme::space::L as i8))
                    .show(ui, |ui| {
                        ui.set_width(360.0);
                        ui.label(egui::RichText::new("重命名文件").font(theme::font_title()).color(pal.ink));
                        ui.add_space(theme::space::S);
                        let fname = target.file_name().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
                        ui.label(egui::RichText::new(fname).font(theme::font_caption()).color(pal.muted));
                        ui.add_space(theme::space::M);
                        let mut edit = egui::TextEdit::singleline(&mut self.st.rename_text)
                            .hint_text("输入新文件名（不含扩展名）")
                            .desired_width(f32::INFINITY)
                            .show(ui);
                        let resp = &edit.response;
                        let enter_pressed = ui.input(|i| i.key_pressed(egui::Key::Enter) && !i.modifiers.shift);
                        if enter_pressed && (resp.has_focus() || resp.lost_focus()) {
                            ui.input_mut(|i| {
                                i.consume_key(egui::Modifiers::NONE, egui::Key::Enter)
                            });
                            confirm = true;
                        } else if (resp.has_focus() || resp.lost_focus())
                            && ui.input_mut(|i| {
                                i.consume_key(egui::Modifiers::COMMAND, egui::Key::A)
                            })
                        {
                            let len = self.st.rename_text.chars().count();
                            edit.state.cursor.set_char_range(Some(egui::text_selection::CCursorRange::two(
                                egui::text::CCursor::new(0),
                                egui::text::CCursor::new(len),
                            )));
                            edit.state.clone().store(ui.ctx(), resp.id);
                        }
                        if !resp.has_focus()
                            && !ui.ctx().data(|d| d.get_temp::<bool>(Id::new("rename-focused")).unwrap_or(false))
                        {
                            resp.request_focus();
                            ui.ctx().data_mut(|d| d.insert_temp(Id::new("rename-focused"), true));
                            let len = self.st.rename_text.chars().count();
                            edit.state.cursor.set_char_range(Some(egui::text_selection::CCursorRange::two(
                                egui::text::CCursor::new(0),
                                egui::text::CCursor::new(len),
                            )));
                            edit.state.store(ui.ctx(), resp.id);
                        }
                        ui.add_space(theme::space::XS);
                        ui.label(egui::RichText::new("扩展名保持不变（重复输入扩展名会自动去掉）；不支持 \\ / : * ? \" < > | 等字符").font(theme::font_caption()).color(pal.muted));
                        ui.add_space(theme::space::L);
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if widgets::Button::new("确定")
                                .variant(widgets::ButtonVariant::Primary)
                                .show(ui, Id::new("rename-ok"))
                                .clicked()
                            {
                                confirm = true;
                            }
                            if widgets::Button::new("取消")
                                .variant(widgets::ButtonVariant::Secondary)
                                .show(ui, Id::new("rename-cancel"))
                                .clicked()
                            {
                                cancel = true;
                            }
                        });
                    });
            });
        if modal_resp.backdrop_response.clicked() {
            cancel = true;
        }
        if cancel {
            ctx.memory_mut(|m| m.stop_text_input());
            ctx.data_mut(|d| d.remove_temp::<bool>(Id::new("rename-focused")));
            self.st.rename_target = None;
        } else if confirm {
            ctx.data_mut(|d| d.remove_temp::<bool>(Id::new("rename-focused")));
            self.st.confirm_rename();
        }
    }

    pub(super) fn draw_rotate_save_window(&mut self, ctx: &egui::Context) {
        if !self.st.rotate_save_confirm {
            return;
        }
        let pal = theme::active_palette();
        let mut confirm = false;
        let mut cancel = false;
        let fname = self
            .st
            .current_path()
            .and_then(|p| p.file_name())
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_default();
        let modal_resp = egui::Modal::new(Id::new("rotate-save-modal"))
            .area(egui::Modal::default_area(Id::new("rotate-save-modal")).fade_in(false))
            .backdrop_color(pal.scrim.gamma_multiply(0.5))
            .frame(Frame::new())
            .show(ctx, |ui| {
                Frame::new()
                    .fill(pal.surface)
                    .stroke(Stroke::new(1.0, pal.border_strong))
                    .corner_radius(RADIUS_PANEL)
                    .inner_margin(Margin::symmetric(theme::space::XL as i8, theme::space::L as i8))
                    .show(ui, |ui| {
                        ui.set_width(380.0);
                        ui.label(egui::RichText::new("把旋转结果保存到原文件？").font(theme::font_title()).color(pal.ink));
                        ui.add_space(theme::space::M);
                        ui.label(egui::RichText::new(format!("文件：{fname}")).font(theme::font_body()).color(pal.ink_soft));
                        ui.add_space(theme::space::S);
                        ui.label(egui::RichText::new("将覆盖磁盘上的原文件（按原始像素尺寸保存）。JPG 格式重新编码质量为 98%，建议重要原片先导出副本。").font(theme::font_caption()).color(pal.muted));
                        ui.add_space(theme::space::L);
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if widgets::Button::new("确认覆盖保存")
                                .variant(widgets::ButtonVariant::Primary)
                                .show(ui, Id::new("rotate-save-ok"))
                                .clicked()
                            {
                                confirm = true;
                            }
                            if widgets::Button::new("取消")
                                .variant(widgets::ButtonVariant::Secondary)
                                .show(ui, Id::new("rotate-save-cancel"))
                                .clicked()
                            {
                                cancel = true;
                            }
                        });
                    });
            });
        if modal_resp.backdrop_response.clicked() {
            cancel = true;
        }
        if cancel {
            self.st.rotate_save_confirm = false;
        } else if confirm {
            self.st.confirm_rotate_save();
        }
    }

    pub(super) fn draw_confirm_delete_window(&mut self, ctx: &egui::Context) {
        if self.st.pending_delete_paths.is_empty() {
            return;
        }
        let pal = theme::active_palette();
        let paths = self.st.pending_delete_paths.clone();
        let total = paths.len();
        let has_temp = paths.iter().any(|p| crate::platform::is_app_temp_image(p));
        let mut confirm = false;
        let mut cancel = false;
        let mut cancel_focused = false;
        let modal_resp = egui::Modal::new(Id::new("confirm-delete-modal"))
            .area(egui::Modal::default_area(Id::new("confirm-delete-modal")).fade_in(false))
            .backdrop_color(pal.scrim.gamma_multiply(0.5))
            .frame(Frame::new())
            .show(ctx, |ui| {
                Frame::new()
                    .fill(pal.surface)
                    .stroke(Stroke::new(1.0, pal.border_strong))
                    .corner_radius(RADIUS_PANEL)
                    .inner_margin(Margin::symmetric(theme::space::XL as i8, theme::space::L as i8))
                    .show(ui, |ui| {
                        ui.set_width(420.0);
                        ui.label(egui::RichText::new("确认移入回收站？").font(theme::font_title()).color(pal.ink));
                        ui.add_space(theme::space::M);
                        ui.label(
                            egui::RichText::new(format!("即将删除 {total} 个文件："))
                                .font(theme::font_body())
                                .color(pal.ink_soft),
                        );
                        ui.add_space(theme::space::XS);
                        for p in paths.iter().take(5) {
                            let name = p.file_name().map(|s| s.to_string_lossy().to_string()).unwrap_or_else(|| p.to_string_lossy().to_string());
                            ui.label(
                                egui::RichText::new(format!("• {name}"))
                                    .font(theme::font_body())
                                    .color(pal.ink),
                            );
                        }
                        if total > 5 {
                            ui.label(
                                egui::RichText::new(format!("… 等共 {total} 个文件"))
                                    .font(theme::font_caption())
                                    .color(pal.muted),
                            );
                        }
                        if has_temp {
                            ui.add_space(theme::space::S);
                            ui.label(
                                egui::RichText::new("注意：包含粘贴临时文件，临时文件将从磁盘永久删除，无法进入回收站。")
                                    .font(theme::font_caption())
                                    .color(pal.danger),
                            );
                        }
                        ui.add_space(theme::space::M);
                        ui.label(
                            egui::RichText::new("删除后可在系统回收站还原，也可在 KakaView 中按 Ctrl+Z 撤销")
                                .font(theme::font_caption())
                                .color(pal.muted),
                        );
                        ui.add_space(theme::space::L);
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if widgets::Button::new("移入回收站")
                                .variant(widgets::ButtonVariant::Danger)
                                .show(ui, Id::new("confirm-delete-ok"))
                                .clicked()
                            {
                                confirm = true;
                            }
                            let cancel_resp = widgets::Button::new("取消")
                                .variant(widgets::ButtonVariant::Secondary)
                                .show(ui, Id::new("confirm-delete-cancel"));
                            cancel_focused = cancel_resp.has_focus();
                            if cancel_resp.clicked() {
                                cancel = true;
                            }
                        });
                    });
            });
        if modal_resp.backdrop_response.clicked() {
            cancel = true;
        }
        let enter_pressed = ctx.input(|i| {
            i.events.iter().any(|e| {
                matches!(
                    e,
                    egui::Event::Key {
                        key: egui::Key::Enter,
                        pressed: true,
                        repeat: false,
                        ..
                    }
                ) && !i.modifiers.shift
            })
        }) && ctx
            .memory(|m| m.focused())
            .is_none_or(|id| id != Id::new("confirm-delete-ok"));
        if cancel {
            self.st.cancel_pending_delete();
        } else if confirm || (enter_pressed && !cancel_focused) {
            self.st.confirm_pending_delete();
        }
    }

    pub(super) fn draw_pdf_password_window(&mut self, ctx: &egui::Context) {
        if self.st.pdf_password_target.is_none() {
            return;
        }
        let pal = theme::active_palette();
        let mut submit = false;
        let mut cancel = false;
        let fname = self
            .st
            .pdf_password_target
            .as_ref()
            .and_then(|p| p.file_name())
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_default();
        let modal_resp = egui::Modal::new(Id::new("pdf-password-modal"))
            .area(egui::Modal::default_area(Id::new("pdf-password-modal")).fade_in(false))
            .backdrop_color(pal.scrim.gamma_multiply(0.5))
            .frame(Frame::new())
            .show(ctx, |ui| {
                Frame::new()
                    .fill(pal.surface)
                    .stroke(Stroke::new(1.0, pal.border_strong))
                    .corner_radius(RADIUS_PANEL)
                    .inner_margin(Margin::symmetric(theme::space::XL as i8, theme::space::L as i8))
                    .show(ui, |ui| {
                        ui.set_width(360.0);
                        ui.label(egui::RichText::new("此 PDF 已加密").font(theme::font_title()).color(pal.ink));
                        ui.add_space(theme::space::S);
                        ui.label(egui::RichText::new(fname).font(theme::font_caption()).color(pal.muted));
                        if self.st.pdf_password_wrong {
                            ui.add_space(theme::space::S);
                            ui.label(egui::RichText::new("密码不正确，请重新输入").font(theme::font_caption()).color(theme::DANGER));
                        }
                        ui.add_space(theme::space::M);
                        let resp = ui.add(
                            egui::TextEdit::singleline(&mut self.st.pdf_password_input)
                                .password(true)
                                .hint_text("输入打开密码")
                                .desired_width(f32::INFINITY),
                        );
                        if ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                            submit = true;
                        }
                        if !ui.ctx().data(|d| d.get_temp::<bool>(Id::new("pdf-pw-focused")).unwrap_or(false)) {
                            resp.request_focus();
                            ui.ctx().data_mut(|d| d.insert_temp(Id::new("pdf-pw-focused"), true));
                        }
                        ui.add_space(theme::space::L);
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if widgets::Button::new("解锁打开")
                                .variant(widgets::ButtonVariant::Primary)
                                .show(ui, Id::new("pdf-pw-ok"))
                                .clicked()
                            {
                                submit = true;
                            }
                            if widgets::Button::new("取消")
                                .variant(widgets::ButtonVariant::Secondary)
                                .show(ui, Id::new("pdf-pw-cancel"))
                                .clicked()
                            {
                                cancel = true;
                            }
                        });
                    });
            });
        if modal_resp.backdrop_response.clicked() {
            cancel = true;
        }
        if cancel {
            ctx.data_mut(|d| d.remove_temp::<bool>(Id::new("pdf-pw-focused")));
            ctx.memory_mut(|m| m.stop_text_input());
            self.st.cancel_pdf_password();
        } else if submit {
            self.st.submit_pdf_password();
        }
    }

    pub(super) fn draw_assoc_window(&mut self, ctx: &egui::Context) {
        #[derive(Clone, Default)]
        struct GroupRowState {
            default_app: Option<String>,
            open_with_count: usize,
        }
        #[derive(Clone, Default)]
        struct AssocModalCache {
            queried_at: f64,
            rows: Vec<GroupRowState>,
            default_count: usize,
            context_menu_reg: bool,
        }

        let cache_id = Id::new("assoc-modal-group-cache");
        let anim_id = Id::new("assoc-modal-anim");
        let shown_id = Id::new("assoc-modal-shown");
        if !self.assoc_open {
            ctx.data_mut(|d| {
                d.remove_temp::<bool>(shown_id);
                d.remove_temp::<std::sync::Arc<AssocModalCache>>(cache_id);
            });
            return;
        }

        let now_s = ctx.input(|i| i.time);
        let stale = ctx
            .data(|d| d.get_temp::<std::sync::Arc<AssocModalCache>>(cache_id))
            .is_none_or(|c| now_s - c.queried_at > 2.0);
        if stale {
            let mut rows = Vec::with_capacity(assoc::FORMAT_GROUPS.len());
            for group in assoc::FORMAT_GROUPS {
                let open_with_count = group
                    .exts
                    .iter()
                    .filter(|ext| assoc::is_format_open_with_registered(ext))
                    .count();
                rows.push(GroupRowState {
                    default_app: assoc::current_default_app_name(group.exts[0]),
                    open_with_count,
                });
            }
            let default_count = assoc::ALL_EXTS
                .iter()
                .filter(|ext| assoc::is_kakaview_default(ext))
                .count();
            ctx.data_mut(|d| {
                d.insert_temp(
                    cache_id,
                    std::sync::Arc::new(AssocModalCache {
                        queried_at: now_s,
                        rows,
                        default_count,
                        context_menu_reg: assoc::is_context_menu_registered(),
                    }),
                );
            });
        }
        let cache = ctx
            .data(|d| d.get_temp::<std::sync::Arc<AssocModalCache>>(cache_id))
            .unwrap_or_else(|| std::sync::Arc::new(AssocModalCache::default()));
        ctx.request_repaint_after(Duration::from_millis(500));

        if !ctx.data_mut(|d| d.get_temp::<bool>(shown_id).unwrap_or(false)) {
            let _ = theme::anim_value(ctx, anim_id, 0.0, theme::Motion::Base);
            ctx.data_mut(|d| d.insert_temp(shown_id, true));
        }
        let t = theme::anim_value(ctx, anim_id, 1.0, theme::Motion::Base);
        let pal = theme::active_palette();
        let screen = ctx.content_rect();
        let width = 580.0f32.min((screen.width() - 2.0 * theme::space::XL).max(300.0));
        let body_max = (screen.height()
            - 2.0 * theme::space::XL
            - 2.0 * theme::space::L
            - 60.0
            - 2.0 * theme::space::M
            - 28.0)
            .max(theme::space::XL * 4.0);
        let mut close_clicked = false;
        let mut invalidate_cache = false;

        let scale = 0.98 + 0.02 * t;
        let xform = egui::emath::TSTransform::new(screen.center().to_vec2() * (1.0 - scale), scale);
        egui::Modal::new(Id::new("assoc-modal"))
            .backdrop_color(pal.scrim.gamma_multiply(t))
            .frame(Frame::new())
            .area(egui::Modal::default_area(Id::new("assoc-modal")).fade_in(false))
            .show(ctx, |ui| {
                let mut content = |ui: &mut Ui| {
                    Frame::new()
                        .fill(pal.surface.gamma_multiply(t))
                        .stroke(Stroke::new(1.0, pal.border_strong.gamma_multiply(t)))
                        .corner_radius(RADIUS_PANEL)
                        .inner_margin(Margin::symmetric(
                            theme::space::XL as i8,
                            theme::space::L as i8,
                        ))
                        .shadow(egui::Shadow {
                            color: pal.shadow_dialog.color.gamma_multiply(t),
                            ..pal.shadow_dialog
                        })
                        .show(ui, |ui| {
                            ui.set_opacity(t);
                            ui.set_width(width);

                            let in_app_count = assoc::enabled_format_exts(&self.st.config).len();
                            let total = assoc::ALL_EXTS.len();
                            ui.horizontal(|ui| {
                                if let Some(tex) = &self.brand_tex {
                                    let (r, _) =
                                        ui.allocate_exact_size(vec2(40.0, 40.0), Sense::hover());
                                    ui.painter().image(
                                        tex.id(),
                                        r,
                                        Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)),
                                        Color32::WHITE,
                                    );
                                }
                                ui.add_space(theme::space::XS);
                                ui.vertical(|ui| {
                                    ui.label(
                                        egui::RichText::new("文件关联与打开方式")
                                            .font(theme::font_title())
                                            .color(pal.ink),
                                    );
                                    ui.label(
                                        egui::RichText::new(format!(
                                            "本软件内 {in_app_count}/{total} 种 · 系统默认 KakaView {} 种",
                                            cache.default_count
                                        ))
                                        .font(theme::font_body())
                                        .color(pal.muted),
                                    );
                                });
                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    if icon_button(
                                        ui,
                                        Id::new("assoc-close-x"),
                                        Icon::Close,
                                        vec2(theme::size::HIT_MIN, theme::size::HIT_MIN),
                                        theme::size::ICON_SM,
                                        Color32::TRANSPARENT,
                                        pal.muted,
                                        "关闭",
                                        "",
                                    )
                                    .clicked()
                                    {
                                        close_clicked = true;
                                    }
                                });
                            });

                            ui.add_space(theme::space::M);
                            egui::ScrollArea::vertical()
                                .max_height(body_max)
                                .show(ui, |ui| {
                                    ui.add(
                                        egui::Label::new(
                                            egui::RichText::new(
                                                "本软件内：浏览文件夹是否加载该格式（取消后若它仍是 KakaView 默认打开，会自动交还给其他软件）。\n右键打开方式：右键「打开方式」里是否出现 KakaView。选择软件…：临时选一款软件打开。",
                                            )
                                            .font(theme::font_body())
                                            .color(pal.ink_soft),
                                        )
                                        .wrap(),
                                    );
                                    ui.add_space(theme::space::S);

                                    ui.horizontal_wrapped(|ui| {
                                        ui.spacing_mut().item_spacing =
                                            vec2(theme::space::S, theme::space::S);
                                        if widgets::Button::new("设为默认看图器（系统设置）")
                                            .variant(widgets::ButtonVariant::Primary)
                                            .size(widgets::ButtonSize::Sm)
                                            .icon(Icon::Check)
                                            .show(ui, Id::new("assoc-set-default"))
                                            .on_hover_text("Windows 不允许软件直接改默认应用。点击后会把你勾了「本软件内」的格式加入候选，并打开系统「默认应用」设置页由你亲自确认。")
                                            .clicked()
                                        {
                                            match assoc::register_default_candidates_for_cfg(
                                                &self.st.config,
                                            ) {
                                                Ok(()) => {
                                                    if assoc::launch_system_default_settings()
                                                        .is_err()
                                                    {
                                                        self.st.toast_error("无法自动打开系统设置，请手动到「设置 → 应用 → 默认应用」选择 KakaView");
                                                    } else {
                                                        self.st.toast_accent("已加入候选，请在 Windows「默认应用」页面确认 KakaView");
                                                    }
                                                }
                                                Err(e) => {
                                                    self.st.toast_error(format!("写入文件关联失败：{e}"))
                                                }
                                            }
                                            invalidate_cache = true;
                                        }
                                        ui.add_enabled_ui(self.st.current_path().is_some(), |ui| {
                                            if widgets::Button::new("当前文件选软件打开…")
                                                .variant(widgets::ButtonVariant::Secondary)
                                                .icon(Icon::External)
                                                .size(widgets::ButtonSize::Sm)
                                                .show(ui, Id::new("assoc-open-current-other"))
                                                .clicked()
                                                && let Some(path) =
                                                    self.st.current_path().map(Path::to_path_buf)
                                            {
                                                if let Err(e) = platform::open_with_dialog(&path) {
                                                    self.st.toast_error(e);
                                                }
                                                invalidate_cache = true;
                                            }
                                        });
                                        let ctx_reg = cache.context_menu_reg;
                                        if widgets::Button::new(if ctx_reg {
                                            "右键「用 KakaView 查看」：已开启"
                                        } else {
                                            "右键「用 KakaView 查看」：未开启"
                                        })
                                        .variant(widgets::ButtonVariant::Ghost)
                                        .size(widgets::ButtonSize::Sm)
                                        .show(ui, Id::new("assoc-ctx-menu"))
                                        .clicked()
                                        {
                                            let r = if ctx_reg {
                                                assoc::unregister_context_menu()
                                            } else {
                                                assoc::register_context_menu()
                                            };
                                            match r {
                                                Ok(()) => {
                                                    self.st.config.auto_context_menu = !ctx_reg;
                                                    self.st.save_config_async();
                                                    self.st.toast("资源管理器右键菜单已更新");
                                                }
                                                Err(e) => self.st.toast_error(e),
                                            }
                                            invalidate_cache = true;
                                        }
                                    });

                                    ui.add_space(theme::space::S);
                                    ui.separator();
                                    ui.add_space(theme::space::XS);

                                    for (idx, group) in assoc::FORMAT_GROUPS.iter().enumerate() {
                                        let row_exts: &'static [&'static str] = group.exts;
                                        let cached_row = cache.rows.get(idx);
                                        let open_with_count =
                                            cached_row.map(|r| r.open_with_count).unwrap_or_else(
                                                || {
                                                    row_exts
                                                        .iter()
                                                        .filter(|ext| {
                                                            assoc::is_format_open_with_registered(
                                                                ext,
                                                            )
                                                        })
                                                        .count()
                                                },
                                            );
                                        let default_app = cached_row.and_then(|r| r.default_app.clone());
                                        let in_app_all = row_exts
                                            .iter()
                                            .all(|ext| self.st.config.is_format_enabled_in_app(ext));
                                        let open_with_all = open_with_count == row_exts.len();
                                        let (bg, border) = if in_app_all {
                                            (pal.chip_bg, pal.border)
                                        } else {
                                            (pal.surface_muted, pal.border)
                                        };
                                        Frame::new()
                                            .fill(bg)
                                            .stroke(Stroke::new(1.0, border))
                                            .corner_radius(RADIUS_CONTROL)
                                            .inner_margin(Margin::symmetric(8, 4))
                                            .show(ui, |ui| {
                                                ui.set_width(ui.available_width());
                                                ui.horizontal(|ui| {
                                                    ui.vertical(|ui| {
                                                        ui.label(
                                                            egui::RichText::new(group.label)
                                                                .font(theme::font_medium(
                                                                    theme::TYPE_LABEL,
                                                                ))
                                                                .color(pal.ink),
                                                        );
                                                        ui.label(
                                                            egui::RichText::new(format!(
                                                                "系统默认（.{}）：{}",
                                                                row_exts[0],
                                                                default_app
                                                                    .as_deref()
                                                                    .unwrap_or("未设置")
                                                            ))
                                                            .font(theme::font_caption())
                                                            .color(pal.muted),
                                                        );
                                                    });
                                                    ui.with_layout(
                                                        Layout::right_to_left(Align::Center),
                                                        |ui| {
                                                            if widgets::Button::new("选择软件…")
                                                                .variant(widgets::ButtonVariant::Ghost)
                                                                .size(widgets::ButtonSize::Sm)
                                                                .show(
                                                                    ui,
                                                                    Id::new("assoc-pick-app")
                                                                        .with(idx),
                                                                )
                                                                .on_hover_text("临时选择一款软件打开此格式的文件；系统默认应用请在上方「设为默认看图器」或 Windows 设置中修改")
                                                                .clicked()
                                                            {
                                                                let real_sample = self
                                                                    .st
                                                                    .all_files
                                                                    .iter()
                                                                    .chain(self.st.files.iter())
                                                                    .find(|p| {
                                                                        p.extension()
                                                                            .and_then(|e| e.to_str())
                                                                            .is_some_and(|e| {
                                                                                row_exts
                                                                                    .iter()
                                                                                    .any(|g| e.eq_ignore_ascii_case(g))
                                                                            })
                                                                    })
                                                                    .cloned();
                                                                let sample_dir = std::env::temp_dir()
                                                                    .join(
                                                                        "kakaview-openwith-samples",
                                                                    );
                                                                match assoc::sample_file_for_open_with(
                                                                    &sample_dir,
                                                                    row_exts[0],
                                                                    real_sample.as_deref(),
                                                                ) {
                                                                    Some(p) => {
                                                                        if let Err(e) =
                                                                            platform::open_with_dialog(
                                                                                &p,
                                                                            )
                                                                        {
                                                                            self.st.toast_error(e);
                                                                        }
                                                                        invalidate_cache = true;
                                                                    }
                                                                    None => self
                                                                        .st
                                                                        .toast_error("无法准备格式样本文件"),
                                                                }
                                                            }

                                                            let mut ow = open_with_all;
                                                            if widgets::checkbox(
                                                                ui,
                                                                &mut ow,
                                                                "右键打开方式",
                                                            ) {
                                                                if let Err(e) = assoc::set_formats_open_with(
                                                                    row_exts,
                                                                    ow,
                                                                ) {
                                                                    self.st.toast_error(e);
                                                                }
                                                                invalidate_cache = true;
                                                            }

                                                            let mut in_app = in_app_all;
                                                            if widgets::checkbox(
                                                                ui,
                                                                &mut in_app,
                                                                "本软件内",
                                                            ) {
                                                                for ext in row_exts {
                                                                    self.st
                                                                        .config
                                                                        .set_format_enabled_in_app(
                                                                            ext, in_app,
                                                                        );
                                                                }
                                                                if !in_app {
                                                                    let released = assoc::release_kakaview_defaults_for_disabled(
                                                                        &self.st.config,
                                                                    );
                                                                    if released > 0 {
                                                                        self.st.toast_accent(format!("已解除 {released} 种格式的 KakaView 默认关联，系统双击将回退其它软件"));
                                                                    }
                                                                }
                                                                self.st.save_config_async();
                                                                self.st.refresh_browse_view();
                                                                invalidate_cache = true;
                                                            }
                                                        },
                                                    );
                                                });
                                            });
                                        ui.add_space(theme::space::XS);
                                    }
                                });

                            ui.add_space(theme::space::M);
                            ui.horizontal(|ui| {
                                if widgets::Button::new("刷新状态")
                                    .variant(widgets::ButtonVariant::Secondary)
                                    .icon(Icon::Reset)
                                    .size(widgets::ButtonSize::Sm)
                                    .show(ui, Id::new("assoc-refresh"))
                                    .clicked()
                                {
                                    invalidate_cache = true;
                                }
                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    let label = if self.assoc_confirm_unreg {
                                        "再点一次确认移除全部关联"
                                    } else {
                                        "移除 KakaView 全部关联…"
                                    };
                                    if widgets::Button::new(label)
                                        .variant(widgets::ButtonVariant::Danger)
                                        .size(widgets::ButtonSize::Sm)
                                        .show(ui, Id::new("assoc-uninstall"))
                                        .clicked()
                                    {
                                        if self.assoc_confirm_unreg {
                                            match assoc::unregister_all_association() {
                                                Ok(()) => {
                                                    self.st.config.auto_context_menu = false;
                                                    self.st.save_config_async();
                                                    self.st.toast("已移除 KakaView 写入的文件关联与右键菜单");
                                                }
                                                Err(e) => self.st.toast_error(e),
                                            }
                                            self.assoc_confirm_unreg = false;
                                        } else {
                                            self.assoc_confirm_unreg = true;
                                        }
                                        invalidate_cache = true;
                                    }
                                });
                            });
                        });
                };
                if t < 1.0 {
                    ui.with_visual_transform(xform, content);
                } else {
                    content(ui);
                }
            });
        if invalidate_cache {
            ctx.data_mut(|d| d.remove_temp::<std::sync::Arc<AssocModalCache>>(cache_id));
        }
        self.assoc_open = !close_clicked;
    }

    /// 检查更新 / 下载 / 安装弹窗。状态机在 `kakaview_core::updater::UpdateUi`。
    pub(super) fn draw_update_window(&mut self, ctx: &egui::Context) {
        use kakaview_core::updater::{CheckPhase, DownloadPhase};
        if !self.update.open {
            return;
        }
        let pal = theme::active_palette();
        let screen = ctx.content_rect();
        let width = 480.0f32.min((screen.width() - 2.0 * theme::space::XL).max(300.0));
        let current = env!("CARGO_PKG_VERSION");
        let mut close_clicked = false;
        let mut do_check = false;
        let mut do_download = false;
        let mut do_install = false;
        let mut do_reveal = false;

        egui::Modal::new(Id::new("update-modal"))
            .backdrop_color(pal.scrim.gamma_multiply(0.5))
            .frame(Frame::new())
            .area(egui::Modal::default_area(Id::new("update-modal")).fade_in(false))
            .show(ctx, |ui| {
                Frame::new()
                    .fill(pal.surface)
                    .stroke(Stroke::new(1.0, pal.border_strong))
                    .corner_radius(RADIUS_PANEL)
                    .inner_margin(Margin::symmetric(theme::space::XL as i8, theme::space::L as i8))
                    .shadow(pal.shadow_dialog)
                    .show(ui, |ui| {
                        ui.set_width(width);
                        ui.horizontal(|ui| {
                            ui.label(
                                egui::RichText::new("检查更新")
                                    .font(theme::font_title())
                                    .color(pal.ink),
                            );
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                if icon_button(
                                    ui,
                                    Id::new("update-close-x"),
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
                                    close_clicked = true;
                                }
                            });
                        });
                        ui.label(
                            egui::RichText::new(format!("当前版本：KakaView {current}"))
                                .font(theme::font_body())
                                .color(pal.muted),
                        );
                        ui.add_space(theme::space::M);

                        ui.horizontal(|ui| {
                            if widgets::Button::new(if self.update.busy() { "正在检查…" } else { "重新检查" })
                                .variant(widgets::ButtonVariant::Secondary)
                                .icon(Icon::Reset)
                                .size(widgets::ButtonSize::Sm)
                                .enabled(!self.update.busy())
                                .show(ui, Id::new("update-check"))
                                .clicked()
                            {
                                do_check = true;
                            }
                            if widgets::Button::new("前往 GitHub Releases")
                                .variant(widgets::ButtonVariant::Ghost)
                                .size(widgets::ButtonSize::Sm)
                                .show(ui, Id::new("update-open-releases"))
                                .clicked()
                            {
                                let url = format!("{}/releases/latest", kakaview_core::updater::DEFAULT_REPO_URL);
                                if let Err(err) = kakaview_core::platform::open_url(&url) {
                                    self.st.toast_error(format!("无法打开浏览器：{err}"));
                                }
                            }
                        });
                        ui.add_space(theme::space::M);
                        ui.separator();
                        ui.add_space(theme::space::S);

                        match &self.update.phase {
                            CheckPhase::Idle => {
                                ui.label(
                                    egui::RichText::new("点击「重新检查」从官方 GitHub Releases 获取最新版本。")
                                        .font(theme::font_body())
                                        .color(pal.ink_soft),
                                );
                            }
                            CheckPhase::Checking => {
                                ui.label(
                                    egui::RichText::new("正在连接更新服务器…")
                                        .font(theme::font_body())
                                        .color(pal.ink_soft),
                                );
                            }
                            CheckPhase::UpToDate(version) => {
                                ui.label(
                                    egui::RichText::new(format!("已是最新版本（{version}）。"))
                                        .font(theme::font_body())
                                        .color(pal.ink_soft),
                                );
                            }
                            CheckPhase::Failed(err) => {
                                ui.label(
                                    egui::RichText::new(format!("检查更新失败：{err}"))
                                        .font(theme::font_body())
                                        .color(pal.danger),
                                );
                            }
                            CheckPhase::Available(manifest) => {
                                ui.label(
                                    egui::RichText::new(format!("发现新版本 {}", manifest.version))
                                        .font(theme::font_title())
                                        .color(pal.ink),
                                );
                                if !manifest.notes.trim().is_empty() {
                                    ui.add_space(theme::space::XS);
                                    ui.label(
                                        egui::RichText::new(manifest.notes.trim())
                                            .font(theme::font_body())
                                            .color(pal.ink_soft),
                                    );
                                }
                                ui.add_space(theme::space::S);
                                match &self.update.download {
                                    DownloadPhase::Idle | DownloadPhase::Failed(_) => {
                                        if let DownloadPhase::Failed(err) = &self.update.download {
                                            ui.label(
                                                egui::RichText::new(format!("下载失败：{err}"))
                                                    .font(theme::font_body())
                                                    .color(pal.danger),
                                            );
                                            ui.add_space(theme::space::XS);
                                        }
                                        if widgets::Button::new("下载安装包")
                                            .variant(widgets::ButtonVariant::Primary)
                                            .icon(Icon::Download)
                                            .show(ui, Id::new("update-download"))
                                            .clicked()
                                        {
                                            do_download = true;
                                        }
                                    }
                                    DownloadPhase::Downloading { done, total } => {
                                        let total = (*total).max(1);
                                        let frac = (*done as f32 / total as f32).clamp(0.0, 1.0);
                                        ui.add(
                                            egui::ProgressBar::new(frac)
                                                .desired_width(width)
                                                .text(format!(
                                                    "{} / {}",
                                                    theme::format_bytes(*done),
                                                    theme::format_bytes(total)
                                                )),
                                        );
                                        ui.add_space(theme::space::XS);
                                        ui.label(
                                            egui::RichText::new("正在下载安装包，请保持网络连接…")
                                                .font(theme::font_body())
                                                .color(pal.muted),
                                        );
                                    }
                                    DownloadPhase::Done(path) => {
                                        ui.label(
                                            egui::RichText::new(format!(
                                                "安装包已下载并通过校验：{}",
                                                path.file_name()
                                                    .map(|n| n.to_string_lossy().to_string())
                                                    .unwrap_or_default()
                                            ))
                                            .font(theme::font_body())
                                            .color(pal.ink_soft),
                                        );
                                        ui.add_space(theme::space::S);
                                        ui.horizontal(|ui| {
                                            if widgets::Button::new("立即安装并重启")
                                                .variant(widgets::ButtonVariant::Primary)
                                                .icon(Icon::Download)
                                                .show(ui, Id::new("update-install"))
                                                .clicked()
                                            {
                                                do_install = true;
                                            }
                                            if widgets::Button::new("打开所在文件夹")
                                                .variant(widgets::ButtonVariant::Ghost)
                                                .icon(Icon::Folder)
                                                .show(ui, Id::new("update-reveal"))
                                                .clicked()
                                            {
                                                do_reveal = true;
                                            }
                                        });
                                        ui.add_space(theme::space::XS);
                                        ui.label(
                                            egui::RichText::new("安装程序会覆盖当前版本并保留个人设置，安装完成后会自动重新打开 KakaView（少数情况下可能请求管理员权限）。")
                                                .font(theme::font_caption())
                                                .color(pal.muted),
                                        );
                                    }
                                }
                            }
                        }
                        ui.add_space(theme::space::S);
                    });
            });

        if do_check {
            self.open_update_check();
        }
        if do_download && let CheckPhase::Available(manifest) = self.update.phase.clone() {
            let feed = kakaview_core::updater::configured_feed(&self.st.config.update_feed_url);
            self.update.start_download(feed, manifest);
        }
        if do_install && let DownloadPhase::Done(path) = self.update.download.clone() {
            match kakaview_core::updater::launch_installer(&path) {
                Ok(()) => {
                    self.update.open = false;
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
                Err(e) => {
                    self.update.download = DownloadPhase::Failed(e.clone());
                    self.st.toast_error(e);
                }
            }
        }
        if do_reveal && let DownloadPhase::Done(path) = &self.update.download {
            kakaview_core::platform::reveal_in_folder(path);
        }
        if close_clicked {
            self.update.open = false;
        }
    }}

fn style_export_drag_value(ui: &mut Ui, enabled: bool, add: impl FnOnce(&mut Ui)) {
    let pal = theme::active_palette();
    ui.scope(|ui| {
        let bg = if enabled { pal.surface_muted } else { Color32::TRANSPARENT };
        let fg = if enabled { pal.ink } else { pal.muted };
        ui.style_mut().visuals.widgets.inactive.bg_fill = bg;
        ui.style_mut().visuals.widgets.inactive.weak_bg_fill = bg;
        ui.style_mut().visuals.widgets.inactive.bg_stroke = Stroke::new(1.0, pal.border_strong);
        ui.style_mut().visuals.widgets.inactive.fg_stroke = Stroke::new(1.0, fg);
        ui.style_mut().visuals.widgets.hovered.bg_stroke = Stroke::new(1.0, pal.accent.gamma_multiply(0.5));
        ui.style_mut().visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0, pal.border_strong);
        ui.spacing_mut().button_padding = Vec2::new(10.0, 5.0);
        ui.add_enabled_ui(enabled, |ui| {
            add(ui);
        });
    });
}
