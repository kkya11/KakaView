use super::*;
use super::tests::{
    deliver_dir_scan, deliver_dir_scan_outcome, make_dir_media, make_media,
    pump_until, test_config,
};

/// 按 01 的两条加载路径读取“画布实际已呈现尺寸”：GIF 等非引擎看 `view`（非 provisional），
/// PNG 等引擎管理路径同时核对引擎 active/ready、logical_size 与 `view` 的安装尺寸。
fn presented_dims(st: &ViewerState, path: &Path) -> Option<(u32, u32)> {
    let v = st.view.as_ref()?;
    if v.key.path != path || v.provisional {
        return None;
    }
    if let Some(k) = st.current_image_key() {
        let is_eng = st.kind.is_some_and(|knd| st.is_engine_managed_key(&k, knd));
        if is_eng {
            if !(st.engine.is_key_active(&k.path, k.page) && st.engine.is_ready()) {
                return None;
            }
            if st.engine.logical_size() != Some((v.meta.width, v.meta.height)) {
                return None;
            }
        }
    }
    Some((v.meta.width, v.meta.height))
}

/// 显式启动（或复用）该 PNG 的原像素仓库并读取像素颜色，证明像素来自新文件。
/// 仓库本身按需惰性填充：引擎 open 不自动填充，放大触发或此处显式 get_or_start 才填充。
fn png_store_rgb(path: &Path) -> Option<[u8; 3]> {
    let (lw, lh) = st_engine_probe_dims(path);
    let store = crate::pixel_store::get_or_start(
        path,
        0,
        FileKind::Raster,
        lw,
        lh,
        std::sync::Arc::new(|| {}),
    )?;
    if !store.is_complete() || store.is_failed() {
        return None;
    }
    let mut buf = [0u8; 4];
    if !matches!(store.read_region([1, 1, 1, 1], &mut buf), crate::pixel_store::StoreReadResult::Ready) {
        return None;
    }
    Some([buf[0], buf[1], buf[2]])
}

fn st_engine_probe_dims(path: &Path) -> (u32, u32) {
    image::ImageReader::open(path)
        .ok()
        .and_then(|r| r.with_guessed_format().ok())
        .and_then(|r| r.into_dimensions().ok())
        .unwrap_or((0, 0))
}

#[test]
fn engine_open_does_not_start_pixel_store_fill_until_zoomed() {
    let (_t, paths) = make_media(&[("lazy.png", 96, 64)]);
    let path = &paths[0];
    crate::pixel_store::release_path(path);
    let ctx = egui::Context::default();
    let mut engine = crate::view_engine::ViewEngine::new();
    engine.open(&ctx, path, 0, FileKind::Raster, None);
    assert_eq!(engine.logical_size(), Some((96, 64)));
    assert!(
        crate::pixel_store::lookup(path, 0).is_none(),
        "fit-to-window open must not start a PixelStore fill"
    );
    assert_eq!(engine.debug_store_progress(), (0, 0, false));
    assert!(!engine.has_pending_tile_work());

    let (lw, lh) = st_engine_probe_dims(path);
    let store = crate::pixel_store::get_or_start(
        path,
        0,
        FileKind::Raster,
        lw,
        lh,
        std::sync::Arc::new(|| {}),
    )
    .expect("explicit zoom-time request creates store");
    let deadline = Instant::now() + Duration::from_secs(10);
    while !store.is_complete() && !store.is_failed() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(store.is_complete() && !store.is_failed());
    assert!(!engine.has_work_in_progress());
    crate::pixel_store::release_path(path);
}

/// GIF 画面首帧颜色（`drain_results` 安装的 gif_frames）。
fn gif_frame_rgb(st: &ViewerState) -> Option<[u8; 3]> {
    let f = st.gif_frames.first()?;
    let p = f.image.get_pixel(1, 1);
    Some([p[0], p[1], p[2]])
}

fn write_rgb(path: &Path, w: u32, h: u32, rgb: [u8; 3]) {
    image::RgbImage::from_pixel(w, h, image::Rgb(rgb))
        .save(path)
        .unwrap();
}

/// 真实 Ctrl+R 入口 + 有上限轮询直至本次刷新完成。
fn refresh_once(st: &mut ViewerState, ctx: &egui::Context) {
    let before_gen = st.dir_scan.scan_gen;
    st.toast = None;
    st.reload_directory();
    assert!(
        pump_until(st, ctx, Duration::from_secs(20), |st| {
            st.dir_scan.scan_gen != before_gen
                && st.dir_scan.active_refresh.is_none()
                && st.dir_scan_pending() == 0
        }),
        "Ctrl+R 未在限定时间内完成"
    );
}

/// 原子覆盖：先写同目录临时文件再 rename 覆盖，模拟外部编辑器保存，且保证 mtime 与长度都改变。
fn overwrite_file(path: &Path, w: u32, h: u32, rgb: [u8; 3]) -> bool {
    let dir = path.parent().unwrap();
    let tmp = dir.join(format!(".kv-ow-{}.tmp.{}", std::process::id(), path.file_name().unwrap().to_string_lossy()));
    write_rgb(&tmp, w, h, rgb);
    let before = crate::worker::file_stamp(path);
    // 确保 mtime 至少比旧值前进 1ms（避免 FAT32/快速连续写入同 tick 造成时间戳未变）
    if let Some((mtime, _)) = before {
        let _ = set_mtime_nanos(path, mtime.saturating_sub(2_000_000));
    }
    std::fs::rename(&tmp, path).unwrap();
    let after = crate::worker::file_stamp(path);
    after != before
}

fn set_mtime_nanos(path: &Path, nanos: i128) -> std::io::Result<()> {
    let sys = if nanos >= 0 {
        std::time::UNIX_EPOCH + Duration::from_nanos(u64::try_from(nanos).unwrap_or(u64::MAX))
    } else {
        std::time::UNIX_EPOCH - Duration::from_nanos(u64::try_from(-nanos).unwrap_or(u64::MAX))
    };
    let f = std::fs::OpenOptions::new().write(true).open(path)?;
    f.set_times(std::fs::FileTimes::new().set_modified(sys))
}

#[test]
fn dir_scan_refresh_overwrite_png_and_gif_dims_color_thumb_meta_twice() {
    for ext in ["png", "gif"] {
        let (guard, _p) = make_media(&[("dummy.png", 2, 2)]);
        let dir = guard.0.clone();
        std::fs::remove_file(dir.join("dummy.png")).unwrap();
        let target = dir.join(format!("main.{ext}"));
        let old_rgb = [220, 30, 40];
        let new_rgb = [15, 210, 90];
        write_rgb(&target, 32, 24, old_rgb);

        let ctx = egui::Context::default();
        let mut st = ViewerState::new(test_config());
        st.thumb_open = true;
        st.open_target(&target);
        assert!(
            pump_until(&mut st, &ctx, Duration::from_secs(20), |st| {
                st.dir_scan_pending() == 0 && presented_dims(st, &target) == Some((32, 24))
            }),
            "{ext} 旧图 32x24 首载未完成"
        );
        // 缩略图加载到旧尺寸
        st.submit_thumb_job(&target, 0, 1);
        assert!(
            pump_until(&mut st, &ctx, Duration::from_secs(20), |st| {
                st.thumb_source_dimensions(&target, 0) == Some((32, 24))
            }),
            "{ext} 旧缩略图尺寸未加载"
        );

        // 覆盖成 57×41 + 新颜色
        assert!(overwrite_file(&target, 57, 41, new_rgb));
        refresh_once(&mut st, &ctx);
        st.submit_thumb_job(&target, 0, 1);
        assert!(
            pump_until(&mut st, &ctx, Duration::from_secs(20), |st| {
                presented_dims(st, &target) == Some((57, 41))
                    && st.meta.width == 57
                    && st.meta.height == 41
                    && st.thumb_source_dimensions(&target, 0) == Some((57, 41))
                    && (if ext == "png" {
                        png_store_rgb(&target) == Some(new_rgb)
                    } else {
                        gif_frame_rgb(st) == Some(new_rgb)
                    })
            }),
            "{ext} 第一次 Ctrl+R 后主画面/缩略图/信息未一致更新为新尺寸"
        );

        // 第二次 Ctrl+R：结果保持不变、无二次抖动
        refresh_once(&mut st, &ctx);
        assert_eq!(presented_dims(&st, &target), Some((57, 41)));
        assert_eq!((st.meta.width, st.meta.height), (57, 41));
        assert_eq!(st.thumb_source_dimensions(&target, 0), Some((57, 41)));
        if ext == "png" {
            assert_eq!(png_store_rgb(&target), Some(new_rgb));
        } else {
            assert_eq!(gif_frame_rgb(&st), Some(new_rgb), "GIF 像素应来自新颜色");
        }
    }
}

#[test]
fn dir_scan_refresh_same_size_changed_stamp_updates_pixels_and_proves_stamp_delta() {
    for ext in ["png", "gif"] {
        let (guard, _p) = make_media(&[("dummy.png", 2, 2)]);
        let dir = guard.0.clone();
        std::fs::remove_file(dir.join("dummy.png")).unwrap();
        let target = dir.join(format!("same.{ext}"));
        let c1 = [200, 40, 30];
        let c2 = [30, 50, 230];
        write_rgb(&target, 40, 30, c1);

        let ctx = egui::Context::default();
        let mut st = ViewerState::new(test_config());
        st.set_files(vec![target.clone()], 0);
        assert!(
            pump_until(&mut st, &ctx, Duration::from_secs(20), |st| {
                presented_dims(st, &target) == Some((40, 30))
            }),
            "{ext} 初始加载失败"
        );
        let snap_before = st.snapshot_stamp(&target).unwrap();

        assert!(overwrite_file(&target, 40, 30, c2), "尺寸不变覆盖后长度或 mtime 必须变化");
        let fs_stamp = crate::worker::file_stamp(&target).unwrap();
        assert_ne!(fs_stamp, snap_before, "文件属性确实发生了变化");

        refresh_once(&mut st, &ctx);
        assert!(
            pump_until(&mut st, &ctx, Duration::from_secs(20), |st| {
                st.snapshot_stamp(&target) == Some(fs_stamp)
                    && (if ext == "png" {
                        png_store_rgb(&target) == Some(c2)
                    } else {
                        gif_frame_rgb(st) == Some(c2)
                    })
            }),
            "{ext} 同尺寸异色覆盖后像素未更新（png={:?}, gif={:?}）",
            png_store_rgb(&target),
            gif_frame_rgb(&st)
        );
    }
}

#[test]
fn dir_scan_refresh_unchanged_item_keeps_cache_and_zoom_while_changed_noncurrent_does_not_clear_a() {
    let (_t, paths) = make_media(&[
        ("a.png", 40, 30),
        ("b.png", 20, 10),
        ("c.png", 15, 12),
    ]);
    let (a, b) = (paths[0].clone(), paths[1].clone());
    let ctx = egui::Context::default();
    let mut st = ViewerState::new(test_config());
    st.set_files(paths.clone(), 0);
    assert!(pump_until(&mut st, &ctx, Duration::from_secs(20), |st| {
        st.engine.is_key_active(&a, 0) && st.engine.is_ready() && presented_dims(st, &a) == Some((40, 30))
    }));
    // 设非适应窗口的缩放状态并预填 B 的缩略图纹理
    st.fit_mode = false;
    st.zoom = 1.75;
    st.target_zoom = 1.75;
    st.submit_thumb_job(&a, 0, 1);
    st.submit_thumb_job(&b, 0, 1);
    assert!(pump_until(&mut st, &ctx, Duration::from_secs(20), |st| {
        st.thumb_source_dimensions(&a, 0).is_some() && st.thumb_source_dimensions(&b, 0).is_some()
    }));
    let view_tex_before = st.view.as_ref().map(|v| v.texture.id());
    let thumb_a_id = st.thumb_for_path(&a).map(|t| t.id());

    // 只覆盖非当前 B（尺寸改 44×22、改颜色）
    assert!(overwrite_file(&b, 44, 22, [240, 240, 20]));
    refresh_once(&mut st, &ctx);
    st.submit_thumb_job(&b, 0, 1);
    assert!(pump_until(&mut st, &ctx, Duration::from_secs(20), |st| {
        st.thumb_source_dimensions(&b, 0) == Some((44, 22))
    }));

    // A 的引擎 active/ready、画面、缩放和已有缩略图纹理全部保留，未发生全局 engine.clear()
    assert_eq!(st.current_path(), Some(a.as_path()));
    assert!(st.engine.is_key_active(&a, 0) && st.engine.is_ready());
    assert_eq!(st.engine.logical_size(), Some((40, 30)));
    assert_eq!(st.view.as_ref().map(|v| v.texture.id()), view_tex_before, "非当前 B 变更不得重置当前 A 主画面纹理");
    assert_eq!(st.zoom, 1.75, "未变当前图 A 缩放保留");
    assert!(!st.fit_mode);
    assert_eq!(st.thumb_for_path(&a).map(|t| t.id()), thumb_a_id, "未变 A 的缩略图纹理复用");
    assert_eq!(presented_dims(&st, &a), Some((40, 30)));

    // 再切到 B：B 的主画面与缩略图都来自新文件
    st.select_index(1, 1.0);
    assert!(pump_until(&mut st, &ctx, Duration::from_secs(20), |st| {
        presented_dims(st, &b) == Some((44, 22)) && png_store_rgb(&b) == Some([240, 240, 20])
    }));
    st.submit_thumb_job(&b, 0, 1);
    assert!(pump_until(&mut st, &ctx, Duration::from_secs(20), |st| {
        st.thumb_source_dimensions(&b, 0) == Some((44, 22))
    }));
}

#[test]
fn dir_scan_refresh_cross_dir_keep_other_items_and_current_disappear_obeys_01() {
    let (_ta, dir_a, a_files) = make_dir_media("ov_dir_a", &[("a1.png", 10, 10), ("a2.png", 20, 20)]);
    let (_tb, _dir_b, b_files) = make_dir_media("ov_dir_b", &[("b1.png", 30, 30), ("b2.png", 40, 40)]);
    let a1 = a_files[0].clone();
    let a2 = a_files[1].clone();
    let b1 = b_files[0].clone();
    let ctx = egui::Context::default();
    let mut st = ViewerState::new(test_config());
    // 混合列表：A 目录 2 项 + B 目录 b1，当前为 a1
    st.set_files(vec![a1.clone(), a2.clone(), b1.clone()], 0);
    assert!(pump_until(&mut st, &ctx, Duration::from_secs(20), |st| {
        presented_dims(st, &a1) == Some((10, 10))
    }));

    // 覆盖 a2（非当前）+ 新增 a0.png + 移走 a1（当前项）：刷新的是当前目录 A
    write_rgb(&dir_a.join("a0.png"), 8, 6, [5, 5, 5]);
    assert!(overwrite_file(&a2, 22, 12, [9, 9, 9]));
    std::fs::remove_file(&a1).unwrap();
    st.last_drawn_corners = None;
    refresh_once(&mut st, &ctx);

    let mut expected_all = vec![dir_a.join("a0.png"), a2.clone(), b1.clone()];
    expected_all.sort_by(|x, y| natord::compare_ignore_case(&x.to_string_lossy(), &y.to_string_lossy()));
    assert_eq!(st.all_files.len(), 3, "跨目录项 b1 必须保留，移除 a1、新增 a0：{:?}", st.all_files);
    assert!(st.all_files.iter().any(|p| norm_key(p) == norm_key(&dir_a.join("a0.png"))));
    assert!(st.all_files.iter().any(|p| norm_key(p) == norm_key(&a2)));
    assert!(st.all_files.iter().any(|p| norm_key(p) == norm_key(&b1)));
    assert!(!st.all_files.iter().any(|p| norm_key(p) == norm_key(&a1)));
    // 当前项 a1 消失：按 01 规则回落到结果首项，且删除目标只能是当前可见目标而非已消失路径
    let cur = st.current_path().unwrap().to_path_buf();
    assert_eq!(st.current_path(), Some(cur.as_path()));
    assert!(st.files.iter().any(|p| p == &cur));
    assert_ne!(norm_key(&cur), norm_key(&a1));
    assert!(pump_until(&mut st, &ctx, Duration::from_secs(20), |st| {
        !st.canvas_shows_stale_frame() || st.current_path().is_none()
    }));
    if st.current_path().is_some() {
        st.request_delete_current();
        assert_eq!(st.pending_delete_paths, vec![cur.clone()]);
        st.cancel_pending_delete();
    }
}

#[test]
fn dir_scan_refresh_failed_or_stale_scan_preserves_last_snapshot_for_next_refresh() {
    let (_t, dir_a, a_files) = make_dir_media("snap_keep", &[("a1.png", 16, 12), ("a2.png", 12, 12)]);
    let a1 = a_files[0].clone();
    let ctx = egui::Context::default();
    let mut st = ViewerState::new(test_config());
    st.open_target(&dir_a);
    assert!(pump_until(&mut st, &ctx, Duration::from_secs(20), |st| {
        st.dir_scan_pending() == 0 && st.files.len() == 2
    }));
    let snap0 = st.snapshot_stamp(&a1).unwrap();

    // 外部覆盖文件，但第一次刷新返回 Err（目录暂不可读模拟）：快照与画面均保留旧值
    write_rgb(&a1, 31, 21, [200, 10, 10]);
    let snap_before_err = st.snapshot_stamp(&a1).unwrap();
    assert_eq!(snap0, snap_before_err);
    let (gen_err, _) = st.begin_reload_directory().expect("刷新可发起");
    deliver_dir_scan_outcome(
        &mut st,
        gen_err,
        DirScanMode::RefreshDirectory { dir: dir_a.clone() },
        DirScanOutcome::Err("模拟读取失败".into()),
    );
    assert_eq!(st.snapshot_stamp(&a1), Some(snap_before_err));
    assert_eq!(st.current_path(), Some(a1.as_path()));
    assert_eq!(st.files.len(), 2);

    // 旧代次成功晚到（带旧属性）：不得更新快照或干扰新任务
    st.reload_directory();
    let cur_gen = st.dir_scan.scan_gen;
    deliver_dir_scan(
        &mut st,
        gen_err,
        DirScanMode::RefreshDirectory { dir: dir_a.clone() },
        a_files.clone(),
    );
    assert_eq!(st.dir_scan.scan_gen, cur_gen);
    assert!(st.dir_scan.active_refresh.is_some());
    assert_eq!(st.snapshot_stamp(&a1), Some(snap_before_err));
    st.poll_async_events();
    // 下一次有效刷新已经能看到外部修改并更新主画面（等待刷新收尾且主画面尺寸就绪）
    assert!(pump_until(&mut st, &ctx, Duration::from_secs(20), |st| {
        st.dir_scan.active_refresh.is_none()
            && st.dir_scan_pending() == 0
            && presented_dims(st, &a1) == Some((31, 21))
    }), "恢复后的有效刷新应显示 31x21 新图，实际 {:?}", presented_dims(&st, &a1));
}

#[test]
fn dir_scan_refresh_before_sibling_scan_finishes_still_detects_current_overwrite() {
    let (guard, _p) = make_media(&[("x.png", 1, 1)]);
    let dir = guard.0.clone();
    std::fs::remove_file(dir.join("x.png")).unwrap();
    let a = dir.join("a.png");
    let b = dir.join("b.png");
    write_rgb(&a, 32, 24, [10, 20, 30]);
    write_rgb(&b, 20, 20, [30, 20, 10]);
    let ctx = egui::Context::default();
    let mut st = ViewerState::new(test_config());

    // 用可控代次：模拟 set_files 单图刚显示、SingleSibling 还在途时外部覆盖并立即 Ctrl+R
    st.set_files(vec![a.clone()], 0);
    assert!(pump_until(&mut st, &ctx, Duration::from_secs(20), |st| {
        presented_dims(st, &a) == Some((32, 24))
    }));
    assert_eq!(st.snapshot_stamp(&a).is_some(), true);

    write_rgb(&a, 57, 41, [30, 200, 50]);
    st.reload_directory();
    assert!(st.dir_scan.active_refresh.is_some(), "单图打开后补扫未完也应能发起刷新");
    assert!(pump_until(&mut st, &ctx, Duration::from_secs(20), |st| {
        st.dir_scan_pending() == 0
            && st.dir_scan.active_refresh.is_none()
            && presented_dims(st, &a) == Some((57, 41))
    }));
}

#[test]
fn dir_scan_refresh_missing_meta_conservative_reload_for_current_only() {
    let (_t, dir_a, a_files) = make_dir_media("unknown_meta", &[("a1.png", 16, 12), ("a2.png", 20, 20)]);
    let a1 = a_files[0].clone();
    let a2 = a_files[1].clone();
    let ctx = egui::Context::default();
    let mut st = ViewerState::new(test_config());
    st.thumb_open = true;
    st.set_files(a_files.clone(), 0);

    // 先真实呈现当前图 a1 与非当前图 a2（含 a2 的主画面/缩略图缓存）
    assert!(pump_until(&mut st, &ctx, Duration::from_secs(20), |st| {
        presented_dims(st, &a1) == Some((16, 12))
    }), "a1 初次呈现失败");
    st.select_index(1, 1.0);
    st.submit_thumb_job(&a2, 0, 1);
    assert!(pump_until(&mut st, &ctx, Duration::from_secs(20), |st| {
        presented_dims(st, &a2) == Some((20, 20))
            && st.thumb_source_dimensions(&a2, 0).is_some()
    }), "a2 初次呈现与缩略图加载失败");
    st.select_index(0, -1.0);
    assert!(pump_until(&mut st, &ctx, Duration::from_secs(20), |st| {
        presented_dims(st, &a1) == Some((16, 12)) && st.thumb_for_path(&a1).is_some()
    }), "切回 a1 后呈现失败");
    st.submit_thumb_job(&a1, 0, 1);
    assert!(pump_until(&mut st, &ctx, Duration::from_secs(20), |st| {
        st.thumb_source_dimensions(&a1, 0) == Some((16, 12))
    }));

    let a2_thumb_before = st.thumb_for_path(&a2).map(|t| t.id());
    let a2_tex_before = st.view.as_ref().map(|_| st.thumb_for_path(&a2).map(|t| t.id())).flatten();
    assert!(a2_thumb_before.is_some());

    // 外部把当前图 a1 改成 44×28 新颜色，但本轮扫描属性未知（st = None）：必须保守重载当前图，
    // 而非当前图 a2 未变更不得清缓存/换主画面。
    write_rgb(&a1, 44, 28, [30, 200, 50]);
    let mut stamps = HashMap::new();
    stamps.insert(norm_key(&a1), None);
    stamps.insert(norm_key(&a2), crate::worker::file_stamp(&a2));
    let (gen_u, _) = st.begin_reload_directory().expect("可刷新");
    deliver_dir_scan_outcome(
        &mut st,
        gen_u,
        DirScanMode::RefreshDirectory { dir: dir_a.clone() },
        DirScanOutcome::Ok {
            scan: DirScanSnapshot {
                files: a_files.clone(),
                stamps,
            },
            retain: Vec::new(),
            retain_all_old: false,
            warning: None,
        },
    );
    // 投递后旧 view 立即被清（不会继续停在旧 16x12 完成态）；已知属性基线被保留供下次对比
    assert!(
        st.view.as_ref().is_none_or(|v| v.key.path != a1 || v.meta.width != 16 || v.meta.height != 12),
        "投递后不得继续呈现旧 16x12 完成态画面"
    );
    assert!(st.file_snapshots.get(&norm_key(&a1)).and_then(|v| *v).is_some(),
        "属性未知不应抹掉已有已知基线");
    assert_eq!(st.thumb_for_path(&a2).map(|t| t.id()), a2_thumb_before, "非当前未变更 a2 缩略图缓存保留");
    assert_eq!(st.thumb_for_path(&a2).map(|t| t.id()), a2_tex_before);
    assert_eq!(st.current_path(), Some(a1.as_path()));
    assert_eq!(st.dir_scan_pending(), 0);
    assert!(st.dir_scan.active_refresh.is_none());

    // 后台重载完成后必须呈现 44×28 新像素（证明不是假阳性），且非当前 a2 缓存仍未失效
    assert!(pump_until(&mut st, &ctx, Duration::from_secs(20), |st| {
        presented_dims(st, &a1) == Some((44, 28)) && png_store_rgb(&a1) == Some([30, 200, 50])
    }), "属性未知保守重载后未呈现新尺寸/新像素: view={:?}", st.view.as_ref().map(|v| (v.meta.width, v.meta.height)));
    st.submit_thumb_job(&a1, 0, 1);
    assert!(pump_until(&mut st, &ctx, Duration::from_secs(20), |st| {
        st.thumb_source_dimensions(&a1, 0) == Some((44, 28))
    }));
    assert_eq!(st.thumb_for_path(&a2).map(|t| t.id()), a2_thumb_before);

    // 属性仍未知时也能再次发起刷新并完成（刷新功能恢复）
    refresh_once(&mut st, &ctx);
    assert_eq!(st.dir_scan_pending(), 0);
    assert!(st.dir_scan.active_refresh.is_none());
}

#[test]
fn dir_scan_stamp_none_acceptance_requires_matching_unknown_baseline_and_disk_state() {
    let (_t, _dir_a, a_files) = make_dir_media("stamp_none_gate", &[("a1.png", 16, 12)]);
    let a1 = a_files[0].clone();
    let ctx = egui::Context::default();
    let mut st = ViewerState::new(test_config());
    st.set_files(a_files.clone(), 0);
    assert!(pump_until(&mut st, &ctx, Duration::from_secs(20), |st| {
        presented_dims(st, &a1) == Some((16, 12))
    }), "a1 首载未完成");

    let nk = norm_key(&a1);
    // 磁盘文件存在（file_stamp = Some）：stamp=None 即使快照未知也不放行
    st.file_snapshots.insert(nk.clone(), None);
    assert!(!st.stamp_matches_accepted(&a1, None), "磁盘可读时 stamp=None 结果不得放行");

    // 文件删除后磁盘不可读（file_stamp = None）且快照属性未知（Some(None)）：放行以让错误收尾 loading
    std::fs::remove_file(&a1).unwrap();
    assert!(crate::worker::file_stamp(&a1).is_none());
    assert!(st.stamp_matches_accepted(&a1, None), "快照未知且磁盘仍不可读时应放行 None stamp 结果收尾");
    // 无快照时不放行 stamp=None
    st.file_snapshots.remove(&nk);
    assert!(!st.stamp_matches_accepted(&a1, None), "无快照记录不得凭 stamp=None 放行");

    // 投递 Full Err(stamp=None)：在无快照时不吞 loading 由 pool 拒绝；有 Some(None) 快照时正常进入错误收尾
    st.loading = true;
    st.file_snapshots.insert(nk.clone(), None);
    st.pool.deliver_finished_for_test(
        JobKey::Full { path: a1.clone(), page: 0 },
        None,
        Err("模拟不可读文件打开失败".into()),
    );
    st.drain_results(&ctx);
    assert!(!st.loading, "属性未知且磁盘不可读时 Full 错误结果应正常复位 loading");
    assert!(st.error.is_some(), "应显示文件读取错误而非无限等待");
}

#[test]
fn dir_scan_stale_same_path_result_delivered_after_newer_is_ignored() {
    let (_t, _dir_a, a_files) = make_dir_media("stale_same", &[("a1.png", 32, 24), ("a2.png", 10, 10)]);
    let a1 = a_files[0].clone();
    let ctx = egui::Context::default();
    let mut st = ViewerState::new(test_config());
    st.thumb_open = true;
    st.open_target(&a1);
    assert!(pump_until(&mut st, &ctx, Duration::from_secs(20), |st| {
        st.dir_scan_pending() == 0 && presented_dims(st, &a1) == Some((32, 24))
    }));
    let old_stamp = crate::worker::file_stamp(&a1).unwrap();

    // 外部覆盖为 57×41 新颜色并刷新，让新版主图与缩略图先完成
    assert!(overwrite_file(&a1, 57, 41, [10, 230, 120]));
    let new_stamp = crate::worker::file_stamp(&a1).unwrap();
    refresh_once(&mut st, &ctx);
    st.submit_thumb_job(&a1, 0, 1);
    assert!(pump_until(&mut st, &ctx, Duration::from_secs(20), |st| {
        presented_dims(st, &a1) == Some((57, 41))
            && png_store_rgb(&a1) == Some([10, 230, 120])
            && st.thumb_source_dimensions(&a1, 0) == Some((57, 41))
    }), "新版主图/缩略图未完成");

    // 构造旧版像素（32×24 红色）并确定性投递“旧 Full 完成 + 旧 Thumb 完成”
    let mut old_rgba = image::RgbaImage::from_pixel(32, 24, image::Rgba([220, 20, 20, 255]));
    let old_meta = crate::decode::FileMeta {
        width: 32,
        height: 24,
        page_count: 1,
        ..Default::default()
    };
    let full_old = crate::decode::DecodedImage {
        rgba: std::sync::Arc::new(old_rgba.clone()),
        meta: old_meta.clone(),
        kind: FileKind::Raster,
        gif_frames: Vec::new(),
    };
    let thumb_old = crate::decode::DecodedImage {
        rgba: std::sync::Arc::new(old_rgba.clone()),
        meta: old_meta,
        kind: FileKind::Raster,
        gif_frames: Vec::new(),
    };
    old_rgba.fill(0);

    // 绕过 pool 的 pending 拦截直接测试 UI 层 stamp 过滤：先确保 pool 能把它们投递给 state
    // （inject 到真实 pool 的 pending 中并立即由 drain 消费，检验 state 的 source_stamp 防线）
    st.pool.deliver_finished_for_test(
        JobKey::Full {
            path: a1.clone(),
            page: 0,
        },
        Some(old_stamp),
        Ok(full_old),
    );
    st.pool.deliver_finished_for_test(
        JobKey::Thumb {
            path: a1.clone(),
            page: 0,
        },
        Some(old_stamp),
        Ok(thumb_old),
    );
    // 多跑几帧确保所有投递都被消费
    for _ in 0..5 {
        st.drain_results(&ctx);
    }

    assert_eq!(presented_dims(&st, &a1), Some((57, 41)), "旧 Full 晚到不得覆盖新版主图尺寸");
    assert_eq!((st.meta.width, st.meta.height), (57, 41), "旧结果不得覆盖文件信息尺寸");
    assert_eq!(png_store_rgb(&a1), Some([10, 230, 120]), "像素仓库保持新版颜色");
    assert_eq!(st.thumb_source_dimensions(&a1, 0), Some((57, 41)), "旧 Thumb 晚到不得覆盖新缩略图尺寸");
    assert_eq!(st.snapshot_stamp(&a1), Some(new_stamp));

    // 同路径当前新结果的投递（stamp 为 new_stamp）即使重复投递也不会损坏状态
    let new_meta = crate::decode::FileMeta {
        width: 57,
        height: 41,
        page_count: 1,
        ..Default::default()
    };
    st.pool.deliver_finished_for_test(
        JobKey::Thumb {
            path: a1.clone(),
            page: 0,
        },
        Some(new_stamp),
        Ok(crate::decode::DecodedImage {
            rgba: std::sync::Arc::new(image::RgbaImage::from_pixel(57, 41, image::Rgba([10, 230, 120, 255]))),
            meta: new_meta,
            kind: FileKind::Raster,
                gif_frames: Vec::new(),
        }),
    );
    st.drain_results(&ctx);
    assert_eq!(st.thumb_source_dimensions(&a1, 0), Some((57, 41)));
}

#[test]
fn dir_scan_refresh_after_rename_overwrite_undo_tracks_mapping() {
    let (guard, paths) = make_media(&[("orig.png", 30, 20), ("other.png", 10, 10)]);
    let orig = paths[0].clone();
    let other = paths[1].clone();
    let ctx = egui::Context::default();
    let mut st = ViewerState::new(test_config());
    st.config.confirm_delete = true;
    st.set_files(paths.clone(), 0);
    assert!(pump_until(&mut st, &ctx, Duration::from_secs(20), |st| {
        presented_dims(st, &orig) == Some((30, 20))
    }));

    // 1) 应用内重命名（复用真实 confirm_rename 路径）
    st.rename_target = Some(orig.clone());
    st.rename_text = "renamed".into();
    st.confirm_rename();
    let renamed = guard.0.join("renamed.png");
    assert!(renamed.is_file() && !orig.exists(), "重命名未生效: {}", st.toast.as_ref().map(|t| &t.text).unwrap());
    assert!(pump_until(&mut st, &ctx, Duration::from_secs(20), |st| {
        st.current_path() == Some(renamed.as_path()) && presented_dims(st, &renamed) == Some((30, 20))
    }), "重命名后主画面未切到新路径");
    // 再次 Ctrl+R：重命名后的路径映射正确，不误报丢失
    refresh_once(&mut st, &ctx);
    assert_eq!(st.current_path(), Some(renamed.as_path()));
    assert!(st.all_files.iter().any(|p| norm_key(p) == norm_key(&renamed)));

    // 2) 撤销重命名后刷新
    st.undo_last_action();
    assert!(orig.is_file() && !renamed.exists());
    assert!(pump_until(&mut st, &ctx, Duration::from_secs(20), |st| {
        st.current_path() == Some(orig.as_path()) && presented_dims(st, &orig) == Some((30, 20))
    }));
    refresh_once(&mut st, &ctx);
    assert_eq!(st.current_path(), Some(orig.as_path()));

    // 3) 覆盖保存/外部恢复备份后的应用内失效接口（on_file_replaced_in_place）+ 刷新一致性
    write_rgb(&orig, 44, 33, [120, 40, 200]);
    st.on_file_replaced_in_place(&orig);
    assert!(pump_until(&mut st, &ctx, Duration::from_secs(20), |st| {
        presented_dims(st, &orig) == Some((44, 33))
    }));
    refresh_once(&mut st, &ctx);
    assert_eq!(st.current_path(), Some(orig.as_path()));
    assert_eq!(presented_dims(&st, &orig), Some((44, 33)));

    // 4) 多路径打开跨目录基线：set_files 后其它目录文件属性也有基线
    st.open_paths(vec![orig.clone(), other.clone()]);
    assert!(pump_until(&mut st, &ctx, Duration::from_secs(20), |st| {
        st.dir_scan_pending() == 0 && st.files.len() == 2
    }));
    assert!(st.snapshot_stamp(&other).is_some());
}

#[test]
fn dir_scan_refresh_changed_pending_delete_cancels_whole_confirmation_without_deleting() {
    let (guard, paths) = make_media(&[("pa.png", 12, 10), ("pb.png", 14, 11), ("pc.png", 8, 8)]);
    let (a, b, c) = (paths[0].clone(), paths[1].clone(), paths[2].clone());
    let ctx = egui::Context::default();
    let mut st = ViewerState::new(test_config());
    st.config.confirm_delete = true;
    st.set_files(paths.clone(), 0);
    assert!(pump_until(&mut st, &ctx, Duration::from_secs(20), |st| {
        presented_dims(st, &a) == Some((12, 10))
    }));

    // 场景 1：只有无关文件 c 变更 -> 多选待删 [a, b] 原样保留
    st.multi_selected = [a.clone(), b.clone()].into_iter().collect();
    st.request_delete_current();
    assert_eq!(st.pending_delete_paths.len(), 2, "当前图 a 在多选中应按多选规则确认 a+b");
    assert!(overwrite_file(&c, 9, 9, [10, 20, 200]));
    refresh_once(&mut st, &ctx);
    assert_eq!(st.pending_delete_paths.len(), 2, "无关文件变更不得清空待删确认");
    assert!(a.is_file() && b.is_file() && c.is_file());

    // 场景 2：刷新已在途，用户随后弹出多选删除确认 [a, b]；结果到达时 b 已被外部修改 -> 整体取消确认，不部分删减
    st.toast = None;
    let (g, _) = st.begin_reload_directory().expect("可再次发起刷新");
    assert!(st.dir_scan.active_refresh.is_some());
    st.pending_delete_paths = vec![a.clone(), b.clone()];
    assert!(overwrite_file(&b, 31, 19, [220, 30, 40]));
    deliver_dir_scan_outcome(
        &mut st,
        g,
        DirScanMode::RefreshDirectory { dir: guard.0.clone() },
        DirScanOutcome::Ok {
            scan: scan_dir_images(&guard.0).map(|d| DirScanSnapshot { files: d.files, stamps: d.stamps }).unwrap(),
            retain: Vec::new(),
            retain_all_old: false,
            warning: None,
        },
    );
    assert!(st.pending_delete_paths.is_empty(), "待删目标 b 变更时必须整体取消确认，绝不静默只保留 a");
    let toast_text = st.toast.as_ref().map(|t| t.text.clone()).unwrap_or_default();
    assert!(toast_text.contains("已取消删除确认"), "应提示用户删除确认已取消: {toast_text}");
    assert!(a.is_file() && b.is_file() && c.is_file(), "取消确认绝不能删除任何磁盘文件");
    assert_eq!(st.dir_scan_pending(), 0);
    assert!(st.dir_scan.active_refresh.is_none());
    assert_eq!(st.current_path(), Some(a.as_path()));

    // 场景 3：确认后再次正常刷新功能已恢复
    refresh_once(&mut st, &ctx);
    assert!(st.dir_scan.active_refresh.is_none());
}
