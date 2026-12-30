use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::config::{AppConfig, SortOrder};

/// 文件长度与修改时间（后台枚举采集或调用方提供，排序本身不访问磁盘）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FileProps {
    pub size: u64,
    pub mtime: Option<SystemTime>,
}

impl FileProps {
    pub fn from_stamp(stamp: crate::worker::FileStamp) -> Self {
        let mtime = if stamp.0 >= 0 {
            u64::try_from(stamp.0)
                .ok()
                .and_then(|ns| UNIX_EPOCH.checked_add(std::time::Duration::from_nanos(ns)))
        } else {
            u64::try_from(-stamp.0)
                .ok()
                .and_then(|ns| UNIX_EPOCH.checked_sub(std::time::Duration::from_nanos(ns)))
        };
        Self { size: stamp.1, mtime }
    }

    pub fn read(path: &Path) -> Self {
        #[cfg(test)]
        crate::state::record_ui_disk_io_for_test();
        let md = std::fs::metadata(path).ok();
        Self {
            size: md.as_ref().map(|m| m.len()).unwrap_or(0),
            mtime: md.as_ref().and_then(|m| m.modified().ok()),
        }
    }

    pub fn stamp(self) -> Option<crate::worker::FileStamp> {
        let mtime = self.mtime?;
        let ns: i128 = match mtime.duration_since(UNIX_EPOCH) {
            Ok(d) => i128::try_from(d.as_nanos()).unwrap_or(i128::MAX),
            Err(e) => -i128::try_from(e.duration().as_nanos()).unwrap_or(i128::MAX),
        };
        Some((ns, self.size))
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BrowseFilter {
    pub favorites_only: bool,
    pub format_ext: Option<String>,
    pub tag: Option<String>,
}

impl BrowseFilter {
    pub fn is_active(&self) -> bool {
        self.favorites_only || self.format_ext.is_some() || self.tag.is_some()
    }
}

fn file_name(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default()
}

fn ext_lower(path: &Path) -> String {
    path.extension()
        .map(|e| e.to_string_lossy().to_lowercase())
        .unwrap_or_default()
}

fn is_fav(path: &Path, cfg: &AppConfig) -> bool {
    if cfg.is_favorite(path) {
        return true;
    }
    let lower = path.to_string_lossy().to_lowercase();
    cfg.favorites.iter().any(|f| f.to_lowercase() == lower)
}

pub fn matches_filter(path: &Path, filter: &BrowseFilter, query: &str, cfg: &AppConfig) -> bool {
    if filter.favorites_only && !is_fav(path, cfg) {
        return false;
    }
    if let Some(ext) = &filter.format_ext {
        let want = ext.trim_start_matches('.').to_lowercase();
        if ext_lower(path) != want {
            return false;
        }
    }
    if let Some(tag) = &filter.tag {
        let want = tag.trim().to_lowercase();
        if !cfg.tags_for(path).iter().any(|t| t.to_lowercase() == want) {
            return false;
        }
    }
    let name = file_name(path).to_lowercase();
    query
        .split_whitespace()
        .all(|kw| name.contains(&kw.to_lowercase()))
}

/// 使用已知文件属性排序：热路径（刷新、筛选、排序切换）不再访问磁盘。
/// 排序语义：名称自然序（忽略大小写）、扩展名升序后接名称、缺失时间排最后（同值回退名称），
/// 属性按 `crate::state::norm_key(path)` 查询；值为 `None` 表示属性未知（大小取 0、修改时间视为缺失）。
pub fn sort_with_props(
    files: &mut Vec<PathBuf>,
    sort_order: SortOrder,
    descending: bool,
    props: &HashMap<String, Option<FileProps>>,
) {
    struct Row {
        path: PathBuf,
        name: String,
        ext: String,
        mtime: Option<i128>,
        size: u64,
    }
    let mut rows: Vec<Row> = std::mem::take(files)
        .into_iter()
        .map(|p| {
            let meta = props.get(&crate::state::norm_key(&p)).copied().flatten();
            let mtime = meta.and_then(|m| m.mtime).map(|t| {
                match t.duration_since(UNIX_EPOCH) {
                    Ok(d) => i128::try_from(d.as_nanos()).unwrap_or(i128::MAX),
                    Err(e) => -i128::try_from(e.duration().as_nanos()).unwrap_or(i128::MAX),
                }
            });
            let size = meta.map(|m| m.size).unwrap_or(0);
            let name = file_name(&p);
            let ext = match sort_order {
                SortOrder::Kind => ext_lower(&p),
                _ => String::new(),
            };
            Row {
                path: p,
                name,
                ext,
                mtime,
                size,
            }
        })
        .collect();
    rows.sort_by(|a, b| match sort_order {
        SortOrder::Name => natord::compare_ignore_case(&a.name, &b.name),
        SortOrder::Kind => natord::compare_ignore_case(&a.ext, &b.ext)
            .then_with(|| natord::compare_ignore_case(&a.name, &b.name)),
        SortOrder::Modified => match (a.mtime, b.mtime) {
            (Some(x), Some(y)) => x.cmp(&y).then_with(|| natord::compare_ignore_case(&a.name, &b.name)),
            (Some(_), None) => std::cmp::Ordering::Less,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (None, None) => natord::compare_ignore_case(&a.name, &b.name),
        },
        SortOrder::Size => a.size.cmp(&b.size).then_with(|| natord::compare_ignore_case(&a.name, &b.name)),
    });
    if descending {
        rows.reverse();
    }
    files.extend(rows.into_iter().map(|r| r.path));
}

/// 先过滤、再对已缓存属性排序（过滤本身纯内存判断）。
pub fn filter_with_props(
    all_files: &[PathBuf],
    sort_order: SortOrder,
    descending: bool,
    filter: &BrowseFilter,
    query: &str,
    cfg: &AppConfig,
    props: &HashMap<String, Option<FileProps>>,
) -> Vec<PathBuf> {
    let mut filtered: Vec<PathBuf> = all_files
        .iter()
        .filter(|p| matches_filter(p, filter, query, cfg))
        .cloned()
        .collect();
    sort_with_props(&mut filtered, sort_order, descending, props);
    filtered
}

/// 纯列表合并：用本轮扫描结果替换 `dir_key` 目录范围内的旧项，保留其它目录与手动追加项。
/// `retain` / `retain_all_old` 用于部分读取失败时保留无法确认已移除的旧项；输出无重复。
pub fn merge_directory_refresh(
    old_all: &[PathBuf],
    dir_key: &str,
    mut new_in_dir: Vec<PathBuf>,
    retain: &[PathBuf],
    retain_all_old: bool,
) -> Vec<PathBuf> {
    let is_in_dir = |p: &Path| {
        p.parent()
            .is_some_and(|parent| crate::state::norm_key(parent) == dir_key)
    };
    if retain_all_old || !retain.is_empty() {
        let retain_keys: HashSet<String> = retain.iter().map(|p| crate::state::norm_key(p)).collect();
        let mut known: HashSet<String> = new_in_dir.iter().map(|p| crate::state::norm_key(p)).collect();
        for old in old_all.iter().filter(|p| is_in_dir(p)) {
            let ok = crate::state::norm_key(old);
            if (retain_all_old || retain_keys.contains(&ok)) && known.insert(ok) {
                new_in_dir.push(old.clone());
            }
        }
    }
    let mut seen: HashSet<String> = HashSet::with_capacity(new_in_dir.len());
    let mut merged: Vec<PathBuf> = Vec::with_capacity(old_all.len().max(new_in_dir.len()));
    for p in new_in_dir {
        if seen.insert(crate::state::norm_key(&p)) {
            merged.push(p);
        }
    }
    for p in old_all {
        if !is_in_dir(p) {
            let k = crate::state::norm_key(p);
            if seen.insert(k) {
                merged.push(p.clone());
            }
        }
    }
    merged
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::thread;
    use std::time::Duration;

    fn props_for(paths: &[PathBuf]) -> HashMap<String, Option<FileProps>> {
        paths.iter().map(|p| (crate::state::norm_key(p), Some(FileProps::read(p)))).collect()
    }

    fn names(paths: &[PathBuf]) -> Vec<String> {
        paths.iter().map(|p| file_name(p)).collect()
    }

    fn p(s: &str) -> PathBuf {
        PathBuf::from(format!("Z:/nonexistent_kakaview_test/{s}"))
    }

    fn temp_dir(tag: &str) -> PathBuf {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("kakaview_browse_{}_{}_{}", std::process::id(), id, tag));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn filter_active_and_multi_keyword_case_insensitive() {
        let cfg = AppConfig::default();
        assert!(!BrowseFilter::default().is_active());
        let f = BrowseFilter { format_ext: Some("jpg".into()), ..Default::default() };
        assert!(f.is_active());

        let path = p("Sunset Beach RAW.JPG");
        assert!(matches_filter(&path, &BrowseFilter::default(), "sunset beach", &cfg));
        assert!(matches_filter(&path, &BrowseFilter::default(), "RAW jpg", &cfg));
        assert!(matches_filter(&path, &BrowseFilter::default(), "  ", &cfg));
        assert!(!matches_filter(&path, &BrowseFilter::default(), "sunset mountain", &cfg));
        // 筛选纯路径判断，不 stat 文件
        assert!(!path.exists());
    }

    #[test]
    fn favorites_filter_matches_case_fallback() {
        let mut cfg = AppConfig::default();
        let fav_path = PathBuf::from("D:/Photos/Holiday.JPG");
        cfg.toggle_favorite(&fav_path);
        let other = PathBuf::from("D:/Photos/other.jpg");
        let filter = BrowseFilter { favorites_only: true, ..Default::default() };
        assert!(matches_filter(&fav_path, &filter, "", &cfg));
        assert!(!matches_filter(&other, &filter, "", &cfg));

        // favorites 中大小写与查询路径不一致时仍能命中
        let mut cfg2 = AppConfig::default();
        cfg2.favorites.insert("d:/photos/HOLIDAY.jpg".into());
        assert!(matches_filter(&fav_path, &filter, "", &cfg2));
    }

    #[test]
    fn format_filter_case_and_leading_dot() {
        let cfg = AppConfig::default();
        let filter = BrowseFilter { format_ext: Some(".JPG".into()), ..Default::default() };
        assert!(matches_filter(&p("a.jpg"), &filter, "", &cfg));
        assert!(matches_filter(&p("b.JPG"), &filter, "", &cfg));
        assert!(!matches_filter(&p("c.png"), &filter, "", &cfg));
        assert!(!matches_filter(&p("noext"), &filter, "", &cfg));
    }

    #[test]
    fn tag_filter_case_insensitive() {
        let mut cfg = AppConfig::default();
        let path = p("tagged.psd");
        cfg.set_tags(&path, vec![" 设计稿 ".into(), "Client".into()]);
        let ok = BrowseFilter { tag: Some("client".into()), ..Default::default() };
        let ok_cn = BrowseFilter { tag: Some("设计稿".into()), ..Default::default() };
        let miss = BrowseFilter { tag: Some("other".into()), ..Default::default() };
        assert!(matches_filter(&path, &ok, "", &cfg));
        assert!(matches_filter(&path, &ok_cn, "", &cfg));
        assert!(!matches_filter(&path, &miss, "", &cfg));
    }

    #[test]
    fn natural_sort_name_and_kind() {
        let cfg = AppConfig::default();
        let input = vec![p("img10.jpg"), p("img2.jpg"), p("IMG1.JPG"), p("a.psd")];
        let asc = filter_with_props(&input, SortOrder::Name, false, &BrowseFilter::default(), "", &cfg, &HashMap::new());
        assert_eq!(names(&asc), vec!["a.psd", "IMG1.JPG", "img2.jpg", "img10.jpg"]);
        let desc = filter_with_props(&input, SortOrder::Name, true, &BrowseFilter::default(), "", &cfg, &HashMap::new());
        assert_eq!(names(&desc), vec!["img10.jpg", "img2.jpg", "IMG1.JPG", "a.psd"]);

        let kind = filter_with_props(&input, SortOrder::Kind, false, &BrowseFilter::default(), "", &cfg, &HashMap::new());
        assert_eq!(names(&kind), vec!["IMG1.JPG", "img2.jpg", "img10.jpg", "a.psd"]);
    }

    #[test]
    fn size_sort_ascending_descending() {
        let dir = temp_dir("size");
        let a = dir.join("big.png");
        let b = dir.join("small.png");
        let c = dir.join("mid.png");
        fs::write(&a, vec![0u8; 300]).unwrap();
        fs::write(&b, vec![0u8; 10]).unwrap();
        fs::write(&c, vec![0u8; 100]).unwrap();

        let mut list = vec![a.clone(), b.clone(), c.clone()];
        let props = props_for(&list);
        sort_with_props(&mut list, SortOrder::Size, false, &props);
        assert_eq!(list, vec![b.clone(), c.clone(), a.clone()]);
        sort_with_props(&mut list, SortOrder::Size, true, &props);
        assert_eq!(list, vec![a, c, b]);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn modified_sort_missing_last_and_filtered_subset() {
        let cfg = AppConfig::default();
        let dir = temp_dir("mtime");
        let old = dir.join("old.jpg");
        let new = dir.join("new.jpg");
        fs::write(&old, b"old").unwrap();
        thread::sleep(Duration::from_millis(40));
        fs::write(&new, b"newer content").unwrap();
        let missing = dir.join("missing.jpg");

        let input = vec![new.clone(), missing.clone(), old.clone()];
        let props: HashMap<String, Option<FileProps>> = input.iter().map(|p| {
            let meta = fs::metadata(p).ok();
            (crate::state::norm_key(p), meta.map(|m| FileProps { size: m.len(), mtime: m.modified().ok() }))
        }).collect();
        let asc = filter_with_props(&input, SortOrder::Modified, false, &BrowseFilter::default(), "", &cfg, &props);
        assert_eq!(asc, vec![old.clone(), new.clone(), missing.clone()]);
        let desc = filter_with_props(&input, SortOrder::Modified, true, &BrowseFilter::default(), "", &cfg, &props);
        assert_eq!(desc, vec![missing.clone(), new.clone(), old.clone()]);

        let filtered = filter_with_props(
            &input,
            SortOrder::Size,
            true,
            &BrowseFilter { format_ext: Some("jpg".into()), ..Default::default() },
            "old",
            &cfg,
            &props,
        );
        assert_eq!(filtered, vec![old.clone()]);
        let _ = fs::remove_dir_all(&dir);
    }
}
