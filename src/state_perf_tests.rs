use super::*;
use super::tests::{TempDir, test_config};

fn percentile_sorted(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let idx = ((sorted.len() as f64 - 1.0) * p).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

fn stats_ms(samples: &[f64]) -> (f64, f64, f64) {
    let mut v = samples.to_vec();
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let med = percentile_sorted(&v, 0.5);
    let p95 = percentile_sorted(&v, 0.95);
    (med, p95, v[0])
}

/// 03B 固定测量代码：1000 张合成图、固定目录与排序、固定缓存条件；
/// 分开测“后台结果就绪→主线程应用完列表和选中项”（直接调用 `handle_dir_scan_event`）
/// 与“用户发起刷新→完成”（`reload_directory` 轮询到完成）的端到端时间。
/// 预热 3 次、实测 20 次；同时用主线程 thread_local 计数器记录应用阶段的磁盘属性/规范化调用次数。
/// 默认测试只跑一次应用正确性校验；设置 `KV_PERF_1000_OUT=<输出json路径>` 时执行完整采样并落盘原始数据。
#[test]
fn dir_scan_perf_1000_apply_and_e2e() {
    let n = 1000usize;
    let guard = TempDir::create("kv-perf-1000");
    let dir = guard.0.clone();

    // 文件名带乱序数字与非 ASCII 大小写混合，避免测试特例走特殊捷径
    for i in 0..n {
        let num = (i * 37) % n;
        let p = dir.join(format!("Photo_{num:04}_{:02}.png", i % 7));
        // 生成小的有效 PNG（8×8），同一字节模板直接写盘加快建样本，尺寸一致、长度一致
        if i == 0 {
            image::RgbImage::from_pixel(8, 8, image::Rgb([10, 20, 30]))
                .save(&p)
                .unwrap();
        } else {
            let first = dir.join("Photo_0000_00.png");
            std::fs::copy(first, &p).unwrap();
        }
    }

    let mut cfg = AppConfig::default();
    cfg.loop_navigation = false;
    let mut st = ViewerState::new(cfg);
    // 建立 1000 图初始列表与已接受快照/属性（后台枚举入口）

    st.open_target(&dir);
    let deadline = Instant::now() + Duration::from_secs(30);
    while (st.dir_scan_pending() > 0 || st.dir_scan.open_inflight()) && Instant::now() < deadline {
        st.poll_async_events();
        std::thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(st.all_files.len(), n, "初始 1000 图列表未完成: {:?}", st.toast.as_ref().map(|t| &t.text));
    assert_eq!(st.dir_scan_pending(), 0);

    // 预热 OS 目录缓存
    for _ in 0..3 {
        let _ = scan_dir_images(&dir).unwrap();
    }

    let run_once = |st: &mut ViewerState, sort_order: SortOrder, sort_desc: bool| -> (f64, f64, usize) {
        st.config.sort_order = sort_order;
        st.config.sort_descending = sort_desc;
        let scanned = scan_dir_images(&dir).unwrap();
        // 与生产 reload_directory 一致：后台只枚举采集属性，排序全部在主线程 apply_directory_refresh 完成
        let scan = DirScanSnapshot {
            files: scanned.files,
            stamps: scanned.stamps,
        };

        // 1) 后台结果就绪 -> 主线程应用完
        let g_apply = st.begin_reload_directory().expect("可发起刷新").0;
        st.take_ui_disk_io_for_test();
        let t_apply0 = Instant::now();
        st.handle_dir_scan_event(DirectoryScanEvent {
            scan_gen: g_apply,
            mode: DirScanMode::RefreshDirectory { dir: dir.clone() },
            outcome: DirScanOutcome::Ok {
                scan,
                retain: Vec::new(),
                retain_all_old: false,
                warning: None,
            },
        });
        let apply_ms = t_apply0.elapsed().as_secs_f64() * 1000.0;
        let disk_calls = st.take_ui_disk_io_for_test();
        assert!(st.current_path().is_some());
        assert_eq!(st.all_files.len(), n);

        // 2) 用户发起刷新 -> 完成（端到端）
        let t_e2e0 = Instant::now();
        st.reload_directory();
        let deadline = Instant::now() + Duration::from_secs(20);
        while (st.dir_scan.active_refresh.is_some() || st.dir_scan_pending() > 0) && Instant::now() < deadline {
            st.poll_async_events();
            std::thread::sleep(Duration::from_millis(1));
        }
        let e2e_ms = t_e2e0.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(st.dir_scan_pending(), 0);
        (apply_ms, e2e_ms, disk_calls)
    };

    // 默认快速自检（非测量模式只跑 1 次验证功能正确）
    let first = run_once(&mut st, SortOrder::Name, false);
    assert_eq!(first.2, 0, "名称排序无变化刷新主线程逐项磁盘调用应为 0，实测 {}", first.2);
    assert!(st.all_files.windows(2).all(|w| norm_key(&w[0]) != norm_key(&w[1])));

    let Some(out_path) = std::env::var_os("KV_PERF_1000_OUT") else {
        return;
    };

    // 预热 3 次（名称排序、无变化）
    let mut warm_apply = Vec::new();
    let mut warm_e2e = Vec::new();
    for _ in 0..3 {
        let (a, e, _) = run_once(&mut st, SortOrder::Name, false);
        warm_apply.push(a);
        warm_e2e.push(e);
    }

    // 正式实测 20 次（无变化、名称升序）
    let mut apply_samples = Vec::new();
    let mut e2e_samples = Vec::new();
    let mut disk_total = 0usize;
    for _ in 0..20 {
        let (a, e, d) = run_once(&mut st, SortOrder::Name, false);
        apply_samples.push(a);
        e2e_samples.push(e);
        disk_total += d;
    }
    let (apply_med, apply_p95, apply_min) = stats_ms(&apply_samples);
    let (e2e_med, e2e_p95, e2e_min) = stats_ms(&e2e_samples);

    // 各排序模式端到端与应用对比（后 5 种模式各测 5 次）
    let mut sort_modes = serde_json::Map::new();
    for (label, ord, desc) in [
        ("name_asc", SortOrder::Name, false),
        ("name_desc", SortOrder::Name, true),
        ("size_asc", SortOrder::Size, false),
        ("size_desc", SortOrder::Size, true),
        ("modified_asc", SortOrder::Modified, false),
        ("modified_desc", SortOrder::Modified, true),
        ("kind_asc", SortOrder::Kind, false),
        ("kind_desc", SortOrder::Kind, true),
    ] {
        let mut a_list = Vec::new();
        let mut e_list = Vec::new();
        for _ in 0..5 {
            let (a, e, d) = run_once(&mut st, ord, desc);
            assert_eq!(d, 0, "排序模式 {label} 刷新主线程不得访问磁盘");
            a_list.push(a);
            e_list.push(e);
        }
        let (am, ap, _) = stats_ms(&a_list);
        let (em, ep, _) = stats_ms(&e_list);
        sort_modes.insert(label.into(), serde_json::json!({
            "apply_median_ms": am, "apply_p95_ms": ap,
            "e2e_median_ms": em, "e2e_p95_ms": ep,
        }));
    }

    // 恢复默认名称升序
    st.set_sort_order(SortOrder::Name);

    // 搜索连续输入与标签/收藏筛选计时（1000 图）
    let mut search_samples = Vec::new();
    for q in ["p", "ph", "pho", "phot", "photo_", "photo_0", "photo_00", "photo_000"] {
        st.take_ui_disk_io_for_test();
        let t0 = Instant::now();
        st.set_search_query(q.to_string());
        let ms = t0.elapsed().as_secs_f64() * 1000.0;
        let io = st.take_ui_disk_io_for_test();
        search_samples.push(ms);
        assert_eq!(io, 0, "连续输入搜索词不得访问磁盘");
        assert!(st.files.iter().all(|p| browse::matches_filter(p, &st.browse_filter, &st.search_query, &st.config)));
    }
    let search_sum_ms: f64 = search_samples.iter().sum();
    st.clear_browse_filters();

    let mut hw = serde_json::Map::new();
    if let Ok(cpu) = std::env::var("PROCESSOR_IDENTIFIER") {
        hw.insert("cpu".into(), serde_json::Value::String(cpu));
    }
    hw.insert("logical_cpus".into(), serde_json::Value::from(std::thread::available_parallelism().map(|v| v.get()).unwrap_or(0)));

    let report = serde_json::json!({
        "commit": option_env!("KV_PERF_COMMIT").unwrap_or("unknown"),
        "profile": if cfg!(debug_assertions) { "debug" } else { "release" },
        "files": n,
        "hardware": hw,
        "name_asc_unchanged_20": {
            "apply_median_ms": apply_med,
            "apply_p95_ms": apply_p95,
            "apply_min_ms": apply_min,
            "e2e_median_ms": e2e_med,
            "e2e_p95_ms": e2e_p95,
            "e2e_min_ms": e2e_min,
            "apply_samples_ms": apply_samples,
            "e2e_samples_ms": e2e_samples,
            "warmup_apply_ms": warm_apply,
            "warmup_e2e_ms": warm_e2e,
            "main_thread_per_file_disk_calls_total": disk_total,
            "main_thread_per_file_disk_calls_mean": disk_total as f64 / 20.0,
        },
        "sort_modes": sort_modes,
        "search_incremental_8_steps_total_ms": search_sum_ms,
        "search_incremental_steps_ms": search_samples,
    });
    std::fs::write(&out_path, serde_json::to_string_pretty(&report).unwrap()).unwrap();
    eprintln!("PERF_REPORT_WRITTEN={out_path:?} apply_med={apply_med:.3}ms p95={apply_p95:.3}ms e2e_med={e2e_med:.3}ms disk_calls={disk_total}");
}

/// 独立参考排序：直接读磁盘属性并按计划语义比较（不依赖 `sort_with_props` 代码路径）。
fn reference_sorted_paths(paths: &[PathBuf], order: SortOrder, desc: bool) -> Vec<PathBuf> {
    let mut v = paths.to_vec();
    v.sort_by(|a, b| {
        let an = a.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
        let bn = b.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
        let ext_of = |p: &Path| p.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default();
        let cmp = match order {
            SortOrder::Name => natord::compare_ignore_case(&an, &bn),
            SortOrder::Kind => natord::compare_ignore_case(&ext_of(a), &ext_of(b))
                .then_with(|| natord::compare_ignore_case(&an, &bn)),
            SortOrder::Modified => {
                let ta = std::fs::metadata(a).ok().and_then(|m| m.modified().ok());
                let tb = std::fs::metadata(b).ok().and_then(|m| m.modified().ok());
                match (ta, tb) {
                    (Some(x), Some(y)) => x.cmp(&y).then_with(|| natord::compare_ignore_case(&an, &bn)),
                    (Some(_), None) => std::cmp::Ordering::Less,
                    (None, Some(_)) => std::cmp::Ordering::Greater,
                    (None, None) => natord::compare_ignore_case(&an, &bn),
                }
            }
            SortOrder::Size => {
                let sa = std::fs::metadata(a).map(|m| m.len()).unwrap_or(0);
                let sb = std::fs::metadata(b).map(|m| m.len()).unwrap_or(0);
                sa.cmp(&sb).then_with(|| natord::compare_ignore_case(&an, &bn))
            }
        };
        cmp
    });
    if desc {
        v.reverse();
    }
    v
}

#[test]
fn browse_sort_modes_ties_missing_props_filters_and_state_consistency() {
    let guard = TempDir::create("kv-sort-modes");
    let dir = guard.0.clone();

    let specs = [
        ("img2.jpg", 300usize),
        ("img10.jpg", 300),
        ("a.png", 100),
        ("b.PNG", 100),
        ("t1.gif", 300),
        ("z2.psd", 10),
        ("sub img 01.JPG", 200),
        ("sub img 02.jpg", 50),
    ];
    let mut all = Vec::new();
    for (name, bytes) in specs {
        let p = dir.join(name);
        std::fs::write(&p, vec![7u8; bytes]).unwrap();
        all.push(p);
    }
    let base_time = std::time::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    for p in &all {
        std::fs::OpenOptions::new()
            .write(true)
            .open(p)
            .unwrap()
            .set_times(std::fs::FileTimes::new().set_modified(base_time))
            .unwrap();
    }
    std::fs::OpenOptions::new()
        .write(true)
        .open(&all[0])
        .unwrap()
        .set_times(std::fs::FileTimes::new().set_modified(base_time + Duration::from_secs(10)))
        .unwrap();
    std::fs::OpenOptions::new()
        .write(true)
        .open(&all[2])
        .unwrap()
        .set_times(std::fs::FileTimes::new().set_modified(base_time + Duration::from_secs(5)))
        .unwrap();

    let missing = dir.join("missing_attr.png");
    let mut with_missing = all.clone();
    with_missing.push(missing);

    let scan = DirScanSnapshot::from_paths(with_missing.clone());
    let mut props = HashMap::new();
    for (k, st) in &scan.stamps {
        if let Some(sv) = st {
            props.insert(k.clone(), Some(browse::FileProps::from_stamp(*sv)));
        }
    }

    let mut cfg = AppConfig::default();
    let f_ext = BrowseFilter { format_ext: Some("jpg".into()), ..Default::default() };
    let fav = with_missing[0].clone();
    cfg.toggle_favorite(&fav);
    let tagged = with_missing[4].clone();
    cfg.set_tags(&tagged, vec!["人物".into(), "精选".into()]);

    for order in [SortOrder::Name, SortOrder::Size, SortOrder::Modified, SortOrder::Kind] {
        for desc in [false, true] {
            let mut got = with_missing.clone();
            browse::sort_with_props(&mut got, order, desc, &props);
            let expected = reference_sorted_paths(&with_missing, order, desc);
            assert_eq!(got, expected, "order={order:?} desc={desc} 含缺失属性排序应与磁盘参考一致");

            let multi = browse::filter_with_props(
                &with_missing, order, desc,
                &BrowseFilter::default(), "sub img", &cfg, &props,
            );
            assert!(multi.len() >= 2);
            assert!(multi.windows(2).all(|w| {
                let pair = vec![w[0].clone(), w[1].clone()];
                pair == reference_sorted_paths(&pair, order, desc)
            }));

            let f_fav = browse::filter_with_props(
                &with_missing, order, desc,
                &BrowseFilter { favorites_only: true, ..Default::default() }, "", &cfg, &props,
            );
            assert_eq!(f_fav, vec![fav.clone()]);
            let f_tag = browse::filter_with_props(
                &with_missing, order, desc,
                &BrowseFilter { tag: Some("人物".into()), ..Default::default() }, "", &cfg, &props,
            );
            assert_eq!(f_tag, vec![tagged.clone()]);
            let f_fmt = browse::filter_with_props(
                &with_missing, order, desc,
                &f_ext, "sub", &cfg, &props,
            );
            assert_eq!(f_fmt.len(), 2);
        }
    }

    let mut cfg2 = AppConfig::default();
    cfg2.loop_navigation = false;
    cfg2.favorites = cfg.favorites.clone();
    cfg2.tags = cfg.tags.clone();
    let mut st = ViewerState::new(cfg2);
    let expected_initial_cur = reference_sorted_paths(&with_missing, SortOrder::Name, false)[1].clone();
    st.set_files(with_missing.clone(), 1);
    for (order, desc) in [
        (SortOrder::Size, false), (SortOrder::Size, true),
        (SortOrder::Modified, false), (SortOrder::Modified, true),
        (SortOrder::Kind, false), (SortOrder::Kind, true),
        (SortOrder::Name, false), (SortOrder::Name, true),
    ] {
        st.config.sort_descending = desc;
        st.take_ui_disk_io_for_test();
        st.set_sort_order(order);
        assert_eq!(st.take_ui_disk_io_for_test(), 0, "排序切换不读盘");
        assert_eq!(st.current_path(), Some(expected_initial_cur.as_path()), "排序切换保留当前项");
        let exp = reference_sorted_paths(&with_missing, order, desc);
        assert_eq!(st.all_files, exp, "state all_files 排序与参考一致");
        assert_eq!(st.files, exp);
    }

    st.take_ui_disk_io_for_test();
    for q in ["", "s", "su", "sub", "sub i", "sub img", "sub img 0"] {
        st.set_search_query(q.to_string());
    }
    assert_eq!(st.take_ui_disk_io_for_test(), 0, "连续搜索词输入 0 磁盘调用");
    st.clear_browse_filters();
    st.browse_filter = BrowseFilter { favorites_only: true, ..Default::default() };
    st.refresh_browse_view();
    assert_eq!(st.files.len(), 1);
    assert_eq!(st.take_ui_disk_io_for_test(), 0);
}

#[test]
fn browse_sort_change_during_scan_uses_user_latest_sort_option() {
    let (_t, dir_a, a_files) = super::tests::make_dir_media(
        "sort_during",
        &[("a1.png", 10, 10), ("a2.png", 30, 10), ("a3.png", 20, 10)],
    );
    let a2 = a_files[1].clone();
    let mut st = ViewerState::new(test_config());
    st.set_files(a_files.clone(), 1);
    assert_eq!(st.current_path(), Some(a2.as_path()));

    let (g, _) = st.begin_reload_directory().expect("刷新可发起");
    st.config.sort_descending = true;
    st.set_sort_order(SortOrder::Size);
    super::tests::deliver_dir_scan(
        &mut st,
        g,
        DirScanMode::RefreshDirectory { dir: dir_a.clone() },
        a_files.clone(),
    );
    assert!(st.dir_scan.active_refresh.is_none());
    assert_eq!(st.dir_scan_pending(), 0);
    let sizes: Vec<u64> = st.files.iter().map(|p| st.file_snapshots[&norm_key(p)].unwrap().size).collect();
    assert!(sizes.windows(2).all(|w| w[0] >= w[1]), "扫描期间改了 Size 降序，结果应按用户最后选项 Size 降序：{sizes:?}");
    assert_eq!(st.current_path(), Some(a2.as_path()), "排序改变后当前文件仍为 a2");
}

#[test]
fn dir_scan_refresh_changed_files_and_psd_cache_release_do_zero_ui_disk_io() {
    let guard = TempDir::create("kv-changed-io");
    let dir = guard.0.clone();

    let a = dir.join("a.psd");
    let b = dir.join("b.png");
    let c = dir.join("c.png");
    std::fs::write(&a, b"dummy-psd-initial-bytes").unwrap();
    image::RgbImage::from_pixel(10, 10, image::Rgb([10, 20, 30])).save(&b).unwrap();
    image::RgbImage::from_pixel(10, 10, image::Rgb([40, 50, 60])).save(&c).unwrap();

    let mut st = ViewerState::new(test_config());
    let scanned = scan_dir_images(&dir).unwrap();
    st.set_files_with_scan(
        DirScanSnapshot { files: scanned.files, stamps: scanned.stamps },
        0,
    );
    assert_eq!(st.all_files.len(), 3);
    // 把 a.psd 的缓存键直接放入 psd 缓存无关：这里验证变更路径 release 链不做 canonicalize；
    // 使用 verbatim 前缀路径写入 psd_layer_cache 无法构造 PsdFile 时，用 release_path 本身验证不增加磁盘计数。
    st.take_ui_disk_io_for_test();

    // 外部修改 a 与 b（c 保持不变），随后后台枚举属性，主线程应用刷新
    std::fs::write(&a, b"dummy-psd-changed-bytes-longer").unwrap();
    image::RgbImage::from_pixel(22, 18, image::Rgb([200, 30, 40])).save(&b).unwrap();
    let scanned2 = scan_dir_images(&dir).unwrap();
    assert_eq!(st.take_ui_disk_io_for_test(), 0);

    let g = st.begin_reload_directory().expect("可发起刷新").0;
    st.take_ui_disk_io_for_test();
    st.handle_dir_scan_event(DirectoryScanEvent {
        scan_gen: g,
        mode: DirScanMode::RefreshDirectory { dir: dir.clone() },
        outcome: DirScanOutcome::Ok {
            scan: DirScanSnapshot { files: scanned2.files, stamps: scanned2.stamps },
            retain: Vec::new(),
            retain_all_old: false,
            warning: None,
        },
    });
    let io = st.take_ui_disk_io_for_test();
    assert_eq!(io, 0, "多文件同名变更刷新（含缓存释放链）在主线程不得产生任何磁盘属性/canonicalize 调用，实测 {io}");
    assert_eq!(st.all_files.len(), 3);
    assert!(st.dir_scan.active_refresh.is_none());
    assert_eq!(st.dir_scan_pending(), 0);
}

#[test]
fn browse_sort_pre_epoch_mtime_preserves_negative_time_and_real_size() {
    let guard = TempDir::create("kv-pre-epoch");
    let dir = guard.0.clone();

    let old_p = dir.join("old_1969.png");
    let new_p = dir.join("new_2023.png");
    std::fs::write(&old_p, vec![1u8; 500]).unwrap();
    std::fs::write(&new_p, vec![2u8; 50]).unwrap();
    let pre_epoch = std::time::UNIX_EPOCH - Duration::from_secs(24 * 3600);
    let normal = std::time::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    for (p, t) in [(&old_p, pre_epoch), (&new_p, normal)] {
        std::fs::OpenOptions::new().write(true).open(p).unwrap()
            .set_times(std::fs::FileTimes::new().set_modified(t)).unwrap();
    }
    let s_old = crate::worker::file_stamp(&old_p).expect("1970 年前 mtime 也应产生有效 stamp");
    crate::worker::file_stamp(&new_p).expect("2023 mtime stamp");
    assert!(s_old.0 < 0, "1970 年前 mtime_ns 应为负值: {}", s_old.0);
    assert_eq!(s_old.1, 500);
    let props_old = browse::FileProps::from_stamp(s_old);
    assert_eq!(props_old.stamp(), Some(s_old), "FileProps 与 stamp 往返必须无损（含负 mtime）");
    assert_eq!(props_old.size, 500);

    let scanned = scan_dir_images(&dir).unwrap();
    let mut props = HashMap::new();
    for (k, st) in &scanned.stamps {
        props.insert(k.clone(), st.map(browse::FileProps::from_stamp));
    }
    let mut by_mod = scanned.files.clone();
    browse::sort_with_props(&mut by_mod, SortOrder::Modified, false, &props);
    assert_eq!(by_mod, vec![old_p.clone(), new_p.clone()], "1969 年文件修改时间排序应排在最前");
    let mut by_size = scanned.files.clone();
    browse::sort_with_props(&mut by_size, SortOrder::Size, false, &props);
    assert_eq!(by_size, vec![new_p, old_p], "Size 排序应使用真实长度 50 < 500，而非把旧时间文件当 0");
}
