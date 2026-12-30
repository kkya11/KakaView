//! 内置 QA 自动化驱动：仅在设置环境变量 `KAKAVIEW_QA_DIR` 时启用，正常运行零开销。

use super::*;

pub(super) fn qa_dir() -> Option<PathBuf> {
    static DIR: std::sync::OnceLock<Option<PathBuf>> = std::sync::OnceLock::new();
    DIR.get_or_init(|| {
        std::env::var_os("KAKAVIEW_QA_DIR")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    })
    .clone()
}

fn qa_state_json(app: &KakaViewApp, ctx: &egui::Context, driver: &QaDriver) -> String {
    let ppp = ctx.pixels_per_point();
    let origin = app.st.canvas_origin(app.last_canvas_rect);
    let (lw, lh) = app
        .st
        .engine
        .logical_size()
        .filter(|(w, _)| *w > 0)
        .unwrap_or((app.st.meta.width, app.st.meta.height));
    let (store_rows, store_h, store_failed) = app.st.engine.debug_store_progress();
    let (tile_count, pending_count) = app.st.engine.debug_tile_counts();
    let (tpx, tpy, sphys) = app.st.engine.debug_draw_geom().unwrap_or((0.0, 0.0, 0.0));
    let menu_any_open = egui::Popup::is_any_open(ctx) || app.canvas_ctx_menu_open;
    let win_focused = ctx.input(|i| i.focused);
    let focus_info = ctx
        .memory(|m| m.focused())
        .map(|id| format!("{:?}", id))
        .unwrap_or_else(|| "none".to_string());
    let cur_file = app
        .st
        .current_path()
        .and_then(|p| p.file_name().map(|s| s.to_string_lossy().to_string()))
        .unwrap_or_default();
    let menu_dbg = {
        let focused_lbl = widgets::menu_nav_focused_entry(ctx)
            .map(|e| e.label)
            .unwrap_or_default();
        format!("focus_lbl={} root={:?}", focused_lbl.replace('"', "'"), widgets::menu_nav_root_parent(ctx))
    };
    format!(
        "{{\"ppp\":{:.6},\"zoom\":{:.8},\"fit_mode\":{},\"ox\":{:.4},\"oy\":{:.4},\"ox_target\":{:.4},\"oy_target\":{:.4},\"cx\":{:.4},\"cy\":{:.4},\"cw\":{:.4},\"ch\":{:.4},\"cminx\":{:.4},\"cminy\":{:.4},\"lw\":{},\"lh\":{},\"angle\":{:.4},\"clean\":{},\"show_help\":{},\"work\":{},\"store_rows\":{},\"store_h\":{},\"store_failed\":{},\"tiles\":{},\"pending\":{},\"tpx\":{:.3},\"tpy\":{:.3},\"sphys\":{:.5},\"t_ms\":{},\"win_focused\":{},\"menu_open\":{},\"focus\":\"{}\",\"file\":\"{}\",\"mdbg\":\"{}\",\"err\":\"{}\"}}",
        ppp,
        app.st.zoom,
        app.st.fit_mode,
        app.st.offset.x,
        app.st.offset.y,
        app.st.target_offset.x,
        app.st.target_offset.y,
        origin.x,
        origin.y,
        app.last_canvas_rect.width(),
        app.last_canvas_rect.height(),
        app.last_canvas_rect.min.x,
        app.last_canvas_rect.min.y,
        lw,
        lh,
        app.st.angle_deg,
        app.clean_mode,
        app.st.show_help,
        app.st.engine.has_work_in_progress(),
        store_rows,
        store_h,
        store_failed,
        tile_count,
        pending_count,
        tpx,
        tpy,
        sphys,
        driver.elapsed_ms(),
        win_focused,
        menu_any_open,
        focus_info.replace('"', "'"),
        cur_file.replace('"', "'"),
        menu_dbg.replace('"', "'"),
        app.st.error.as_deref().unwrap_or("").replace('"', "'"),
    )
}

enum QaStepState {
    Ready,
    HoldingKey(egui::Key, egui::Modifiers, Instant),
    Clicking {
        pos: Pos2,
        button: egui::PointerButton,
        pressed_at: Instant,
        released: bool,
        clicks_left: u32,
    },
    DraggingRelease(Pos2, Instant),
    Dragging {
        from: Pos2,
        to: Pos2,
        steps: u32,
        cur: u32,
        last_move: Instant,
    },
    WaitingShot(PathBuf, usize, Instant),
    WaitingUntil(Instant),
    WaitingIdle(Instant),
}

pub(super) struct QaDriver {
    active_batch: Option<(String, std::collections::VecDeque<String>, QaStepState)>,
    known_shots: Vec<PathBuf>,
    started: Instant,
}

impl QaDriver {
    pub(super) fn new() -> Self {
        Self {
            active_batch: None,
            known_shots: Vec::new(),
            started: Instant::now(),
        }
    }

    fn elapsed_ms(&self) -> u128 {
        self.started.elapsed().as_millis()
    }

    fn scan_files(&mut self) {
        let Some(dir) = qa_dir() else { return };
        let Ok(rd) = std::fs::read_dir(&dir) else { return };
        let mut batches: Vec<PathBuf> = rd
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.file_name()
                    .and_then(|s| s.to_str())
                    .is_some_and(|n| n.starts_with("batch_") && n.ends_with(".txt"))
            })
            .collect();
        batches.sort();
        for b in batches {
            let ack = b.with_extension("ack");
            if ack.exists() {
                continue;
            }
            let Ok(text) = std::fs::read_to_string(&b) else { continue };
            let lines: std::collections::VecDeque<String> = text
                .lines()
                .map(str::trim)
                .filter(|l| !l.is_empty() && !l.starts_with('#'))
                .map(str::to_string)
                .collect();
            self.active_batch = Some((b.to_string_lossy().into_owned(), lines, QaStepState::Ready));
            break;
        }
    }

    fn push_key(raw: &mut egui::RawInput, key: egui::Key, pressed: bool) {
        raw.events.push(egui::Event::Key {
            key,
            physical_key: Some(key),
            pressed,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        });
    }

    fn push_btn(raw: &mut egui::RawInput, pos: Pos2, button: egui::PointerButton, pressed: bool) {
        raw.events.push(egui::Event::PointerMoved(pos));
        raw.events.push(egui::Event::PointerButton {
            pos,
            button,
            pressed,
            modifiers: egui::Modifiers::NONE,
        });
    }


    pub(super) fn step(&mut self, app: &mut KakaViewApp, ctx: &egui::Context, raw: &mut egui::RawInput) {
        let now = Instant::now();
        if app.ui_frames_drawn == 0 {
            ctx.request_repaint();
            return;
        }
        if self.active_batch.is_none() {
            self.scan_files();
        }
        if self.active_batch.is_none() {
            return;
        }

        let (batch_name, lines, state) = self.active_batch.as_mut().unwrap();
        let mut advance_lines = false;
        let mut done_batch = false;

        loop {
            match state {
                QaStepState::Ready => {
                    let Some(line) = lines.pop_front() else {
                        done_batch = true;
                        break;
                    };
                    let parts: Vec<&str> = line.split_whitespace().collect();
                    match parts[0] {
                        "sleep" => {
                            let ms: u64 = parts.get(1).and_then(|v| v.parse().ok()).unwrap_or(100);
                            *state = QaStepState::WaitingUntil(now + Duration::from_millis(ms));
                        }
                        "wait_idle" => {
                            let ms: u64 = parts.get(1).and_then(|v| v.parse().ok()).unwrap_or(3000);
                            if !app.st.engine.has_pending_tile_work() || ms == 0 {
                                continue;
                            }
                            *state = QaStepState::WaitingIdle(now + Duration::from_millis(ms));
                        }
                        "clean" => {
                            app.clean_mode = parts.get(1).map(|s| *s == "1").unwrap_or(true);
                            app.st.toast = None;
                            continue;
                        }
                        "white_bg" => {
                            app.st.set_bg(CanvasBg::White);
                            continue;
                        }
                        "key" => {
                            let spec = parts.get(1).copied().unwrap_or("1");
                            let tokens: Vec<&str> = spec.split('+').collect();
                            let main_name = tokens.last().copied().unwrap_or("1");
                            let key = egui::Key::from_name(main_name).or_else(|| match main_name {
                                "+" => Some(egui::Key::Plus),
                                "=" => Some(egui::Key::Equals),
                                _ => None,
                            });
                            let Some(key) = key else {
                                *state = QaStepState::WaitingUntil(now + Duration::from_millis(30));
                                continue;
                            };
                            let mut modifiers = egui::Modifiers::NONE;
                            for m in &tokens[..tokens.len().saturating_sub(1)] {
                                match m.to_ascii_lowercase().as_str() {
                                    "ctrl" => modifiers.ctrl = true,
                                    "shift" => modifiers.shift = true,
                                    "alt" => modifiers.alt = true,
                                    _ => {}
                                }
                            }
                            raw.events.push(egui::Event::Key {
                                key,
                                physical_key: Some(key),
                                pressed: true,
                                repeat: false,
                                modifiers,
                            });
                            raw.modifiers = modifiers;
                            *state = QaStepState::HoldingKey(key, modifiers, now);
                        }
                        "text" => {
                            let s = line.strip_prefix("text ").unwrap_or("").to_string();
                            for ch in s.chars() {
                                raw.events.push(egui::Event::Text(ch.to_string()));
                            }
                            ctx.request_repaint();
                            *state = QaStepState::WaitingUntil(now + Duration::from_millis(60));
                        }
                        "key_shift" => {
                            let name = parts.get(1).copied().unwrap_or("H");
                            if let Some(key) = egui::Key::from_name(name) {
                                raw.events.push(egui::Event::Key {
                                    key,
                                    physical_key: Some(key),
                                    pressed: true,
                                    repeat: false,
                                    modifiers: egui::Modifiers::SHIFT,
                                });
                                raw.events.push(egui::Event::Key {
                                    key,
                                    physical_key: Some(key),
                                    pressed: false,
                                    repeat: false,
                                    modifiers: egui::Modifiers::SHIFT,
                                });
                            }
                            *state = QaStepState::WaitingUntil(now + Duration::from_millis(60));
                        }
                        "hover" => {
                            let x: f32 = parts.get(1).and_then(|v| v.parse().ok()).unwrap_or(100.0);
                            let y: f32 = parts.get(2).and_then(|v| v.parse().ok()).unwrap_or(100.0);
                            raw.events.push(egui::Event::PointerMoved(pos2(x, y)));
                            ctx.request_repaint();
                            *state = QaStepState::WaitingUntil(now + Duration::from_millis(30));
                        }
                        "resize" => {
                            let w: f32 = parts.get(1).and_then(|v| v.parse().ok()).unwrap_or(1280.0);
                            let h: f32 = parts.get(2).and_then(|v| v.parse().ok()).unwrap_or(800.0);
                            ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(vec2(w, h)));
                            *state = QaStepState::WaitingUntil(now + Duration::from_millis(350));
                        }
                        "click" | "rclick" | "mclick" => {
                            let x: f32 = parts.get(1).and_then(|v| v.parse().ok()).unwrap_or(400.0);
                            let y: f32 = parts.get(2).and_then(|v| v.parse().ok()).unwrap_or(300.0);
                            let button = match parts[0] {
                                "rclick" => egui::PointerButton::Secondary,
                                "mclick" => egui::PointerButton::Middle,
                                _ => egui::PointerButton::Primary,
                            };
                            Self::push_btn(raw, pos2(x, y), button, true);
                            *state = QaStepState::Clicking {
                                pos: pos2(x, y),
                                button,
                                pressed_at: now,
                                released: false,
                                clicks_left: 1,
                            };
                        }
                        "dblclick" => {
                            let x: f32 = parts.get(1).and_then(|v| v.parse().ok()).unwrap_or(400.0);
                            let y: f32 = parts.get(2).and_then(|v| v.parse().ok()).unwrap_or(300.0);
                            Self::push_btn(raw, pos2(x, y), egui::PointerButton::Primary, true);
                            *state = QaStepState::Clicking {
                                pos: pos2(x, y),
                                button: egui::PointerButton::Primary,
                                pressed_at: now,
                                released: false,
                                clicks_left: 2,
                            };
                        }
                        "drag" => {
                            let x0: f32 = parts.get(1).and_then(|v| v.parse().ok()).unwrap_or(400.0);
                            let y0: f32 = parts.get(2).and_then(|v| v.parse().ok()).unwrap_or(300.0);
                            let x1: f32 = parts.get(3).and_then(|v| v.parse().ok()).unwrap_or(500.0);
                            let y1: f32 = parts.get(4).and_then(|v| v.parse().ok()).unwrap_or(350.0);
                            let steps: u32 = parts.get(5).and_then(|v| v.parse().ok()).unwrap_or(4).max(1);
                            let from = pos2(x0, y0);
                            Self::push_btn(raw, from, egui::PointerButton::Primary, true);
                            *state = QaStepState::Dragging {
                                from,
                                to: pos2(x1, y1),
                                steps,
                                cur: 0,
                                last_move: now,
                            };
                        }
                        "shot" => {
                            let big_enough = ctx.input(|i| {
                                i.viewport()
                                    .inner_rect
                                    .map(|r| r.width() >= 16.0 && r.height() >= 16.0)
                                    .unwrap_or(true)
                            });
                            if !big_enough {
                                continue;
                            }
                            let name = parts.get(1).copied().unwrap_or("shot");
                            let dir = qa_dir().unwrap_or_else(|| PathBuf::from("."));
                            let path = dir.join(format!("{name}.kvrgba"));
                            let _ = std::fs::remove_file(&path);
                            ctx.send_viewport_cmd(egui::ViewportCommand::Screenshot(egui::UserData::default()));
                            self.known_shots.push(path.clone());
                            *state = QaStepState::WaitingShot(path, 0, now);
                        }
                        "export_modal" => {
                            let fmt = parts.get(1).copied().unwrap_or("png");
                            if let Some(path) = app.st.current_path().map(Path::to_path_buf) {
                                let format = if fmt == "jpg" {
                                    kakaview_core::file_ops::ExportFormat::Jpeg {
                                        quality: app.st.png_export_jpeg_quality,
                                    }
                                } else {
                                    kakaview_core::file_ops::ExportFormat::Png
                                };
                                let ext = if fmt == "jpg" { "jpg" } else { "png" };
                                let target = qa_dir()
                                    .unwrap_or_else(|| PathBuf::from("."))
                                    .join(format!("qa_export_preview.{ext}"));
                                let page = app.st.page;
                                let layer = app.st.selected_layer;
                                let layer_set = app.st.psd_overlay_layers.clone();
                                let kind = app
                                    .st
                                    .kind
                                    .unwrap_or_else(|| kakaview_core::decode::detect_kind(&path));
                                let angle = ((app.st.target_angle_deg.round() as i32) % 360 + 360) % 360;
                                let fh = app.st.flip_h;
                                let fv = app.st.flip_v;
                                use kakaview_core::decode::FileKind;
                                let decoded: Result<image::RgbaImage, String> = if kind == FileKind::Raster {
                                    let mut limits = image::Limits::default();
                                    limits.max_alloc = Some(2 * 1024 * 1024 * 1024);
                                    image::ImageReader::open(&path)
                                        .map_err(|e| format!("无法打开图片：{e}"))
                                        .and_then(|r| {
                                            r.with_guessed_format()
                                                .map_err(|e| format!("无法识别图片格式：{e}"))
                                        })
                                        .map(|mut r| {
                                            r.limits(limits);
                                            r
                                        })
                                        .and_then(|r| {
                                            image::DynamicImage::from_decoder(
                                                r.into_decoder().map_err(|e| format!("无法创建解码器：{e}"))?,
                                            )
                                            .map_err(|e| format!("图片解码失败：{e}"))
                                        })
                                        .map(|img| {
                                            kakaview_core::decode::apply_exif_orientation(
                                                img,
                                                kakaview_core::exif_meta::exif_orientation(&path),
                                            )
                                            .to_rgba8()
                                        })
                                } else if let Some(indices) = layer_set.filter(|v| !v.is_empty()) {
                                    kakaview_core::decode::decode_psd_layers_composite(
                                        &path, &indices, &|| true,
                                    )
                                    .map(|d| d.rgba.as_ref().clone())
                                } else if let Some(li) = layer.filter(|_| kind == FileKind::Psd) {
                                    kakaview_core::decode::decode_any(&path, page, true, Some(li))
                                        .map(|d| d.rgba.as_ref().clone())
                                } else {
                                    kakaview_core::decode::decode_uncapped(
                                        &path, page, kind, 0, &|| true,
                                    )
                                    .map(|d| d.rgba.as_ref().clone())
                                };
                                match decoded {
                                    Ok(mut rgba) => {
                                    if matches!(format, kakaview_core::file_ops::ExportFormat::Jpeg { .. }) {
                                        for p in rgba.pixels_mut() {
                                            let a = u32::from(p[3]);
                                            if a < 255 {
                                                for c in 0..3 {
                                                    p[c] = ((u32::from(p[c]) * a
                                                        + 255 * (255 - a)
                                                        + 127)
                                                        / 255)
                                                        as u8;
                                                }
                                                p[3] = 255;
                                            }
                                        }
                                    }
                                    for _ in 0..(angle / 90).clamp(0, 3) {
                                        rgba = image::imageops::rotate90(&rgba);
                                    }
                                    if fh {
                                        rgba = image::imageops::flip_horizontal(&rgba);
                                    }
                                    if fv {
                                        rgba = image::imageops::flip_vertical(&rgba);
                                    }
                                    let native_dims = kakaview_core::decode::native_source_dimensions(
                                        &path, page, kind,
                                    );
                                    app.st.png_export_format = format;
                                    app.st.png_export_size_mode = PngExportSizeMode::Original;
                                    app.st.png_export_native_dims = native_dims;
                                    app.st.png_export_target = Some(target);
                                    app.st.png_export_source = Some(rgba);
                                    }
                                    Err(e) => {
                                        app.st.toast_error(format!("导出预览准备失败：{e}"));
                                    }
                                }
                            }
                            continue;
                        }
                        "quit" => {
                            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                            continue;
                        }
                        _ => {}
                    }
                }
                QaStepState::WaitingIdle(until) => {
                    if !app.st.engine.has_pending_tile_work() || now >= *until {
                        *state = QaStepState::Ready;
                        continue;
                    }
                    ctx.request_repaint_after(Duration::from_millis(16));
                    break;
                }
                QaStepState::WaitingUntil(until) => {
                    if now >= *until {
                        *state = QaStepState::Ready;
                        advance_lines = true;
                    } else {
                        ctx.request_repaint_after(Duration::from_millis(10));
                        break;
                    }
                }
                QaStepState::HoldingKey(key, _mods, pressed_at) => {
                    if now.duration_since(*pressed_at) >= Duration::from_millis(25) {
                        Self::push_key(raw, *key, false);
                        raw.modifiers = egui::Modifiers::NONE;
                        *state = QaStepState::Ready;
                        continue;
                    } else {
                        ctx.request_repaint_after(Duration::from_millis(10));
                        break;
                    }
                }
                QaStepState::Clicking {
                    pos,
                    button,
                    pressed_at,
                    released,
                    clicks_left,
                } => {
                    if !*released {
                        if now.duration_since(*pressed_at) >= Duration::from_millis(30) {
                            Self::push_btn(raw, *pos, *button, false);
                            *released = true;
                            ctx.request_repaint_after(Duration::from_millis(10));
                            break;
                        } else {
                            ctx.request_repaint_after(Duration::from_millis(10));
                            break;
                        }
                    } else if now.duration_since(*pressed_at) >= Duration::from_millis(85) {
                        if *clicks_left > 1 {
                            *clicks_left -= 1;
                            Self::push_btn(raw, *pos, *button, true);
                            *pressed_at = now;
                            *released = false;
                            ctx.request_repaint_after(Duration::from_millis(10));
                            break;
                        } else {
                            *state = QaStepState::Ready;
                            continue;
                        }
                    } else {
                        ctx.request_repaint_after(Duration::from_millis(10));
                        break;
                    }
                }
                QaStepState::Dragging {
                    from,
                    to,
                    steps,
                    cur,
                    last_move,
                } => {
                    if now.duration_since(*last_move) < Duration::from_millis(24) {
                        ctx.request_repaint_after(Duration::from_millis(8));
                        break;
                    }
                    *last_move = now;
                    *cur += 1;
                    let t = (*cur as f32 / *steps as f32).min(1.0);
                    let p = pos2(from.x + (to.x - from.x) * t, from.y + (to.y - from.y) * t);
                    raw.events.push(egui::Event::PointerMoved(p));
                    if *cur >= *steps {
                        *state = QaStepState::DraggingRelease(p, now);
                    }
                    ctx.request_repaint_after(Duration::from_millis(10));
                    break;
                }
                QaStepState::DraggingRelease(p, at) => {
                    if now.duration_since(*at) >= Duration::from_millis(20) {
                        Self::push_btn(raw, *p, egui::PointerButton::Primary, false);
                        *state = QaStepState::WaitingUntil(now + Duration::from_millis(40));
                    }
                    ctx.request_repaint_after(Duration::from_millis(10));
                    break;
                }
                QaStepState::WaitingShot(path, frames, since) => {
                    let exists = path.exists() && path.with_extension("meta.json").exists();
                    if exists || since.elapsed() >= Duration::from_secs(3) {
                        let _ = frames;
                        *state = QaStepState::Ready;
                        continue;
                    } else {
                        *frames += 1;
                        ctx.request_repaint_after(Duration::from_millis(10));
                        break;
                    }
                }
            }
        }

        if advance_lines {
            ctx.request_repaint_after(Duration::from_millis(10));
        }
        if done_batch {
            let ack = PathBuf::from(&*batch_name).with_extension("ack");
            let content = qa_state_json(app, ctx, self);
            let tmp = ack.with_extension("tmp");
            if std::fs::write(&tmp, &content).is_ok() {
                let _ = std::fs::rename(&tmp, &ack);
            }
            self.active_batch = None;
        }
    }

    pub(super) fn on_screenshot(&mut self, image: &egui::ColorImage, app: &KakaViewApp, ctx: &egui::Context) {
        let pos = self
            .known_shots
            .iter()
            .position(|p| !p.exists());
        if let Some(i) = pos {
            let path = self.known_shots.remove(i);
            let mut buf = Vec::with_capacity(16 + image.pixels.len() * 4);
            buf.extend_from_slice(b"KVRGBA01");
            buf.extend_from_slice(&(image.size[0] as u32).to_le_bytes());
            buf.extend_from_slice(&(image.size[1] as u32).to_le_bytes());
            for px in &image.pixels {
                buf.extend_from_slice(&[px.r(), px.g(), px.b(), 255]);
            }
            let tmp = path.with_extension("tmp");
            if std::fs::write(&tmp, &buf).is_ok() {
                let _ = std::fs::rename(&tmp, &path);
            }
            let meta_path = path.with_extension("meta.json");
            let meta = format!("{{\"geom\":{}}}", qa_state_json(app, ctx, self));
            let mtmp = path.with_extension("meta.tmp");
            if std::fs::write(&mtmp, meta).is_ok() {
                let _ = std::fs::rename(&mtmp, meta_path);
            }
        }
    }
}
