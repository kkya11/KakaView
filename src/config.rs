//! 轻量设置、收藏夹与最近文件持久化。
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum CanvasBg {
    /// 旧版本“桌面毛玻璃”配置，加载时自动迁移为 Ambient
    Glass,
    /// 当前图片柔焦色晕 + 主题薄纱（默认）
    Ambient,
    White,
    Checkerboard,
}

/// The application chrome theme. CanvasBg remains an independent setting for
/// the image surface itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum UiTheme {
    Light,
    Dark,
}

fn default_ui_theme() -> UiTheme {
    UiTheme::Light
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum SortOrder {
    Name,
    Modified,
    Size,
    Kind,
}

impl Default for SortOrder {
    fn default() -> Self {
        SortOrder::Name
    }
}

impl SortOrder {
    pub fn label(self) -> &'static str {
        match self {
            SortOrder::Name => "文件名",
            SortOrder::Modified => "修改时间",
            SortOrder::Size => "文件大小",
            SortOrder::Kind => "文件类型",
        }
    }
}

fn default_sort_order() -> SortOrder {
    SortOrder::Name
}

fn default_sort_descending() -> bool {
    false
}

fn default_loop_navigation() -> bool {
    true
}

fn default_true_bool() -> bool {
    true
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum WheelMode {
    Zoom,
    Navigate,
}

impl Default for WheelMode {
    fn default() -> Self {
        WheelMode::Zoom
    }
}

impl WheelMode {
    pub fn label(self) -> &'static str {
        match self {
            WheelMode::Zoom => "缩放画面",
            WheelMode::Navigate => "翻阅图片（Ctrl 缩放）",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum EscHomeBehavior {
    CloseWindow,
    BackHome,
}

impl Default for EscHomeBehavior {
    fn default() -> Self {
        EscHomeBehavior::CloseWindow
    }
}

fn default_slideshow_interval_secs() -> u32 {
    4
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppConfig {
    #[serde(default)]
    pub favorites: HashSet<String>,
    #[serde(default)]
    pub recents: Vec<String>,
    #[serde(default = "default_bg")]
    pub canvas_bg: CanvasBg,
    #[serde(default = "default_ui_theme")]
    pub ui_theme: UiTheme,
    /// 底部工具栏是否固定显示（默认自动隐藏，之后记住上次的选择）
    #[serde(default)]
    pub toolbar_pinned: bool,
    /// 左键习惯：true = 平移优先，false = 拎图优先
    #[serde(default = "default_true_bool")]
    pub move_drag_mode: bool,
    #[serde(default = "default_true_bool")]
    pub confirm_delete: bool,
    #[serde(default)]
    pub wheel_mode: WheelMode,
    #[serde(default)]
    pub esc_home_behavior: EscHomeBehavior,
    #[serde(default)]
    pub open_in_new_window: bool,
    #[serde(default)]
    pub window_on_top: bool,
    /// 信息面板是否展开
    #[serde(default)]
    pub info_open: bool,
    /// 缩略图面板是否展开（旧配置里的 `show_thumbnails` 从未被使用，已删除）
    #[serde(default)]
    pub thumb_open: bool,
    #[serde(default)]
    pub last_dir: Option<String>,
    /// 用户自定义图片标签（小写归一化存储，key 为规范化路径字符串）
    #[serde(default)]
    pub tags: std::collections::HashMap<String, Vec<String>>,
    #[serde(skip)]
    pub tags_rev: u64,
    /// 上次窗口位置与尺寸（逻辑像素）
    #[serde(default)]
    pub window_x: Option<f32>,
    #[serde(default)]
    pub window_y: Option<f32>,
    #[serde(default)]
    pub window_w: Option<f32>,
    #[serde(default)]
    pub window_h: Option<f32>,
    #[serde(default)]
    pub window_maximized: bool,
    /// 界面缩放倍率（1.0 = 100%）
    #[serde(default = "default_ui_scale")]
    pub ui_scale: f32,
    /// 是否在启动时自动补齐右键菜单（用户在菜单里主动关闭后置 false）
    #[serde(default = "default_true")]
    pub auto_context_menu: bool,
    #[serde(default = "default_sort_order")]
    pub sort_order: SortOrder,
    #[serde(default = "default_sort_descending")]
    pub sort_descending: bool,
    #[serde(default = "default_loop_navigation")]
    pub loop_navigation: bool,
    #[serde(default = "default_slideshow_interval_secs")]
    pub slideshow_interval_secs: u32,
    /// 渲染 PDF 时是否显示批注 / 印章（默认开启）
    #[serde(default = "default_true")]
    pub pdf_render_annotations: bool,
    /// 减弱动态效果：None 表示跟随系统动画开关，Some(v) 表示用户显式设置
    #[serde(default)]
    pub reduce_motion: Option<bool>,
    /// 在线更新清单地址（latest.json）；留空则使用官方 GitHub Releases
    #[serde(default)]
    pub update_feed_url: String,
    /// 启动时自动检查更新
    #[serde(default = "default_true")]
    pub auto_check_update: bool,
    /// 用户取消勾选「本软件内打开」的格式（小写、不带点前缀）
    #[serde(default)]
    pub disabled_in_app_exts: HashSet<String>,
}

fn default_ui_scale() -> f32 {
    1.0
}

pub fn clamp_ui_scale(scale: f32) -> f32 {
    if scale.is_finite() {
        scale.clamp(0.75, 2.0)
    } else {
        1.0
    }
}

static PDF_ANNOTATIONS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

pub fn set_pdf_render_annotations(on: bool) {
    PDF_ANNOTATIONS.store(on, std::sync::atomic::Ordering::Relaxed);
}

pub fn pdf_render_annotations_enabled() -> bool {
    PDF_ANNOTATIONS.load(std::sync::atomic::Ordering::Relaxed)
}

pub fn is_isolated_mode() -> bool {
    std::env::args().any(|a| a == "--isolated")
        || std::env::var_os("KAKAVIEW_ISOLATED").is_some_and(|v| !v.is_empty() && v != "0")
        || std::env::var_os("KAKAVIEW_CONFIG_DIR").is_some_and(|v| !v.is_empty())
}

pub fn is_isolated_flag() -> bool {
    std::env::args().any(|a| a == "--isolated")
        || std::env::var_os("KAKAVIEW_ISOLATED").is_some_and(|v| !v.is_empty() && v != "0")
}

fn default_true() -> bool {
    true
}

#[derive(Default)]
struct PendingConfig {
    latest: Option<AppConfig>,
    closing: bool,
}

type ConfigWriter = Arc<dyn Fn(&AppConfig) + Send + Sync>;

/// Coalesce rapid settings changes and serialize all writes to the same file.
pub(crate) struct ConfigSaver {
    pending: Arc<(Mutex<PendingConfig>, Condvar)>,
    write: ConfigWriter,
    worker: Option<JoinHandle<()>>,
}

impl ConfigSaver {
    pub(crate) fn new() -> Self {
        #[cfg(test)]
        let write = {
            let path = test_config_path();
            move |config: &AppConfig| config.save_to(&path)
        };
        #[cfg(not(test))]
        let write = AppConfig::save;
        Self::with_writer(write)
    }

    fn with_writer(write: impl Fn(&AppConfig) + Send + Sync + 'static) -> Self {
        let write: ConfigWriter = Arc::new(write);
        let pending = Arc::new((Mutex::new(PendingConfig::default()), Condvar::new()));
        let worker_pending = Arc::clone(&pending);
        let worker_write = Arc::clone(&write);
        let worker = thread::Builder::new()
            .name("kakaview-cfg-save".into())
            .spawn(move || {
                let (state, ready) = &*worker_pending;
                loop {
                    let mut state_guard = ready
                        .wait_while(state.lock().unwrap(), |s| s.latest.is_none() && !s.closing)
                        .unwrap();
                    if state_guard.latest.is_none() && state_guard.closing {
                        break;
                    }
                    let mut latest = state_guard.latest.take();
                    let mut closing = state_guard.closing;
                    let mut deadline = std::time::Instant::now() + Duration::from_millis(250);
                    while !closing {
                        let now = std::time::Instant::now();
                        let Some(remaining) = deadline.checked_duration_since(now) else {
                            break;
                        };
                        let (next_guard, _) = ready.wait_timeout(state_guard, remaining).unwrap();
                        state_guard = next_guard;
                        if let Some(next) = state_guard.latest.take() {
                            latest = Some(next);
                            deadline = std::time::Instant::now() + Duration::from_millis(250);
                        }
                        closing = state_guard.closing;
                    }
                    drop(state_guard);
                    if let Some(latest) = latest {
                        worker_write(&latest);
                    }
                    if closing {
                        break;
                    }
                }
            })
            .ok();
        Self {
            pending,
            write,
            worker,
        }
    }

    pub(crate) fn submit(&self, config: &AppConfig) {
        if self.worker.is_none() {
            (self.write)(config);
            return;
        }
        let (state, ready) = &*self.pending;
        state.lock().unwrap().latest = Some(config.clone());
        ready.notify_one();
    }
}

impl Drop for ConfigSaver {
    fn drop(&mut self) {
        if let Some(worker) = self.worker.take() {
            let (state, ready) = &*self.pending;
            state.lock().unwrap().closing = true;
            ready.notify_one();
            let _ = worker.join();
        }
    }
}

fn default_bg() -> CanvasBg {
    CanvasBg::White
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            favorites: HashSet::new(),
            recents: Vec::new(),
            canvas_bg: CanvasBg::White,
            ui_theme: UiTheme::Light,
            toolbar_pinned: false,
            move_drag_mode: true,
            confirm_delete: true,
            wheel_mode: WheelMode::Zoom,
            esc_home_behavior: EscHomeBehavior::CloseWindow,
            open_in_new_window: false,
            window_on_top: false,
            info_open: false,
            thumb_open: false,
            last_dir: None,
            tags: std::collections::HashMap::new(),
            tags_rev: 0,
            window_x: None,
            window_y: None,
            window_w: None,
            window_h: None,
            window_maximized: false,
            ui_scale: 1.0,
            auto_context_menu: true,
            sort_order: SortOrder::Name,
            sort_descending: false,
            loop_navigation: true,
            slideshow_interval_secs: 4,
            pdf_render_annotations: true,
            reduce_motion: None,
            update_feed_url: String::new(),
            auto_check_update: true,
            disabled_in_app_exts: HashSet::new(),
        }
    }
}

pub fn config_dir() -> PathBuf {
    if let Some(custom) = std::env::var_os("KAKAVIEW_CONFIG_DIR").filter(|v| !v.is_empty()) {
        return PathBuf::from(custom);
    }
    if is_isolated_flag() {
        return std::env::temp_dir().join("KakaView.Isolated");
    }
    let base = std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Users\Public"));
    base.join("KakaView")
}

/// 库单测构建里默认配置的读写位置：按进程与测试线程隔离到临时目录，
/// 避免 `cargo test` 改写真实用户配置，也避免并发单测互相覆盖。
/// 正式构建不会编译这个函数。
#[cfg(test)]
pub(crate) fn test_config_path() -> PathBuf {
    std::env::temp_dir()
        .join(format!(
            "kakaview-libtest-config-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ))
        .join("config.json")
}

#[cfg(test)]
fn config_path() -> PathBuf {
    test_config_path()
}

#[cfg(not(test))]
fn config_path() -> PathBuf {
    config_dir().join("config.json")
}

fn backup_corrupted_config(path: &std::path::Path) {
    if !path.is_file() {
        return;
    }
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let backup = path.with_file_name(format!("config.json.bad-{ts}"));
    if let Err(e) = std::fs::copy(path, &backup) {
        let _ = &e;
        #[cfg(debug_assertions)]
        eprintln!("备份损坏的配置文件失败（{}）：{e}", backup.display());
    }
}

#[cfg(windows)]
fn atomic_replace_config(tmp: &std::path::Path, path: &std::path::Path) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows::Win32::Storage::FileSystem::{
        MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW,
    };
    use windows::core::PCWSTR;

    let tmp_w: Vec<u16> = tmp.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
    let path_w: Vec<u16> = path.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
    unsafe {
        if MoveFileExW(
            PCWSTR(tmp_w.as_ptr()),
            PCWSTR(path_w.as_ptr()),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
        .is_err()
        {
            let code = windows::Win32::Foundation::GetLastError().0;
            return Err(std::io::Error::from_raw_os_error(code as i32));
        }
    }
    Ok(())
}

#[cfg(not(windows))]
fn atomic_replace_config(tmp: &std::path::Path, path: &std::path::Path) -> std::io::Result<()> {
    std::fs::rename(tmp, path)
}

impl AppConfig {
    pub fn load() -> Self {
        Self::load_from(&config_path())
    }

    fn load_from(path: &std::path::Path) -> Self {
        match std::fs::read_to_string(path) {
            Ok(content) => match serde_json::from_str::<AppConfig>(&content) {
                Ok(mut cfg) => {
                    // 毛玻璃背景已废弃：桌面放大镜背景替换为当前图片柔焦色晕背景
                    if cfg.canvas_bg == CanvasBg::Glass {
                        cfg.canvas_bg = CanvasBg::Ambient;
                    }
                    cfg.ui_scale = clamp_ui_scale(cfg.ui_scale);
                    cfg.slideshow_interval_secs = cfg.slideshow_interval_secs.clamp(1, 3600);
                    return cfg;
                }
                Err(e) => {
                    backup_corrupted_config(path);
                    let _ = &e;
                    #[cfg(debug_assertions)]
                    eprintln!("配置文件 JSON 解析失败，已备份原文件并回退默认设置：{e}");
                }
            },
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                let _ = &e;
                #[cfg(debug_assertions)]
                eprintln!("读取配置文件失败：{e}");
            }
            Err(_) => {}
        }
        // 兼容迁移旧目录；库单测不读本机用户的历史配置，避免测试依赖个人数据。
        #[cfg(not(test))]
        if let Some(base) = std::env::var_os("APPDATA").map(PathBuf::from) {
            let old = base.join("yingchuang-viewer").join("config.json");
            if let Ok(s) = std::fs::read_to_string(old) {
                if let Ok(cfg) = serde_json::from_str::<AppConfig>(&s) {
                    return cfg;
                }
            }
        }
        Self::default()
    }

    pub fn save(&self) {
        self.save_to(&config_path());
    }

    fn save_to(&self, path: &std::path::Path) {
        if let Some(parent) = path.parent() {
            if let Err(e) = std::fs::create_dir_all(parent) {
                let _ = &e;
                #[cfg(debug_assertions)]
                eprintln!("创建配置目录失败（{}）：{e}", parent.display());
                return;
            }
        }
        match serde_json::to_string_pretty(self) {
            Ok(json) => {
                let tmp = path.with_extension(format!("json.{}.tmp", std::process::id()));
                match std::fs::File::create(&tmp).and_then(|mut f| {
                    use std::io::Write;
                    f.write_all(json.as_bytes())?;
                    f.sync_all()
                }) {
                    Ok(()) => {
                        if let Err(e) = atomic_replace_config(&tmp, &path) {
                            let _ = &e;
                            #[cfg(debug_assertions)]
                            eprintln!(
                                "保存配置失败（临时文件保留在 {}）：{e}",
                                tmp.display()
                            );
                        }
                    }
                    Err(e) => {
                        let _ = &e;
                        #[cfg(debug_assertions)]
                        eprintln!("写入配置临时文件失败（{}）：{e}", tmp.display());
                    }
                }
            }
            Err(e) => {
                let _ = &e;
                #[cfg(debug_assertions)]
                eprintln!("序列化配置失败：{e}");
            }
        }
    }

    pub fn is_format_enabled_in_app(&self, ext: &str) -> bool {
        let key = ext.trim().trim_start_matches('.').to_ascii_lowercase();
        !self.disabled_in_app_exts.contains(&key)
    }

    pub fn set_format_enabled_in_app(&mut self, ext: &str, enabled: bool) {
        let key = ext.trim().trim_start_matches('.').to_ascii_lowercase();
        if key.is_empty() {
            return;
        }
        if enabled {
            self.disabled_in_app_exts.remove(&key);
        } else {
            self.disabled_in_app_exts.insert(key);
        }
    }

    pub fn push_recent(&mut self, path: &std::path::Path) {
        let s = path.to_string_lossy().to_string();
        self.recents.retain(|x| x != &s);
        self.recents.insert(0, s);
        self.recents.truncate(16);
        if let Some(dir) = path.parent() {
            self.last_dir = Some(dir.to_string_lossy().to_string());
        }
    }

    pub fn toggle_favorite(&mut self, path: &std::path::Path) {
        let s = path.to_string_lossy().to_string();
        if !self.favorites.remove(&s) {
            self.favorites.insert(s);
        }
    }

    pub fn is_favorite(&self, path: &std::path::Path) -> bool {
        self.favorites.contains(&path.to_string_lossy().to_string())
    }

    pub fn tags_for(&self, path: &std::path::Path) -> Vec<String> {
        let key = path.to_string_lossy().to_lowercase();
        self.tags.get(&key).cloned().unwrap_or_default()
    }

    pub fn all_tags(&self) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for tags in self.tags.values() {
            for tag in tags {
                let trimmed = tag.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let lower = trimmed.to_lowercase();
                if !out.iter().any(|existing| existing.to_lowercase() == lower) {
                    out.push(trimmed.to_string());
                }
            }
        }
        out.sort_by(|a, b| natord::compare_ignore_case(a, b));
        out
    }

    pub fn set_tags(&mut self, path: &std::path::Path, tags: Vec<String>) {
        let key = path.to_string_lossy().to_lowercase();
        let mut cleaned: Vec<String> = Vec::new();
        for t in tags {
            let t = t.trim();
            if !t.is_empty()
                && t.chars().count() <= 24
                && !cleaned.iter().any(|x| x.to_lowercase() == t.to_lowercase())
            {
                cleaned.push(t.to_string());
            }
        }
        cleaned.truncate(12);
        if cleaned.is_empty() {
            self.tags.remove(&key);
        } else {
            self.tags.insert(key, cleaned);
        }
        self.tags_rev = self.tags_rev.wrapping_add(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn default_values_match_expected() {
        let cfg = AppConfig::default();
        assert_eq!(cfg.canvas_bg, CanvasBg::White);
        assert_eq!(cfg.ui_theme, UiTheme::Light);
        assert!(cfg.favorites.is_empty());
        assert!(cfg.recents.is_empty());
        assert_eq!(cfg.ui_scale, 1.0);
        assert!(cfg.auto_context_menu);
        assert!(!cfg.window_maximized);
        assert_eq!(cfg.window_x, None);
    }

    #[test]
    fn serde_defaults_fill_missing_new_fields() {
        let old_json = r#"{
            "favorites": ["C:\\a.jpg"],
            "recents": ["C:\\a.jpg"],
            "canvas_bg": "Glass"
        }"#;
        let mut cfg: AppConfig = serde_json::from_str(old_json).unwrap();
        assert_eq!(cfg.canvas_bg, CanvasBg::Glass);
        if cfg.canvas_bg == CanvasBg::Glass {
            cfg.canvas_bg = CanvasBg::Ambient;
        }
        assert_eq!(cfg.canvas_bg, CanvasBg::Ambient);
        assert_eq!(cfg.ui_theme, UiTheme::Light);
        assert_eq!(cfg.ui_scale, 1.0);
        assert!(cfg.auto_context_menu);
        assert_eq!(cfg.window_w, None);
        assert_eq!(cfg.window_h, None);
        assert!(!cfg.window_maximized);
        assert!(cfg.tags.is_empty());
        assert_eq!(cfg.reduce_motion, None);
    }

    #[test]
    fn reduce_motion_roundtrip_and_legacy_default() {
        let mut cfg = AppConfig::default();
        cfg.reduce_motion = Some(true);
        let json = serde_json::to_string(&cfg).unwrap();
        let back: AppConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(back.reduce_motion, Some(true));

        let legacy: AppConfig = serde_json::from_str("{}").unwrap();
        assert_eq!(legacy.reduce_motion, None);
    }

    #[test]
    fn serde_roundtrip_preserves_fields() {
        let mut cfg = AppConfig::default();
        cfg.canvas_bg = CanvasBg::Checkerboard;
        cfg.ui_scale = 1.25;
        cfg.window_x = Some(12.5);
        cfg.window_y = Some(30.0);
        cfg.window_w = Some(1280.0);
        cfg.window_h = Some(720.0);
        cfg.window_maximized = true;
        cfg.auto_context_menu = false;
        let json = serde_json::to_string(&cfg).unwrap();
        let back: AppConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(back.canvas_bg, CanvasBg::Checkerboard);
        assert!((back.ui_scale - 1.25).abs() < f32::EPSILON);
        assert_eq!(back.window_x, Some(12.5));
        assert_eq!(back.window_y, Some(30.0));
        assert_eq!(back.window_w, Some(1280.0));
        assert_eq!(back.window_h, Some(720.0));
        assert!(back.window_maximized);
        assert!(!back.auto_context_menu);
    }

    #[test]
    fn tags_normalize_unicode_case_and_dedup() {
        let mut cfg = AppConfig::default();
        let path = Path::new("D:/Photos/Äpfel.jpg");
        cfg.set_tags(path, vec![
            "  Äpfel  ".into(),
            "äPFEL".into(),
            "".into(),
            "风景".into(),
        ]);
        let tags = cfg.tags_for(path);
        assert_eq!(tags, vec!["Äpfel".to_string(), "风景".to_string()]);
        assert_eq!(cfg.tags_for(Path::new("d:/PHOTOS/äPFEL.JPG")), tags);

        cfg.set_tags(path, vec!["  ".into()]);
        assert!(cfg.tags_for(path).is_empty());
    }

    #[test]
    fn tags_length_and_count_limits() {
        let mut cfg = AppConfig::default();
        let path = Path::new("a.jpg");
        cfg.set_tags(path, (0..20).map(|i| format!("tag{i}")).collect());
        assert_eq!(cfg.tags_for(path).len(), 12);

        cfg.set_tags(path, vec!["字".repeat(25)]);
        assert!(cfg.tags_for(path).is_empty());
        cfg.set_tags(path, vec!["字".repeat(24)]);
        assert_eq!(cfg.tags_for(path).len(), 1);
    }

    #[test]
    fn new_browse_fields_defaults_and_old_json() {
        let cfg = AppConfig::default();
        assert_eq!(cfg.sort_order, SortOrder::Name);
        assert!(!cfg.sort_descending);
        assert!(cfg.loop_navigation);
        assert_eq!(cfg.slideshow_interval_secs, 4);
        assert_eq!(SortOrder::Modified.label(), "修改时间");
        assert_eq!(SortOrder::Size.label(), "文件大小");
        assert_eq!(SortOrder::Kind.label(), "文件类型");

        let old_json = r#"{ "favorites": [], "recents": [] }"#;
        let back: AppConfig = serde_json::from_str(old_json).unwrap();
        assert_eq!(back.sort_order, SortOrder::Name);
        assert!(!back.sort_descending);
        assert!(back.loop_navigation);
        assert_eq!(back.slideshow_interval_secs, 4);
    }

    #[test]
    fn sort_order_serde_roundtrip() {
        for order in [SortOrder::Name, SortOrder::Modified, SortOrder::Size, SortOrder::Kind] {
            let mut cfg = AppConfig::default();
            cfg.sort_order = order;
            cfg.sort_descending = true;
            let json = serde_json::to_string(&cfg).unwrap();
            let back: AppConfig = serde_json::from_str(&json).unwrap();
            assert_eq!(back.sort_order, order);
            assert!(back.sort_descending);
        }
    }

    #[test]
    fn all_tags_dedups_and_sorts() {
        let mut cfg = AppConfig::default();
        cfg.set_tags(Path::new("a.jpg"), vec![" 旅行 ".into(), "blue".into(), "旅行".into()]);
        cfg.set_tags(Path::new("b.jpg"), vec!["Blue".into(), "架构".into(), "  ".into()]);
        cfg.tags.entry("manual".into()).or_default().push(" 旅行 ".into());
        let all = cfg.all_tags();
        assert_eq!(all.len(), 3);
        assert!(all[0].eq_ignore_ascii_case("blue"));
        assert_eq!(&all[1..], &["旅行".to_string(), "架构".to_string()]);
    }

    #[test]
    fn per_format_in_app_toggle_and_serde_defaults() {
        let legacy: AppConfig = serde_json::from_str("{}").unwrap();
        assert!(legacy.is_format_enabled_in_app("ai"));
        assert!(legacy.is_format_enabled_in_app(".PSD"));
        assert!(legacy.disabled_in_app_exts.is_empty());

        let mut cfg = AppConfig::default();
        cfg.set_format_enabled_in_app(".AI", false);
        assert!(!cfg.is_format_enabled_in_app("ai"));
        assert!(!cfg.is_format_enabled_in_app(".Ai"));
        assert!(cfg.is_format_enabled_in_app("psd"));
        assert!(cfg.disabled_in_app_exts.contains("ai"));
        assert!(!cfg.disabled_in_app_exts.contains(".AI"));

        cfg.set_format_enabled_in_app("aI", true);
        assert!(cfg.is_format_enabled_in_app("ai"));
        assert!(!cfg.disabled_in_app_exts.contains("ai"));

        cfg.set_format_enabled_in_app(".pdf", false);
        let back: AppConfig = serde_json::from_str(&serde_json::to_string(&cfg).unwrap()).unwrap();
        assert!(!back.is_format_enabled_in_app("PDF"));
    }

    #[test]
    fn corrupted_config_is_backed_up_before_default_fallback() {
        let dir = std::env::temp_dir().join(format!(
            "kakaview-cfg-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.json");
        let broken = "{ \"favorites\": [\"C:\\\\a.jpg\"], broken";
        std::fs::write(&path, broken).unwrap();

        let loaded = AppConfig::load_from(&path);
        assert_eq!(loaded.favorites, AppConfig::default().favorites);
        let backups: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .filter(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with("config.json.bad-")
            })
            .collect();
        assert_eq!(backups.len(), 1);
        assert_eq!(std::fs::read_to_string(backups[0].path()).unwrap(), broken);

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn save_to_atomically_replaces_existing_config() {
        let dir = std::env::temp_dir().join(format!(
            "kakaview-cfg-save-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.json");
        std::fs::write(&path, "old").unwrap();

        let mut cfg = AppConfig::default();
        cfg.favorites.insert("C:\\pics\\猫咪.png".into());
        cfg.save_to(&path);

        let loaded = AppConfig::load_from(&path);
        assert!(loaded.favorites.contains("C:\\pics\\猫咪.png"));
        let leftovers: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty());

        std::fs::remove_dir_all(&dir).ok();
    }

    fn unique_temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "kakaview-cfg-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// 回归保护：库单测构建里默认配置路径必须落在临时目录，
    /// 不得等于正式路径（`config_dir()` 解析出的用户/隔离配置）。
    #[test]
    fn lib_test_config_path_is_redirected_to_temp_dir() {
        let path = config_path();
        assert!(path.starts_with(std::env::temp_dir()));
        assert_ne!(path, config_dir().join("config.json"));
    }

    /// 默认 `save()` / `load()` 在库单测构建里都走测试专用临时路径。
    #[test]
    fn default_config_save_and_load_use_test_path() {
        let path = test_config_path();
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
        let mut cfg = AppConfig::default();
        cfg.push_recent(Path::new(r"D:\pics\isolated.png"));
        cfg.save();

        let loaded = AppConfig::load();
        assert_eq!(loaded.recents, vec![r"D:\pics\isolated.png".to_string()]);

        std::fs::remove_dir_all(path.parent().unwrap()).ok();
    }

    /// 异步保存合并 + `Drop` 等待收尾：最后一次提交的内容必须完整落盘。
    #[test]
    fn config_saver_drop_flushes_latest_to_test_config_path() {
        let path = test_config_path();
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
        let saver = ConfigSaver::new();
        let mut first = AppConfig::default();
        first.push_recent(Path::new(r"D:\pics\first.png"));
        saver.submit(&first);
        let mut second = AppConfig::default();
        second.push_recent(Path::new(r"D:\pics\second.png"));
        saver.submit(&second);
        drop(saver);

        let loaded = AppConfig::load_from(&path);
        assert_eq!(loaded.recents, vec![r"D:\pics\second.png".to_string()]);

        std::fs::remove_dir_all(path.parent().unwrap()).ok();
    }

    /// 后台线程创建失败时的同步回退必须写进同一个写入目标，而不是默认正式路径。
    #[test]
    fn config_saver_without_worker_writes_synchronously_to_writer_target() {
        let dir = unique_temp_dir("sync");
        let path = dir.join("config.json");
        let write_path = path.clone();
        let saver = ConfigSaver {
            pending: Arc::new((Mutex::new(PendingConfig::default()), Condvar::new())),
            write: Arc::new(move |cfg: &AppConfig| cfg.save_to(&write_path)),
            worker: None,
        };
        let mut cfg = AppConfig::default();
        cfg.push_recent(Path::new(r"D:\pics\sync.png"));
        saver.submit(&cfg);

        let loaded = AppConfig::load_from(&path);
        assert_eq!(loaded.recents, vec![r"D:\pics\sync.png".to_string()]);

        std::fs::remove_dir_all(&dir).ok();
    }
}
