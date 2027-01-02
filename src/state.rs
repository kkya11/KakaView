//! 查看器核心状态：列表、缓存、页面、变换与动作。
use image::ImageDecoder as _;
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use eframe::egui::{
    self, Color32, CornerRadius, Mesh, Pos2, Rect, TextureHandle, TextureOptions, Ui, Vec2, pos2,
};

use crate::browse::{self, BrowseFilter};
use crate::config::{AppConfig, CanvasBg, ConfigSaver, SortOrder};
use crate::decode::{self, DecodedImage as DecodedFull, FileKind};
use crate::file_ops::{self, ExportFormat};
use crate::worker::{DecodePool, FileStamp, JobKey, JobOutput};

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ImageKey {
    pub path: PathBuf,
    pub page: usize,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ThumbKey {
    pub path: PathBuf,
    pub page: usize,
}

pub struct CurrentImage {
    pub key: ImageKey,
    pub texture: TextureHandle,
    pub meta: crate::decode::FileMeta,
    pub kind: FileKind,
    pub provisional: bool,
    pub logical_size: Option<(f32, f32)>,
}

impl CurrentImage {
    pub fn display_base_size(&self) -> Vec2 {
        if let Some((w, h)) = self.logical_size {
            return Vec2::new(w, h);
        }
        if self.provisional && self.meta.width > 0 && self.meta.height > 0 {
            Vec2::new(self.meta.width as f32, self.meta.height as f32)
        } else {
            let [w, h] = self.texture.size();
            Vec2::new(w as f32, h as f32)
        }
    }
}

fn view_is_svg(view: Option<&CurrentImage>, key: &ImageKey) -> bool {
    view.is_some_and(|v| v.key == *key && v.kind == FileKind::Svg)
}

struct PendingImage {
    key: ImageKey,
    texture: TextureHandle,
    meta: crate::decode::FileMeta,
    kind: FileKind,
    corners: [Pos2; 4],
}

struct PrefetchedFit {
    key: ImageKey,
    stamp: Option<FileStamp>,
    rgba: Arc<image::RgbaImage>,
    meta: crate::decode::FileMeta,
    fit_scale: f32,
}

struct ThumbFilterCache {
    exts_dirty: bool,
    exts: Vec<String>,
    tags: Vec<String>,
    tags_rev: u64,
}

struct CachedImage {
    key: ImageKey,
    texture: TextureHandle,
    meta: crate::decode::FileMeta,
    drag_preview: Arc<image::RgbaImage>,
}

struct RasterDetail {
    key: ImageKey,
    x: u32,
    y: u32,
    texture: TextureHandle,
}

const FULL_CACHE_BYTES: usize = 256 * 1024 * 1024;
const THUMB_RETRY_DELAYS: [Duration; 3] = [
    Duration::from_secs(2),
    Duration::from_secs(10),
    Duration::from_secs(10),
];
const MAX_THUMB_FAILURES: usize = 256;
const HI_RES_MIN_INTERVAL: Duration = Duration::from_millis(250);
const MAX_THUMB_TEXTURES: usize = 256;
/// 隔多久检查一次最近文件里有没有已经不在磁盘上的条目。
const RECENTS_PRUNE_INTERVAL: Duration = Duration::from_secs(30);

/// toast 的种类：普通提示 / 成功 / 错误。错误提示停留更久（见 `Toast::duration_secs`）。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ToastKind {
    Info,
    Success,
    Error,
}

/// 普通与成功提示的显示时长（秒），与 main.rs `draw_toast` 的 `HOLD` 一致。
pub const TOAST_SECS: f32 = 2.2;
/// 错误提示的显示时长（秒）：失败原因不能一闪而过。
/// 与 main.rs `draw_toast` 的 `HOLD_ERROR` 一致。
pub const TOAST_ERROR_SECS: f32 = 5.0;

#[derive(Clone)]
pub struct Toast {
    pub text: String,
    pub accent: bool,
    pub kind: ToastKind,
    pub created: Instant,
}

impl Toast {
    /// 建议显示时长（秒）。main.rs `draw_toast` 用它决定何时淡出。
    pub fn duration_secs(&self) -> f32 {
        match self.kind {
            ToastKind::Error => TOAST_ERROR_SECS,
            ToastKind::Info | ToastKind::Success => TOAST_SECS,
        }
    }

    pub fn is_error(&self) -> bool {
        self.kind == ToastKind::Error
    }
}

/// PNG 导出后台线程回传给 UI 线程的结果。
enum ExportEvent {
    /// 解码 + 旋转翻转完成，等待用户确认尺寸
    Prepared {
        target: PathBuf,
        image: image::RgbaImage,
        native_dims: (u32, u32),
    },
    /// 解码失败
    PrepareFailed(String),
    /// 已写盘
    Saved {
        name: String,
        target: PathBuf,
        width: u32,
        height: u32,
        refresh_current: bool,
    },
    QuickSaved { name: String },
    /// 写盘失败
    SaveFailed(String),
    /// 旋转结果覆盖保存回原文件完成
    InPlaceSaved {
        path: PathBuf,
        backup: Option<PathBuf>,
        result: Result<(), String>,
    },
}

enum BatchExportEvent {
    Progress { done: usize, total: usize, label: String },
    Finished { ok: usize, total: usize, first_error: Option<String> },
}

enum UndoEntry {
    Recycle(Vec<PathBuf>),
    Overwrite { target: PathBuf, backup: PathBuf },
    Rename { from: PathBuf, to: PathBuf },
}

/// 一次后台枚举/传入路径收集到的文件列表及其修改时间+长度属性（均不在主线程读盘获取）。
#[derive(Clone, Debug, Default)]
pub struct DirScanSnapshot {
    pub files: Vec<PathBuf>,
    pub stamps: HashMap<String, Option<FileStamp>>,
}

impl DirScanSnapshot {
    pub fn from_paths(paths: Vec<PathBuf>) -> Self {
        let stamps = paths
            .iter()
            .map(|p| (norm_key(p), crate::worker::file_stamp(p)))
            .collect();
        Self { files: paths, stamps }
    }
}

/// 目录/多路径列表在后台枚举完成后回传。
#[derive(Clone, Debug)]
enum DirScanMode {
    SingleSibling { target: PathBuf },
    OpenFolder,
    OpenPaths,
    RefreshDirectory { dir: PathBuf },
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ActiveOpenKind {
    Folder,
    Paths,
}

/// 后台目录枚举结果。`Ok` 也可能携带部分失败：
/// - `retain`：无法确认类型的具体条目路径，刷新时保留同名旧项
/// - `retain_all_old`：枚举过程不完整，刷新时保留该目录全部旧项
/// - `warning`：需要提示用户的部分失败说明
enum DirScanOutcome {
    Ok {
        scan: DirScanSnapshot,
        retain: Vec<PathBuf>,
        retain_all_old: bool,
        warning: Option<String>,
    },
    Err(String),
}

struct DirectoryScanEvent {
    scan_gen: u64,
    mode: DirScanMode,
    outcome: DirScanOutcome,
}

/// 活动目录刷新：与发起时的扫描代次、目标目录一一对应，只有匹配事件才结算它。
struct ActiveDirRefresh {
    scan_gen: u64,
    dir: PathBuf,
}

impl ActiveDirRefresh {
    fn matches(&self, scan_gen: u64, dir: &Path) -> bool {
        self.scan_gen == scan_gen && norm_key(&self.dir) == norm_key(dir)
    }
}

/// 目录扫描会话状态（代次、活动打开/补扫/刷新任务、结果通道）：
/// 活动任务字段是唯一来源，忙状态与在途计数均由它推导；
/// 这些状态有共同生命周期（每次代次推进一起复位），统一由此结构维护，避免多处分散赋值。
struct DirScanTracker {
    scan_gen: u64,
    open_kind: Option<ActiveOpenKind>,
    sibling_target: Option<PathBuf>,
    active_refresh: Option<ActiveDirRefresh>,
    done_rx: mpsc::Receiver<DirectoryScanEvent>,
    done_tx: mpsc::Sender<DirectoryScanEvent>,
    #[cfg(test)]
    fail_spawn: bool,
}

impl DirScanTracker {
    fn new() -> Self {
        let (done_tx, done_rx) = mpsc::channel();
        Self {
            scan_gen: 0,
            open_kind: None,
            sibling_target: None,
            active_refresh: None,
            done_rx,
            done_tx,
            #[cfg(test)]
            fail_spawn: false,
        }
    }

    fn pending(&self) -> usize {
        usize::from(self.open_kind.is_some())
            + usize::from(self.sibling_target.is_some())
            + usize::from(self.active_refresh.is_some())
    }

    fn open_inflight(&self) -> bool {
        self.open_kind.is_some()
    }

    /// 推进代次并复位当前代次绑定的打开、补扫与刷新活动状态。
    fn begin_generation(&mut self) -> u64 {
        self.scan_gen = self.scan_gen.wrapping_add(1);
        self.open_kind = None;
        self.sibling_target = None;
        self.active_refresh = None;
        self.scan_gen
    }

    fn mark_open_started(&mut self) -> u64 {
        self.mark_open_started_as(ActiveOpenKind::Folder)
    }

    fn mark_open_paths_started(&mut self) -> u64 {
        self.mark_open_started_as(ActiveOpenKind::Paths)
    }

    fn mark_open_started_as(&mut self, kind: ActiveOpenKind) -> u64 {
        let scan_gen = self.begin_generation();
        self.open_kind = Some(kind);
        scan_gen
    }

    fn mark_refresh_started(&mut self, dir: &Path) -> u64 {
        let scan_gen = self.begin_generation();
        self.active_refresh = Some(ActiveDirRefresh {
            scan_gen,
            dir: dir.to_path_buf(),
        });
        scan_gen
    }

    /// 单图打开已先 `set_files` 推进代次：在当前代次登记同目录补扫任务。
    fn mark_sibling_started(&mut self, target: &Path) -> u64 {
        self.sibling_target = Some(target.to_path_buf());
        self.scan_gen
    }

    /// 校验并结算一次完成事件：代次不符返回 false（不触碰当前活动任务）。
    /// 计数按事件类型核对：刷新事件只结算匹配的 `active_refresh`（避免未登记刷新多扣计数），
    /// 打开事件释放对应 `open_kind`，补扫事件结算匹配目标的 `sibling_target`。
    fn accept_event(&mut self, event: &DirectoryScanEvent) -> bool {
        if event.scan_gen != self.scan_gen {
            return false;
        }
        match &event.mode {
            DirScanMode::RefreshDirectory { dir } => {
                if !self
                    .active_refresh
                    .as_ref()
                    .is_some_and(|a| a.matches(event.scan_gen, dir))
                {
                    return false;
                }
                self.active_refresh = None;
            }
            DirScanMode::OpenFolder => {
                if self.open_kind != Some(ActiveOpenKind::Folder) {
                    return false;
                }
                self.open_kind = None;
            }
            DirScanMode::OpenPaths => {
                if self.open_kind != Some(ActiveOpenKind::Paths) {
                    return false;
                }
                self.open_kind = None;
            }
            DirScanMode::SingleSibling { target } => {
                let Some(expected) = self.sibling_target.as_ref() else {
                    return false;
                };
                if norm_key(expected) != norm_key(target) {
                    return false;
                }
                self.sibling_target = None;
            }
        }
        true
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ThumbStripMode {
    Files,
    Pages,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PngExportSizeMode {
    Original,
    Percent,
    Width,
    Height,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PngExportPercent {
    P25,
    P50,
    P75,
    Custom,
}

pub struct ViewerState {
    pub config: AppConfig,
    pub pool: DecodePool,
    config_saver: ConfigSaver,

    pub files: Vec<PathBuf>,
    pub all_files: Vec<PathBuf>,
    pub browse_filter: BrowseFilter,
    pub search_query: String,
    pub slideshow_active: bool,
    pub slideshow_last_tick: Instant,
    pub rename_target: Option<PathBuf>,
    pub rename_text: String,
    pub pdf_password_target: Option<PathBuf>,
    pub pdf_password_input: String,
    pub pdf_password_wrong: bool,
    pdf_password_attempted: bool,
    hi_res_tx: mpsc::Sender<(ImageKey, Option<FileStamp>, Result<DecodedFull, String>)>,
    hi_res_rx: mpsc::Receiver<(ImageKey, Option<FileStamp>, Result<DecodedFull, String>)>,
    hi_res_last_req: Option<(ImageKey, u32, Instant)>,
    hi_res_logical_size: Option<(f32, f32)>,
    hi_res_inflight: Option<(ImageKey, u32)>,
    hi_res_blocked_above: HashMap<(PathBuf, usize), u32>,
    hi_res_failed_at: HashMap<(PathBuf, usize), Instant>,
    raster_detail_tx: mpsc::Sender<(u64, ImageKey, Option<FileStamp>, Result<crate::fast_preview::RasterRegion, String>)>,
    raster_detail_rx: mpsc::Receiver<(u64, ImageKey, Option<FileStamp>, Result<crate::fast_preview::RasterRegion, String>)>,
    raster_detail_inflight: Option<(u64, ImageKey)>,
    raster_detail_serial: u64,
    raster_detail_last_req: Option<(ImageKey, Instant)>,
    raster_detail: Option<RasterDetail>,
    raster_detail_failed: Option<ImageKey>,
    pixels_per_point: f32,
    pub rotate_save_confirm: bool,
    pub current_idx: Option<usize>,
    navigation_dir: i8,
    pub page: usize,
    pub page_count: usize,
    pub goto_page_text: String,
    pub goto_page_open: bool,
    /// 多选文件路径集合（Ctrl/Shift 点击缩略图或 Ctrl+A 选择）
    pub multi_selected: std::collections::HashSet<PathBuf>,
    pub batch_progress: Option<(usize, usize, String)>,
    pub show_undo_hint: bool,
    pub pending_delete_paths: Vec<PathBuf>,
    pending_delete_stamps: HashMap<String, FileStamp>,
    pub rotate_save_in_progress: bool,

    pub kind: Option<FileKind>,
    pub meta: crate::decode::FileMeta,
    pub view: Option<CurrentImage>,

    full_cache: VecDeque<CachedImage>,
    drag_preview: Option<Arc<image::RgbaImage>>,
    pub thumb_textures: HashMap<ThumbKey, Option<TextureHandle>>,
    thumb_dimensions: HashMap<ThumbKey, (u32, u32)>,
    /// 缩略图最近一次加载失败（与"尚未加载"区分；重试提交后清除）
    thumb_failed: HashSet<ThumbKey>,
    thumb_failures: HashMap<JobKey, Instant>,
    thumb_fail_counts: HashMap<JobKey, u8>,
    thumb_lru: VecDeque<ThumbKey>,
    thumb_lru_pending: Vec<ThumbKey>,
    thumb_lru_frame: u64,
    thumb_lookup_scratch: std::cell::RefCell<ThumbKey>,
    thumb_filter_cache: std::cell::RefCell<ThumbFilterCache>,
    prefetched_fits: VecDeque<PrefetchedFit>,
    pub pdf_page_count_hint: HashMap<PathBuf, usize>,
    gif_frames: Vec<crate::decode::GifFrame>,
    pub gif_frame_idx: usize,
    gif_last_advance: Instant,

    pub zoom: f32,
    pub target_zoom: f32,
    pub offset: Vec2,
    pub target_offset: Vec2,
    pub fit_mode: bool,
    pub angle_deg: f32,
    pub target_angle_deg: f32,
    pub flip_h: bool,
    pub flip_v: bool,
    pub flip_anim_h: f32,
    pub flip_anim_v: f32,

    pending_image: Option<PendingImage>,
    last_drawn_corners: Option<[Pos2; 4]>,
    pub reduce_motion: bool,
    pub loading_since: Instant,

    pub canvas_bg: CanvasBg,
    pub info_open: bool,
    pub thumb_open: bool,
    /// 筛选结果为 0 时仍保留在画布上显示的当前图片（仅用于维持画面，不属于筛选列表）
    pub pinned_filter_view: Option<PathBuf>,
    pub thumb_mode: ThumbStripMode,
    pub move_drag_mode: bool, // 平移优先时长按拎图，拎图优先时按住空格拖动平移
    pub toolbar_pinned: bool, // 顶栏按钮：固定底部工具栏（记住上次的选择）
    pub toolbar_reserve: f32, // 覆盖式工具栏不占布局空间，当前固定为 0
    pub bottom_reserve: f32,  // 底部缩略图栏可见时为画面底部预留的空间（逻辑像素）
    pub panning_active: bool, // 左/中/右键正在平移画布（1:1 零延迟）
    pub suppress_drag_until_release: bool,
    /// 按住画布左键的起始时刻与起始坐标（用于长按拿起反馈 + 拖出触发）
    pub press_started: Option<(Instant, egui::Pos2)>,
    pub lift_active: bool,
    pub lift_amount: f32, // 0..1 拿起视觉反馈动画插值
    pub post_ole_release_pending: bool,
    pub show_menu: bool,
    pub show_help: bool,
    pub png_export_target: Option<PathBuf>,
    pub png_export_source: Option<image::RgbaImage>,
    /// 导出源的真实原始像素尺寸（显示在导出弹窗「原始尺寸」中，而非截断后的像素缓冲尺寸）
    pub png_export_native_dims: Option<(u32, u32)>,
    /// 导出用的原图正在后台解码（此时尺寸对话框还没弹出）
    pub png_export_preparing: bool,
    pub png_export_format: ExportFormat,
    pub png_export_jpeg_quality: u8,
    pub png_export_size_mode: PngExportSizeMode,
    pub png_export_percent: PngExportPercent,
    pub png_export_custom_percent: u32,
    pub png_export_width: u32,
    pub png_export_height: u32,
    pub toast: Option<Toast>,
    pub error: Option<String>,
    pub loading: bool,
    pub context_menu_path: Option<PathBuf>,
    pub paste_counter: u64,
    pub pan_velocity: Vec2,
    pub engine: crate::view_engine::ViewEngine,
    meta_light_tx: mpsc::Sender<(u64, PathBuf, usize, Option<FileStamp>, Result<(crate::decode::FileMeta, usize), String>)>,
    meta_light_rx: mpsc::Receiver<(u64, PathBuf, usize, Option<FileStamp>, Result<(crate::decode::FileMeta, usize), String>)>,
    meta_light_req_tx: Option<mpsc::Sender<(u64, PathBuf, usize, FileKind, Option<egui::Context>)>>,
    meta_light_worker: Option<std::thread::JoinHandle<()>>,
    meta_light_latest_seq: std::sync::Arc<std::sync::atomic::AtomicU64>,
    meta_light_seq: u64,
    meta_light_active_seq: u64,
    meta_light_inflight: Option<(PathBuf, usize)>,
    pub lock_zoom: bool,
    pub birdseye_open: bool,
    pub last_engine_sync: Option<(PathBuf, usize)>,
    /// 本次左键按压是否已经判定为“平移”或“拎图”（手势一旦锁定，本次按压内不再切换）
    pub gesture_latched_pan: bool,
    pub gesture_latched_lift: bool,
    pub focus_thumb_search: bool,
    /// 变换提示 HUD（缩放百分比 / 旋转 / 翻转）最近触发时刻，用于短暂停留后淡出
    pub hud_last_action: Option<Instant>,
    pub meta_dirty: bool,
    last_canvas_rect: Option<Rect>,
    dir_scan: DirScanTracker,
    recents_prune_tx: mpsc::Sender<Vec<String>>,
    recents_prune_rx: mpsc::Receiver<Vec<String>>,
    recents_prune_inflight: bool,

    /// 已写入 config 的面板开关快照（只在变化时落盘）
    persisted_ui_state: (bool, bool, bool, bool),
    /// 上次清理失效最近文件的时刻
    last_recents_prune: Instant,
    /// 后台复制图片的完成结果
    copy_done_rx: mpsc::Receiver<Result<(), String>>,
    copy_done_tx: mpsc::Sender<Result<(), String>>,
    /// 后台 PNG 导出的完成结果
    export_done_rx: mpsc::Receiver<ExportEvent>,
    export_done_tx: mpsc::Sender<ExportEvent>,
    /// 单文件打开不阻塞首帧，兄弟文件列表在后台补齐。
    /// 已接受文件快照（norm_key → 属性；None 表示属性未知/缺失）：
    /// 同时服务于排序属性缓存、预取大小判断、刷新同名变更对比与同路径旧结果过滤（单一来源）。
    file_snapshots: HashMap<String, Option<browse::FileProps>>,
    /// 当前图因刷新发生变化后，等待首个与磁盘版本一致的异步结果。
    pending_current_reload: HashSet<String>,
    undo_stack: VecDeque<UndoEntry>,
    selection_anchor: Option<usize>,
    loading_retry_key: Option<ImageKey>,
    loading_retry_count: u8,
    cancelled_password_paths: HashSet<String>,
    thumb_password_failed: HashSet<JobKey>,
    batch_export_rx: mpsc::Receiver<BatchExportEvent>,
    batch_export_tx: mpsc::Sender<BatchExportEvent>,
    /// 后台任务完成时用来请求重绘
    ui_ctx: Option<egui::Context>,
}

impl ViewerState {
    pub fn new(config: AppConfig) -> Self {
        let config = config;
        let canvas_bg = config.canvas_bg;
        // 面板开关跟随上次退出时的样子（首次启动：工具栏固定显示，其余面板收起）
        let toolbar_pinned = config.toolbar_pinned;
        let move_drag_mode = config.move_drag_mode;
        let info_open = config.info_open;
        let thumb_open = config.thumb_open;
        let (copy_done_tx, copy_done_rx) = mpsc::channel();
        let (export_done_tx, export_done_rx) = mpsc::channel();
        let (hi_res_tx, hi_res_rx) = mpsc::channel();
        let (raster_detail_tx, raster_detail_rx) = mpsc::channel();
        let (meta_light_tx, meta_light_rx) = mpsc::channel();
        let (recents_prune_tx, recents_prune_rx) = mpsc::channel();
        let (batch_export_tx, batch_export_rx) = mpsc::channel();
        let mut st = Self {
            config,
            pool: DecodePool::new(4),
            config_saver: ConfigSaver::new(),
            files: Vec::new(),
            all_files: Vec::new(),
            browse_filter: BrowseFilter::default(),
            search_query: String::new(),
            slideshow_active: false,
            slideshow_last_tick: Instant::now(),
            rename_target: None,
            rename_text: String::new(),
            pdf_password_target: None,
            pdf_password_input: String::new(),
            pdf_password_wrong: false,
            pdf_password_attempted: false,
            hi_res_tx,
            hi_res_rx,
            hi_res_last_req: None,
            hi_res_logical_size: None,
            hi_res_inflight: None,
            hi_res_blocked_above: HashMap::new(),
            hi_res_failed_at: HashMap::new(),
            raster_detail_tx,
            raster_detail_rx,
            raster_detail_inflight: None,
            raster_detail_serial: 0,
            raster_detail_last_req: None,
            raster_detail: None,
            raster_detail_failed: None,
            pixels_per_point: 1.0,
            rotate_save_confirm: false,
            current_idx: None,
            navigation_dir: 1,
            page: 0,
            page_count: 1,
            goto_page_text: String::new(),
            goto_page_open: false,
            multi_selected: std::collections::HashSet::new(),
            batch_progress: None,
            show_undo_hint: false,
            pending_delete_paths: Vec::new(),
            pending_delete_stamps: HashMap::new(),
            rotate_save_in_progress: false,
            kind: None,
            meta: crate::decode::FileMeta::default(),
            view: None,
            full_cache: VecDeque::new(),
            drag_preview: None,
            thumb_textures: HashMap::new(),
            thumb_dimensions: HashMap::new(),
            thumb_failed: HashSet::new(),
            thumb_failures: HashMap::new(),
            thumb_fail_counts: HashMap::new(),
            thumb_lru: VecDeque::new(),
            thumb_lru_pending: Vec::new(),
            thumb_lru_frame: 0,
            thumb_lookup_scratch: std::cell::RefCell::new(ThumbKey {
                path: PathBuf::new(),
                page: 0,
            }),
            thumb_filter_cache: std::cell::RefCell::new(ThumbFilterCache {
                exts_dirty: true,
                exts: Vec::new(),
                tags: Vec::new(),
                tags_rev: u64::MAX,
            }),
            prefetched_fits: VecDeque::new(),
            pdf_page_count_hint: HashMap::new(),
            gif_frames: Vec::new(),
            gif_frame_idx: 0,
            gif_last_advance: Instant::now(),
            zoom: 1.0,
            target_zoom: 1.0,
            offset: Vec2::ZERO,
            target_offset: Vec2::ZERO,
            fit_mode: true,
            angle_deg: 0.0,
            target_angle_deg: 0.0,
            flip_h: false,
            flip_v: false,
            flip_anim_h: 1.0,
            flip_anim_v: 1.0,
            pending_image: None,
            last_drawn_corners: None,
            reduce_motion: false,
            loading_since: Instant::now(),
            canvas_bg,
            info_open,
            thumb_open,
            pinned_filter_view: None,
            thumb_mode: ThumbStripMode::Files,
            move_drag_mode, // true = 平移优先（左键拖动平移），false = 拎图优先（左键拎图、空格拖动平移）
            toolbar_pinned,
            toolbar_reserve: 0.0,
            bottom_reserve: 0.0,
            panning_active: false,
            suppress_drag_until_release: false,
            press_started: None,
            lift_active: false,
            lift_amount: 0.0,
            post_ole_release_pending: false,
            show_menu: false,
            show_help: false,
            png_export_target: None,
            png_export_source: None,
            png_export_native_dims: None,
            png_export_preparing: false,
            png_export_format: ExportFormat::Png,
            png_export_jpeg_quality: 92,
            png_export_size_mode: PngExportSizeMode::Original,
            png_export_percent: PngExportPercent::P50,
            png_export_custom_percent: 50,
            png_export_width: 1,
            png_export_height: 1,
            toast: None,
            error: None,
            loading: false,
            context_menu_path: None,
            paste_counter: 0,
            pan_velocity: Vec2::ZERO,
            engine: crate::view_engine::ViewEngine::new(),
            meta_light_tx,
            meta_light_rx,
            meta_light_req_tx: None,
            meta_light_worker: None,
            meta_light_latest_seq: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
            meta_light_seq: 0,
            meta_light_active_seq: 0,
            meta_light_inflight: None,
            lock_zoom: false,
            birdseye_open: false,
            last_engine_sync: None,
            gesture_latched_pan: false,
            gesture_latched_lift: false,
            focus_thumb_search: false,
            hud_last_action: None,
            meta_dirty: false,
            last_canvas_rect: None,
            dir_scan: DirScanTracker::new(),
            recents_prune_tx,
            recents_prune_rx,
            recents_prune_inflight: false,
            persisted_ui_state: (toolbar_pinned, move_drag_mode, info_open, thumb_open),
            last_recents_prune: Instant::now(),
            copy_done_rx,
            copy_done_tx,
            export_done_rx,
            export_done_tx,
            file_snapshots: HashMap::new(),
            pending_current_reload: HashSet::new(),
            undo_stack: VecDeque::new(),
            selection_anchor: None,
            loading_retry_key: None,
            loading_retry_count: 0,
            cancelled_password_paths: HashSet::new(),
            thumb_password_failed: HashSet::new(),
            batch_export_rx,
            batch_export_tx,
            ui_ctx: None,
        };
        st.request_recents_prune();
        spawn_paste_temp_cleanup();
        st
    }

    /// 配置异步落盘：翻页/切换文件时绝不在 UI 线程写磁盘，避免切换卡顿掉帧
    pub fn save_config_async(&self) {
        self.config_saver.submit(&self.config);
    }

    /// 每帧一次（已由 `drain_results` 代为调用，main.rs 无需额外调用）：
    /// 收后台复制 / 导出的结果并提示，把面板开关同步进 config，间隔清理失效的最近文件。
    pub fn poll_async_events(&mut self) {
        while let Ok(event) = self.dir_scan.done_rx.try_recv() {
            self.handle_dir_scan_event(event);
        }
        let mut pruned_changed = false;
        while let Ok(keep) = self.recents_prune_rx.try_recv() {
            self.recents_prune_inflight = false;
            let keep_set: HashSet<&str> = keep.iter().map(String::as_str).collect();
            let before = self.config.recents.len();
            self.config.recents.retain(|s| keep_set.contains(s.as_str()));
            pruned_changed |= self.config.recents.len() != before;
        }
        if pruned_changed {
            self.save_config_async();
        }
        while let Ok(result) = self.copy_done_rx.try_recv() {
            match result {
                Ok(()) => self.toast_success("已复制图片，到 PS 按 Ctrl+V 粘贴"),
                Err(e) => self.toast_error(format!("复制失败：{e}")),
            }
        }
        while let Ok(event) = self.export_done_rx.try_recv() {
            self.handle_export_event(event);
        }
        while let Ok(event) = self.batch_export_rx.try_recv() {
            match event {
                BatchExportEvent::Progress { done, total, label } => {
                    self.batch_progress = Some((done, total, label));
                }
                BatchExportEvent::Finished {
                    ok,
                    total,
                    first_error,
                } => {
                    self.batch_progress = None;
                    if let Some(err) = first_error {
                        self.toast_error(format!(
                            "批量导出完成：成功 {ok} / {total} 个；首个错误：{err}"
                        ));
                    } else {
                        self.toast_success(format!("批量导出完成：成功 {ok} / {total} 个"));
                    }
                }
            }
        }
        self.sync_ui_state_to_config();
        if self.last_recents_prune.elapsed() >= RECENTS_PRUNE_INTERVAL {
            self.last_recents_prune = Instant::now();
            self.request_recents_prune();
        }
    }

    /// 把面板开关同步进 config（只在变化时落盘）。main.rs 直接改字段即可，下次落盘自动带上。
    pub fn sync_ui_state_to_config(&mut self) {
        let current = (
            self.toolbar_pinned,
            self.move_drag_mode,
            self.info_open,
            self.thumb_open,
        );
        if current == self.persisted_ui_state {
            return;
        }
        self.persisted_ui_state = current;
        self.config.toolbar_pinned = current.0;
        self.config.move_drag_mode = current.1;
        self.config.info_open = current.2;
        self.config.thumb_open = current.3;
        self.save_config_async();
    }

    /// 在后台检查最近文件是否还在磁盘上，避免启动/定时检查阻塞 UI 线程。
    pub fn request_recents_prune(&mut self) {
        if self.recents_prune_inflight || self.config.recents.is_empty() {
            return;
        }
        self.recents_prune_inflight = true;
        let candidates = self.config.recents.clone();
        let tx = self.recents_prune_tx.clone();
        let ctx = self.ui_ctx.clone();
        std::thread::spawn(move || {
            let keep: Vec<String> = candidates
                .into_iter()
                .filter(|s| Path::new(s).is_file())
                .collect();
            let _ = tx.send(keep);
            if let Some(c) = ctx {
                c.request_repaint();
            }
        });
    }

    pub fn prune_missing_recents(&mut self) -> usize {
        self.request_recents_prune();
        0
    }

    #[cfg(test)]
    pub(crate) fn take_ui_disk_io_for_test(&self) -> usize {
        UI_DISK_IO_TLS.with(|c| {
            let v = c.get();
            c.set(0);
            v
        })
    }

    pub fn dir_scan_pending(&self) -> usize {
        self.dir_scan.pending()
    }

    /// 结算一次目录扫描完成事件（当前代次）。四种模式分别收尾 busy 状态并应用结果。
    fn handle_dir_scan_event(&mut self, event: DirectoryScanEvent) {
        // 过期代次/未登记刷新的事件属于已被放弃的任务，既不结算当前计数，也不动活动刷新或快照
        if !self.dir_scan.accept_event(&event) {
            return;
        }
        match event.mode {
            DirScanMode::SingleSibling { target } => match event.outcome {
                DirScanOutcome::Err(err) => {
                    self.toast_error(format!("读取同目录文件失败：{err}"));
                }
                DirScanOutcome::Ok { scan, warning, .. } => {
                    // 只有当前仍处于该单文件的临时列表时才应用结果，避免覆盖用户
                    // 在扫描期间打开的另一张图片或拖入的多文件列表。
                    let still_waiting_for_siblings = self.files.len() == 1
                        && self.files.first().is_some_and(|p| norm_key(p) == norm_key(&target))
                        && self.current_path().is_some_and(|p| norm_key(p) == norm_key(&target));
                    if !still_waiting_for_siblings {
                        return;
                    }
                    let cur_key = norm_key(&target);
                    let changed_keys = self.changed_snapshot_keys(&scan, Some(&cur_key));
                    if let Some(warning) = warning {
                        self.toast_error(format!("读取同目录文件不完整：{warning}"));
                    }
                    if scan.files.is_empty() {
                        if self.cancel_pending_delete_if_stale() {
                            self.toast_error(
                                "待删除文件已被外部修改或移除，已取消删除确认，请核对后重试",
                            );
                        }
                        return;
                    }
                    let changed_paths: Vec<PathBuf> = scan
                        .files
                        .iter()
                        .filter(|path| {
                            let key = norm_key(path);
                            changed_keys.contains(&key) && key != cur_key
                        })
                        .cloned()
                        .collect();
                    for path in &changed_paths {
                        self.invalidate_changed_path_caches(path);
                    }
                    let current_changed = changed_keys.contains(&cur_key);
                    let pending_was_cancelled = self.cancel_pending_delete_if_stale();
                    self.accept_scan_snapshot(&scan);
                    let mut all = scan.files.clone();
                    browse::sort_with_props(
                        &mut all,
                        self.config.sort_order,
                        self.config.sort_descending,
                        &self.file_snapshots,
                    );
                    self.all_files = all;
                    self.thumb_filter_cache.borrow_mut().exts_dirty = true;
                    self.apply_browse_filter(Some(&cur_key));
                    if current_changed {
                        self.reload_current_after_external_change();
                    }
                    if pending_was_cancelled {
                        self.toast_error(
                            "待删除文件已被外部修改或移除，已取消删除确认，请核对后重试",
                        );
                    }
                }
            },
            DirScanMode::OpenFolder => self.apply_open_list_result(
                "文件夹",
                "这个文件夹里没有支持的图片文件",
                event.outcome,
            ),
            DirScanMode::OpenPaths => self.apply_open_list_result(
                "所选路径",
                "没有可打开的图片文件",
                event.outcome,
            ),
            DirScanMode::RefreshDirectory { dir } => {
                match event.outcome {
                    DirScanOutcome::Err(err) => {
                        self.toast_error(format!("刷新失败：{err}；已保留上次列表和画面"));
                    }
                    DirScanOutcome::Ok {
                        scan,
                        retain,
                        retain_all_old,
                        warning,
                    } => {
                        self.apply_directory_refresh(&dir, scan, &retain, retain_all_old, warning);
                    }
                }
            }
        }
    }

    /// `OpenFolder` / `OpenPaths` 共用的打开结果收尾：释放打开忙状态，错误与部分失败保留错误提示，
    /// 只有真正没有错误/警告的空结果才显示“空目录/无文件”信息。
    fn apply_open_list_result(&mut self, label: &str, empty_msg: &str, outcome: DirScanOutcome) {
        match outcome {
            DirScanOutcome::Err(err) => {
                self.toast_error(format!("无法打开{label}：{err}"));
            }
            DirScanOutcome::Ok { scan, warning, .. } => {
                if scan.files.is_empty() {
                    match warning {
                        Some(note) => self.toast_error(format!("{label}读取不完整：{note}")),
                        None => self.toast(empty_msg),
                    }
                    return;
                }
                self.set_files_with_scan(scan, 0);
                if let Some(note) = warning {
                    self.toast_error(format!("{label}读取不完整：{note}"));
                }
            }
        }
    }

    fn snapshot_stamp(&self, path: &Path) -> Option<FileStamp> {
        self.file_snapshots
            .get(&norm_key(path))
            .copied()
            .flatten()
            .and_then(browse::FileProps::stamp)
    }

    /// 属性已知时写入；本轮属性未知（None）且已有已知基线时保留旧已知基线用于变更比对。
    fn record_snapshot_entry(map: &mut HashMap<String, Option<browse::FileProps>>, key: String, stamp: Option<FileStamp>) {
        match stamp {
            Some(st) => {
                map.insert(key, Some(browse::FileProps::from_stamp(st)));
            }
            None => {
                if !map.get(&key).is_some_and(|v| v.is_some()) {
                    map.insert(key, None);
                }
            }
        }
    }

    /// 把一次后台/同步扫描接受的属性写入快照（单一 map 同步驱动排序属性与变更对比）。
    fn accept_scan_snapshot(&mut self, scan: &DirScanSnapshot) {
        for (k, stamp) in &scan.stamps {
            Self::record_snapshot_entry(&mut self.file_snapshots, k.clone(), *stamp);
        }
    }

    fn changed_snapshot_keys(
        &self,
        scan: &DirScanSnapshot,
        current_key: Option<&str>,
    ) -> HashSet<String> {
        let mut changed = HashSet::new();
        for (key, stamp) in &scan.stamps {
            let had_snapshot = self.file_snapshots.contains_key(key);
            let before = self
                .file_snapshots
                .get(key)
                .copied()
                .flatten()
                .and_then(browse::FileProps::stamp);
            let is_current = current_key == Some(key.as_str());
            match (before, stamp) {
                (Some(previous), Some(next)) if previous != *next => {
                    changed.insert(key.clone());
                }
                (_, Some(_)) if before.is_none() && (had_snapshot || is_current) => {
                    changed.insert(key.clone());
                }
                (_, None) if is_current => {
                    changed.insert(key.clone());
                }
                _ => {}
            }
        }
        if let Some(key) = current_key
            && !scan.stamps.contains_key(key)
        {
            changed.insert(key.to_string());
        }
        changed
    }

    fn accepted_delete_stamps(&self, paths: &[PathBuf]) -> Option<HashMap<String, FileStamp>> {
        let mut stamps = HashMap::with_capacity(paths.len());
        for path in paths {
            let key = norm_key(path);
            let stamp = self
                .file_snapshots
                .get(&key)
                .copied()
                .flatten()
                .and_then(browse::FileProps::stamp)?;
            if crate::worker::file_stamp(path) != Some(stamp) {
                return None;
            }
            stamps.insert(key, stamp);
        }
        Some(stamps)
    }

    fn delete_stamps_match_current(
        &self,
        paths: &[PathBuf],
        expected: &HashMap<String, FileStamp>,
    ) -> bool {
        paths.iter().all(|path| {
            let key = norm_key(path);
            expected.get(&key).is_some_and(|stamp| {
                self.file_snapshots
                    .get(&key)
                    .copied()
                    .flatten()
                    .and_then(browse::FileProps::stamp)
                    == Some(*stamp)
                    && crate::worker::file_stamp(path) == Some(*stamp)
            })
        })
    }

    fn cancel_pending_delete_if_stale(&mut self) -> bool {
        if self.pending_delete_paths.is_empty()
            || self.delete_stamps_match_current(
                &self.pending_delete_paths,
                &self.pending_delete_stamps,
            )
        {
            return false;
        }
        self.cancel_pending_delete();
        true
    }

    fn establish_baseline_for_paths(&mut self, paths: &[PathBuf]) {
        for p in paths {
            let k = norm_key(p);
            if self.file_snapshots.contains_key(&k) {
                continue;
            }
            let st = crate::worker::file_stamp(p);
            self.file_snapshots.insert(k, st.map(browse::FileProps::from_stamp));
        }
    }

    /// 解码/元数据结果是否仍对应已接受的文件版本。异步结果不能推进扫描基线。
    /// - 快照记录为属性未知（Some(None)）：结果的 stamp 也为 None 且磁盘当前仍不可读（file_stamp=None）时放行，
    ///   让失败/错误结果及时收尾 `loading`，不靠 2.5s watchdog。
    /// - 无快照：属性未知（stamp=None）一律不放行，避免不可读旧结果被收下。
    fn stamp_matches_accepted(&mut self, path: &Path, stamp: Option<FileStamp>) -> bool {
        let key = norm_key(path);
        if self.pending_current_reload.contains(&key) {
            let accepted = stamp.is_some() && crate::worker::file_stamp(path) == stamp;
            if accepted {
                self.file_snapshots
                    .insert(key.clone(), stamp.map(browse::FileProps::from_stamp));
                self.pending_current_reload.remove(&key);
            }
            return accepted;
        }
        let known = self.file_snapshots.get(&key).copied();
        if let Some(Some(props)) = known {
            let accepted = props.stamp();
            return accepted.is_some()
                && stamp == accepted
                && crate::worker::file_stamp(path) == accepted;
        }
        stamp.is_none() && matches!(known, Some(None)) && crate::worker::file_stamp(path).is_none()
    }

    /// 统一派发后台目录扫描任务；线程创建失败时在当前代次内同步按失败事件收尾，
    /// 释放打开/刷新忙状态并提示错误，保证下一次可以重新发起。
    fn spawn_dir_scan_task<F>(&mut self, mode: DirScanMode, scan_gen: u64, work: F)
    where
        F: FnOnce() -> DirScanOutcome + Send + 'static,
    {
        let tx = self.dir_scan.done_tx.clone();
        let repaint = self.ui_ctx.clone();
        let mode_for_thread = mode.clone();
        #[cfg(test)]
        let fail_spawn = self.dir_scan.fail_spawn;
        #[cfg(not(test))]
        let fail_spawn = false;
        if !fail_spawn {
            let spawned = std::thread::Builder::new()
                .name("kakaview-dir-scan".into())
                .spawn(move || {
                    let outcome = work();
                    let _ = tx.send(DirectoryScanEvent {
                        scan_gen,
                        mode: mode_for_thread,
                        outcome,
                    });
                    if let Some(ctx) = repaint {
                        ctx.request_repaint();
                    }
                });
            if let Err(err) = spawned {
                self.handle_dir_scan_event(DirectoryScanEvent {
                    scan_gen,
                    mode,
                    outcome: DirScanOutcome::Err(format!("无法创建扫描线程：{err}")),
                });
            }
            return;
        }
        self.handle_dir_scan_event(DirectoryScanEvent {
            scan_gen,
            mode,
            outcome: DirScanOutcome::Err("无法创建扫描线程（测试注入）".into()),
        });
    }

    fn handle_export_event(&mut self, event: ExportEvent) {
        match event {
            ExportEvent::Prepared {
                target,
                image,
                native_dims,
            } => {
                self.png_export_preparing = false;
                self.png_export_width = image.width();
                self.png_export_height = image.height();
                self.png_export_size_mode = PngExportSizeMode::Original;
                self.png_export_percent = PngExportPercent::P50;
                self.png_export_custom_percent = 50;
                self.png_export_native_dims = Some(native_dims);
                self.png_export_source = Some(image);
                self.png_export_target = Some(target);
            }
            ExportEvent::PrepareFailed(msg) => {
                self.png_export_preparing = false;
                self.toast_error(msg);
            }
            ExportEvent::Saved {
                name,
                target,
                width,
                height,
                refresh_current,
            } => {
                if refresh_current {
                    let norm = norm_key(&target);
                    if self.current_path().map(norm_key).as_deref() == Some(norm.as_str()) {
                        self.on_file_replaced_in_place(&target);
                    }
                }
                self.toast_success(format!("已导出：{name}（{width} × {height}）"));
            }
            ExportEvent::QuickSaved { name } => {
                self.png_export_preparing = false;
                self.toast_success(format!("已快速导出：{name}（保存在原图目录）"));
            }
            ExportEvent::SaveFailed(msg) => {
                self.png_export_preparing = false;
                self.toast_error(msg);
            }
            ExportEvent::InPlaceSaved {
                path,
                backup,
                result,
            } => {
                self.rotate_save_in_progress = false;
                match result {
                    Ok(()) => {
                        if let Some(backup) = backup {
                            self.push_undo(UndoEntry::Overwrite {
                                target: path.clone(),
                                backup,
                            });
                        }
                        self.on_file_replaced_in_place(&path);
                        self.toast_success("旋转结果已保存到原文件（按 Ctrl+Z 可恢复原文件）");
                    }
                    Err(e) => {
                        if let Some(backup) = backup {
                            let _ = std::fs::remove_file(backup);
                        }
                        self.toast_error(e);
                    }
                }
            }
        }
    }

    fn push_undo(&mut self, entry: UndoEntry) {
        self.undo_stack.push_back(entry);
        while self.undo_stack.len() > 20 {
            if let Some(UndoEntry::Overwrite { backup, .. }) = self.undo_stack.pop_front() {
                let still_used = self.undo_stack.iter().any(|e| {
                    matches!(e, UndoEntry::Overwrite { backup: other, .. } if other == &backup)
                });
                if !still_used {
                    let _ = std::fs::remove_file(&backup);
                }
            }
        }
        self.show_undo_hint = true;
    }

    /// 把本轮扫描结果与上次接受的快照对比并应用：
    /// - 新增/移除/同名变更/未变/属性未知在一个位置判定
    /// - 只有有效的本轮结果才更新对应目录范围的快照（保留其它目录项）
    /// - 同名变更走按路径缓存失效；当前项变更只重载一次；未变项保留缓存与浏览状态
    fn apply_directory_refresh(
        &mut self,
        dir: &Path,
        scan: DirScanSnapshot,
        retain: &[PathBuf],
        retain_all_old: bool,
        warning: Option<String>,
    ) {
        let pending_cancelled_at_start = self.cancel_pending_delete_if_stale();
        let dir_key = norm_key(dir);
        let cur_norm = self.current_path().map(norm_key);
        let old_in_dir: Vec<PathBuf> = self
            .all_files
            .iter()
            .filter(|p| p.parent().is_some_and(|parent| norm_key(parent) == dir_key))
            .cloned()
            .collect();
        let old_in_dir_keys: HashSet<String> = old_in_dir.iter().map(|p| norm_key(p)).collect();

        // 被保留的旧项（部分读取失败）本轮不更新其快照。
        let retain_keys: HashSet<String> = if retain_all_old {
            old_in_dir_keys.clone()
        } else {
            retain.iter().map(|p| norm_key(p)).collect()
        };

        // 一处判定：本轮扫描到且属性可比对的文件 -> 未变 / 同名变更；首次缺基线或本轮属性缺失的当前图
        // -> 保守重载（无法证明未变就按变更处理一次）；非当前图属性未知不失效缓存、保留已知快照基线。
        let mut changed_keys: HashSet<String> = HashSet::new();
        for (key, st) in &scan.stamps {
            let before = self
                .file_snapshots
                .get(key)
                .copied()
                .flatten()
                .and_then(browse::FileProps::stamp);
            let is_current = cur_norm.as_deref() == Some(key.as_str());
            match (before, st) {
                (Some(b), Some(n)) if b != *n => {
                    changed_keys.insert(key.clone());
                }
                (_, Some(_)) if before.is_none() && is_current => {
                    changed_keys.insert(key.clone());
                }
                (_, None) if is_current => {
                    changed_keys.insert(key.clone());
                }
                _ => {}
            }
        }

        // 合并本轮后台采集的属性：已知属性直接更新；属性未知项排序用 None（缺失规则），
        // 但状态快照保留已有已知基线（用于下次变更对比，不被一次属性未知清空）。
        let mut next_snapshots = self.file_snapshots.clone();
        for (k, st) in &scan.stamps {
            Self::record_snapshot_entry(&mut next_snapshots, k.clone(), *st);
        }
        let merged = browse::merge_directory_refresh(
            &self.all_files,
            &dir_key,
            scan.files,
            retain,
            retain_all_old,
        );
        let mut all = merged;
        browse::sort_with_props(
            &mut all,
            self.config.sort_order,
            self.config.sort_descending,
            &next_snapshots,
        );
        let alive_keys: HashSet<String> = all.iter().map(|p| norm_key(p)).collect();
        next_snapshots.retain(|k, _| alive_keys.contains(k));
        for (k, prev) in &self.file_snapshots {
            if retain_keys.contains(k) && old_in_dir_keys.contains(k) {
                next_snapshots.insert(k.clone(), *prev);
            }
        }
        self.file_snapshots = next_snapshots;
        self.all_files = all;
        self.thumb_filter_cache.borrow_mut().exts_dirty = true;
        self.pending_current_reload
            .retain(|key| alive_keys.contains(key));
        self.pool.clear_low_queue();

        // 同名变更路径逐个失效（跳过当前图，当前图在下方统一失效并重载一次）。
        let current_changed = cur_norm
            .as_deref()
            .is_some_and(|cur| changed_keys.contains(cur));
        let changed_paths: Vec<PathBuf> = self
            .all_files
            .iter()
            .filter(|p| {
                let nk = norm_key(p);
                changed_keys.contains(&nk) && cur_norm.as_deref() != Some(nk.as_str())
            })
            .cloned()
            .collect();
        for p in &changed_paths {
            self.invalidate_changed_path_caches(p);
        }
        self.apply_browse_filter(cur_norm.as_deref());
        if current_changed {
            self.reload_current_after_external_change();
        }

        // 待删确认保护：若待确认清单中有目标在本次发生变更或已不在保留列表中，整体取消确认并提示，
        // 绝不静默删减成子集让用户误以为确认的是完整清单。
        let pending_affected = !self.pending_delete_paths.is_empty()
            && self.pending_delete_paths.iter().any(|p| {
                let nk = norm_key(p);
                changed_keys.contains(&nk) || !alive_keys.contains(&nk)
            });
        if pending_affected {
            self.cancel_pending_delete();
            self.toast_error(format!(
                "待删除文件已被外部修改或移除，已取消删除确认，请核对后重试（刷新列表共 {} 个文件）",
                self.files.len()
            ));
            return;
        }
        if pending_cancelled_at_start {
            self.toast_error("待删除文件已被外部修改或移除，已取消删除确认，请核对后重试");
            return;
        }

        match warning {
            Some(note) => self.toast_error(format!(
                "列表刷新不完整：{note}（共 {} 个文件）",
                self.files.len()
            )),
            None => self.toast_success(format!("列表已刷新（共 {} 个文件）", self.files.len())),
        }
    }

    /// 按路径清理缩略图/失败记录/EXIF/引擎缓存与任务；不动其它路径或当前画面状态。
    fn invalidate_changed_path_caches(&mut self, path: &Path) {
        let nk = norm_key(path);
        self.pending_current_reload.remove(&nk);
        self.thumb_textures.retain(|k, _| norm_key(&k.path) != nk);
        self.thumb_dimensions.retain(|k, _| norm_key(&k.path) != nk);
        self.thumb_failed.retain(|k| norm_key(&k.path) != nk);
        self.thumb_lru.retain(|k| norm_key(&k.path) != nk);
        self.thumb_lru_pending.clear();
        self.pdf_page_count_hint.retain(|lp, _| norm_key(lp) != nk);
        self.thumb_failures
            .retain(|k, _| !job_key_matches_path(k, &nk));
        self.thumb_fail_counts
            .retain(|k, _| !job_key_matches_path(k, &nk));
        self.thumb_password_failed
            .retain(|k| !job_key_matches_path(k, &nk));
        self.hi_res_blocked_above
            .retain(|(hp, _), _| norm_key(hp) != nk);
        self.hi_res_failed_at
            .retain(|(hp, _), _| norm_key(hp) != nk);
        self.release_path_resources(path);
        crate::exif_meta::invalidate_path(path);
        self.pool.cancel_path(path);
        if self.current_path().is_some_and(|p| norm_key(p) == nk) {
            self.meta_dirty = true;
        }
    }

    /// 当前图被外部替换后的一次性重载：清主画面、旧动画/页码残留与预取缓存，
    /// 重置文件相关页码与旋转（保留用户当前缩放/平移视图状态），只发起一次完整加载。
    fn reload_current_after_external_change(&mut self) {
        self.invalidate_changed_path_caches_for_current();
        if let Some(path) = self.current_path().map(Path::to_path_buf) {
            self.pending_current_reload.insert(norm_key(&path));
            let norm = norm_key(&path);
            self.prefetched_fits
                .retain(|entry| norm_key(&entry.key.path) != norm);
        }
        self.view = None;
        self.pending_image = None;
        self.last_drawn_corners = None;
        self.error = None;
        self.loading_retry_key = None;
        self.loading_retry_count = 0;
        self.drag_preview = None;
        self.raster_detail = None;
        self.raster_detail_failed = None;
        self.raster_detail_inflight = None;
        self.hi_res_inflight = None;
        self.hi_res_last_req = None;
        self.hi_res_logical_size = None;
        self.hi_res_blocked_above.clear();
        self.hi_res_failed_at.clear();
        self.meta_light_inflight = None;
        self.angle_deg = 0.0;
        self.target_angle_deg = 0.0;
        self.flip_h = false;
        self.flip_v = false;
        self.gif_frames.clear();
        self.gif_frame_idx = 0;
        self.kind = self.current_path().map(decode::detect_kind);
        self.meta = crate::decode::FileMeta::default();
        self.page = 0;
        self.page_count = self
            .current_path()
            .and_then(|p| self.pdf_page_count_hint.get(p).copied())
            .unwrap_or(1)
            .max(1);
        if !self.kind.is_some_and(|k| k.supports_pages()) || self.page_count <= 1 {
            self.thumb_mode = ThumbStripMode::Files;
        }
        self.engine.clear();
        crate::region_decoder::clear_fallback_cache();
        self.last_engine_sync = None;
        self.meta_dirty = true;
        self.request_full_current();
        self.sync_engine_for_current_now();
    }

    fn invalidate_changed_path_caches_for_current(&mut self) {
        if let Some(cur) = self.current_path().map(Path::to_path_buf) {
            self.invalidate_changed_path_caches(&cur);
        }
    }

    /// 列表全集缩小后清理已不在全集里的缩略图/多选/失败记录（纯内存）。
    fn prune_caches_to_all_files(&mut self) {
        let alive_keys: HashSet<String> = self.all_files.iter().map(|p| norm_key(p)).collect();
        self.pending_current_reload
            .retain(|key| alive_keys.contains(key));
        self.thumb_textures
            .retain(|k, _| alive_keys.contains(&norm_key(&k.path)));
        self.thumb_dimensions
            .retain(|k, _| self.thumb_textures.contains_key(k));
        self.thumb_failed
            .retain(|k| alive_keys.contains(&norm_key(&k.path)));
        self.thumb_failures.retain(|k, _| match k {
            JobKey::Thumb { path, .. } => {
                alive_keys.contains(&norm_key(path))
            }
            _ => true,
        });
        self.thumb_fail_counts.retain(|k, _| match k {
            JobKey::Thumb { path, .. } => {
                alive_keys.contains(&norm_key(path))
            }
            _ => true,
        });
        self.thumb_password_failed.retain(|k| match k {
            JobKey::Thumb { path, .. } => alive_keys.contains(&norm_key(path)),
            _ => true,
        });
        self.multi_selected
            .retain(|p| alive_keys.contains(&norm_key(p)));
        self.file_snapshots
            .retain(|k, _| alive_keys.contains(k));
    }

    fn apply_browse_filter(&mut self, keep_path_key: Option<&str>) {
        let keep_key = keep_path_key
            .map(str::to_string)
            .or_else(|| self.current_path().map(|p| norm_key(p)));
        let filtered = if self.is_browse_filtered() || !self.config.disabled_in_app_exts.is_empty() {
            self.all_files
                .iter()
                .filter(|path| {
                    (ext_enabled_for_path(&self.config, path)
                        || keep_key.as_deref() == Some(norm_key(path).as_str()))
                        && (!self.is_browse_filtered()
                            || browse::matches_filter(
                                path,
                                &self.browse_filter,
                                &self.search_query,
                                &self.config,
                            ))
                })
                .cloned()
                .collect()
        } else {
            self.all_files.clone()
        };
        let filtered_keys: Vec<String> = filtered.iter().map(|p| norm_key(p)).collect();
        let mut index_by_key: HashMap<&str, usize> = HashMap::with_capacity(filtered.len());
        for (i, k) in filtered_keys.iter().enumerate() {
            index_by_key.entry(k.as_str()).or_insert(i);
        }
        // 实际目标：旧画面文件仍在结果里就保留它，否则回落到结果首项。
        // 不能拿“旧画面的路径”当 already_showing 的依据——结果回落到首项时
        // 两者恰好相等，会只改索引不换图，画布仍显示被筛掉的旧文件。
        let target_idx = keep_key
            .as_deref()
            .and_then(|k| index_by_key.get(k).copied())
            .or_else(|| if filtered.is_empty() { None } else { Some(0) });
        let target_key = target_idx.and_then(|i| filtered_keys.get(i).cloned());
        let new_idx = target_idx;
        let prev_display_path = self.current_path().map(Path::to_path_buf);
        let prev_display_key = prev_display_path.as_deref().map(norm_key);
        // Shift 范围选择的锚点跟着锚文件移动（排序/筛选改变位置时）
        let anchor_path = self
            .selection_anchor
            .and_then(|i| self.files.get(i))
            .cloned();
        self.files = filtered;
        // 多选：筛选只保留仍可见的显式选中项，隐藏项退出批量操作；
        // 清空筛选后由用户重新勾选
        self.multi_selected
            .retain(|p| index_by_key.contains_key(norm_key(p).as_str()));
        // 只移除不在当前全集里的缩略图纹理/失败记录，保留已加载纹理避免筛选/搜索时整面板闪烁重载
        self.prune_caches_to_all_files();
        match new_idx {
            Some(i) if !self.files.is_empty() => {
                self.pinned_filter_view = None;
                let already_showing = prev_display_key == target_key && self.error.is_none();
                if already_showing {
                    self.current_idx = Some(i);
                } else {
                    // 目标文件已变化：清掉旧索引让 select_index 走真实换图流程，
                    // 旧索引与新索引相同时也不会提前返回；仍可见的多选随后恢复
                    self.current_idx = None;
                    let retained_multi = std::mem::take(&mut self.multi_selected);
                    self.select_index(i, 0.0);
                    self.multi_selected = retained_multi;
                }
            }
            _ => {
                if self.all_files.is_empty() {
                    self.pinned_filter_view = None;
                    self.clear_current_to_home();
                } else {
                    // 搜索/筛选 0 结果：保留当前画布画面和面板，左栏显示空态与「清除筛选」
                    self.pinned_filter_view = prev_display_path;
                    self.current_idx = None;
                    self.slideshow_active = false;
                }
            }
        }
        self.selection_anchor = anchor_path
            .and_then(|p| self.files.iter().position(|q| norm_key(q) == norm_key(&p)))
            .or(self.current_idx);
    }

    pub fn refresh_browse_view(&mut self) {
        self.apply_browse_filter(None);
    }

    pub fn set_sort_order(&mut self, order: SortOrder) {
        self.config.sort_order = order;
        browse::sort_with_props(
            &mut self.all_files,
            self.config.sort_order,
            self.config.sort_descending,
            &self.file_snapshots,
        );
        self.refresh_browse_view();
        self.save_config_async();
    }

    pub fn toggle_sort_descending(&mut self) {
        self.config.sort_descending = !self.config.sort_descending;
        browse::sort_with_props(
            &mut self.all_files,
            self.config.sort_order,
            self.config.sort_descending,
            &self.file_snapshots,
        );
        self.refresh_browse_view();
        self.save_config_async();
    }

    pub fn set_search_query(&mut self, q: String) {
        if self.search_query == q {
            return;
        }
        self.search_query = q;
        self.refresh_browse_view();
    }

    pub fn clear_browse_filters(&mut self) {
        self.browse_filter = BrowseFilter::default();
        self.search_query.clear();
        self.refresh_browse_view();
    }

    pub fn is_browse_filtered(&self) -> bool {
        self.browse_filter.is_active() || !self.search_query.trim().is_empty()
    }

    pub fn set_files(&mut self, files: Vec<PathBuf>, index: usize) {
        self.set_files_with_scan(DirScanSnapshot::from_paths(files), index);
    }

    /// 用已采集属性（后台扫描）或同步补齐属性的列表替换当前文件集。
    fn set_files_with_scan(&mut self, scan: DirScanSnapshot, index: usize) {
        self.dir_scan.begin_generation();
        self.pending_current_reload.clear();
        self.pool.clear_low_queue();
        self.slideshow_active = false;
        self.browse_filter = BrowseFilter::default();
        self.search_query.clear();
        let changed_keys = self.changed_snapshot_keys(&scan, None);
        let changed_paths: Vec<PathBuf> = scan
            .files
            .iter()
            .filter(|path| changed_keys.contains(&norm_key(path)))
            .cloned()
            .collect();
        for path in &changed_paths {
            self.invalidate_changed_path_caches(path);
        }
        if self.cancel_pending_delete_if_stale() {
            self.toast_error("待删除文件已被外部修改或移除，已取消删除确认，请核对后重试");
        }
        // 首次打开/补扫建立基线：扫描已带回属性的直接复用（不读盘），仅缺失项补一次属性。
        for (k, st) in &scan.stamps {
            Self::record_snapshot_entry(&mut self.file_snapshots, k.clone(), *st);
        }
        let missing: Vec<PathBuf> = scan
            .files
            .iter()
            .filter(|p| !scan.stamps.contains_key(&norm_key(p)))
            .cloned()
            .collect();
        self.establish_baseline_for_paths(&missing);
        let mut all = scan.files;
        browse::sort_with_props(
            &mut all,
            self.config.sort_order,
            self.config.sort_descending,
            &self.file_snapshots,
        );
        let mut seen = HashSet::new();
        all.retain(|p| seen.insert(norm_key(p)));
        let target = all.get(index.min(all.len().saturating_sub(1))).map(|p| norm_key(p));
        self.all_files = all;
        self.thumb_filter_cache.borrow_mut().exts_dirty = true;
        self.files = self.all_files.clone();
        let all_keys: HashSet<String> = self.all_files.iter().map(|p| norm_key(p)).collect();
        self.thumb_textures.retain(|k, _| all_keys.contains(&norm_key(&k.path)));
        self.thumb_dimensions.retain(|k, _| self.thumb_textures.contains_key(k));
        self.file_snapshots.retain(|k, _| all_keys.contains(k));
        self.page = 0;
        self.page_count = 1;
        let idx = target
            .as_ref()
            .and_then(|k| self.files.iter().position(|p| norm_key(p) == *k))
            .unwrap_or(index)
            .min(self.files.len().saturating_sub(1));
        self.current_idx = None;
        self.multi_selected.clear();
        self.selection_anchor = Some(idx).filter(|_| !self.files.is_empty());
        self.goto_page_open = false;
        if !self.files.is_empty() {
            self.select_index(idx, 0.0);
        } else {
            self.current_idx = None;
        }
    }

    pub fn gif_frame_count(&self) -> usize {
        self.gif_frames.len()
    }

    fn current_animation_frame(&self) -> Option<Arc<image::RgbaImage>> {
        if self.gif_frames.len() <= 1 {
            return None;
        }
        self.gif_frames
            .get(self.gif_frame_idx % self.gif_frames.len())
            .map(|frame| frame.image.clone())
    }

    pub fn zoom_percent(&self, _fit_factor: f32) -> i32 {
        // 自适应模式下 target_zoom 会被绘制循环同步为 fit_factor；即时取最新值
        (self.zoom * self.pixels_per_point * 100.0)
            .round()
            .max(1.0) as i32
    }

    fn sync_pixels_per_point(&mut self, pixels_per_point: f32) {
        let pixels_per_point = pixels_per_point.max(0.5);
        let previous = self.pixels_per_point.max(0.5);
        if !self.fit_mode && (pixels_per_point - previous).abs() > 0.001 {
            let factor = previous / pixels_per_point;
            self.zoom *= factor;
            self.target_zoom *= factor;
            self.offset *= factor;
            self.target_offset *= factor;
            self.pan_velocity *= factor;
        }
        self.pixels_per_point = pixels_per_point;
    }

    pub fn set_bg(&mut self, bg: CanvasBg) {
        let bg = if bg == CanvasBg::Glass {
            CanvasBg::Ambient
        } else {
            bg
        };
        self.canvas_bg = bg;
        self.config.canvas_bg = bg;
        self.save_config_async();
    }

    pub fn toast(&mut self, text: impl Into<String>) {
        self.show_toast(text.into(), ToastKind::Info);
    }

    pub fn toast_accent(&mut self, text: impl Into<String>) {
        self.show_toast(text.into(), ToastKind::Success);
    }

    /// 成功提示（与 `toast_accent` 等价，语义更清楚）。
    pub fn toast_success(&mut self, text: impl Into<String>) {
        self.show_toast(text.into(), ToastKind::Success);
    }

    /// 错误提示：停留更久，main.rs 应配错误色与警示图标。
    pub fn toast_error(&mut self, text: impl Into<String>) {
        self.show_toast(text.into(), ToastKind::Error);
    }

    fn show_toast(&mut self, text: String, kind: ToastKind) {
        self.toast = Some(Toast {
            text,
            accent: matches!(kind, ToastKind::Success),
            kind,
            created: Instant::now(),
        });
    }

    pub fn current_path(&self) -> Option<&Path> {
        self.current_idx
            .and_then(|i| self.files.get(i))
            .map(|p| p.as_path())
            .or_else(|| self.pinned_filter_view.as_deref())
    }

    pub fn has_files(&self) -> bool {
        self.current_path().is_some()
    }

    pub fn current_image_key(&self) -> Option<ImageKey> {
        self.current_path().map(|p| ImageKey {
            path: p.to_path_buf(),
            page: self.page,
        })
    }
    pub fn open_target(&mut self, target: &Path) {
        if target.is_dir() {
            let dir = target.to_path_buf();
            let cfg = self.config.clone();
            let scan_gen = self.dir_scan.mark_open_started();
            self.toast("正在读取文件夹…");
            self.spawn_dir_scan_task(DirScanMode::OpenFolder, scan_gen, move || {
                match scan_dir_images_filtered(&dir, &cfg) {
                    Ok(scanned) => scanned.into_outcome(),
                    Err(err) => DirScanOutcome::Err(err),
                }
            });
        } else if target.is_file() {
            let cfg = self.config.clone();
            let dir = target.parent().unwrap_or_else(|| Path::new("."));
            // 先让目标图片进入解码队列并绘制首帧，再后台枚举同目录文件。
            // 显式指定打开的目标文件不受「本软件内」过滤影响，一定能打开。
            let target = target.to_path_buf();
            self.set_files(vec![target.clone()], 0);
            let scan_gen = self.dir_scan.mark_sibling_started(&target);
            let dir = dir.to_path_buf();
            self.spawn_dir_scan_task(
                DirScanMode::SingleSibling {
                    target: target.clone(),
                },
                scan_gen,
                move || match scan_dir_images_filtered(&dir, &cfg) {
                    Ok(scanned) => {
                        let warning = scanned.partial_note();
                        let mut files = scanned.files;
                        if !files.iter().any(|p| norm_key(p) == norm_key(&target)) {
                            files.push(target.clone());
                            files.sort_by(|a, b| {
                                natord::compare_ignore_case(
                                    &a.to_string_lossy(),
                                    &b.to_string_lossy(),
                                )
                            });
                        }
                        DirScanOutcome::Ok {
                            scan: DirScanSnapshot {
                                files,
                                stamps: scanned.stamps,
                            },
                            retain: scanned.unreadable,
                            retain_all_old: false,
                            warning,
                        }
                    }
                    Err(err) => DirScanOutcome::Err(err),
                },
            );
        } else {
            self.toast_error("文件不存在或已被移动");
        }
    }

    /// 来自资源管理器双击、右键「打开方式」、拖入或命令行的文件入口。
    /// 用户显式打开的文件始终正常在应用内打开；「本软件内」勾选只控制浏览文件夹时是否加载该格式。
    pub fn open_external_paths(&mut self, paths: Vec<PathBuf>) {
        self.open_paths(paths);
    }
    pub fn open_paths(&mut self, paths: Vec<PathBuf>) {
        if paths.is_empty() {
            return;
        }
        if paths.len() == 1 {
            self.open_target(&paths[0]);
            return;
        }
        let cfg = self.config.clone();
        let scan_gen = self.dir_scan.mark_open_paths_started();
        self.toast("正在读取所选文件…");
        self.spawn_dir_scan_task(DirScanMode::OpenPaths, scan_gen, move || {
            let mut expanded = Vec::new();
            let mut unreadable = Vec::new();
            let mut warnings: Vec<String> = Vec::new();
            for p in &paths {
                if p.is_dir() {
                    match scan_dir_images_filtered(p, &cfg) {
                        Ok(scanned) => {
                            if let Some(note) = scanned.partial_note() {
                                warnings.push(format!("{}：{note}", p.display()));
                            }
                            unreadable.extend(scanned.unreadable.iter().cloned());
                            expanded.extend(scanned.files);
                        }
                        Err(err) => {
                            warnings.push(err);
                        }
                    }
                } else if p.is_file() && decode::is_archive_or_folder_candidate(p) {
                    expanded.push(p.clone());
                } else if !p.exists() {
                    warnings.push(format!("路径不存在：{}", p.display()));
                }
            }
            expanded.sort_by(|a, b| {
                natord::compare_ignore_case(&a.to_string_lossy(), &b.to_string_lossy())
            });
            expanded.dedup();
            let scan = DirScanSnapshot::from_paths(expanded);
            DirScanOutcome::Ok {
                scan,
                retain: unreadable,
                retain_all_old: false,
                warning: (!warnings.is_empty()).then(|| warnings.join("；")),
            }
        });
    }

    pub fn open_samples(&mut self) {
        let mut candidates = Vec::new();
        if let Ok(exe) = std::env::current_exe() {
            if let Some(dir) = exe.parent() {
                for base in [dir.to_path_buf(), dir.join("assets")] {
                    for f in [
                        "sample-coast.jpg",
                        "sample-evening.jpg",
                        "sample-mist.jpg",
                        "sample-bamboo.jpg",
                    ] {
                        let p = base.join(f);
                        if p.is_file() && !candidates.contains(&p) {
                            candidates.push(p);
                        }
                    }
                }
            }
        }
        let manifest_assets = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("assets");
        for f in [
            "sample-coast.jpg",
            "sample-evening.jpg",
            "sample-mist.jpg",
            "sample-bamboo.jpg",
        ] {
            let p = manifest_assets.join(f);
            if p.is_file() && !candidates.contains(&p) {
                candidates.push(p);
            }
        }
        if candidates.is_empty() {
            self.toast("示例图片文件不在当前目录下");
            return;
        }
        self.set_files(candidates, 0);
    }

    pub fn remove_at(&mut self, idx: usize) {
        if idx >= self.files.len() {
            return;
        }
        let removed_path = self.files[idx].clone();
        let removed_norm = norm_key(&removed_path);
        let was_current = self.current_idx == Some(idx);
        let old_cur = self.current_idx.unwrap_or(0);
        self.files.remove(idx);
        self.all_files.retain(|p| norm_key(p) != removed_norm);
        self.multi_selected
            .retain(|p| norm_key(p) != removed_norm);
        self.thumb_textures.retain(|k, _| norm_key(&k.path) != removed_norm);
        self.thumb_dimensions.retain(|k, _| norm_key(&k.path) != removed_norm);
        self.thumb_failed.retain(|k| norm_key(&k.path) != removed_norm);
        self.thumb_failures
            .retain(|k, _| !job_key_matches_path(k, &removed_norm));
        self.thumb_fail_counts
            .retain(|k, _| !job_key_matches_path(k, &removed_norm));
        self.file_snapshots.remove(&removed_norm);
        if self.files.is_empty() {
            self.clear_current_to_home();
            return;
        }
        if was_current {
            let next_idx = idx.min(self.files.len() - 1);
            self.current_idx = None;
            self.select_index(next_idx, 0.0);
        } else if idx < old_cur {
            self.current_idx = Some(old_cur - 1);
        }
    }

    pub fn close_to_home(&mut self) {
        self.dir_scan.begin_generation();
        self.files.clear();
        self.all_files.clear();
        self.file_snapshots.clear();
        self.slideshow_active = false;
        self.rename_target = None;
        self.rotate_save_confirm = false;
        self.cancel_pending_delete();
        self.multi_selected.clear();
        self.goto_page_open = false;
        self.clear_current_to_home();
        self.error = None;
        self.info_open = false;
        self.thumb_open = false;
    }

    fn clear_current_to_home(&mut self) {
        self.current_idx = None;
        self.pending_current_reload.clear();
        self.pinned_filter_view = None;
        self.page_count = 1;
        self.page = 0;
        self.kind = None;
        self.meta = crate::decode::FileMeta::default();
        self.view = None;
        self.gif_frames.clear();
        self.thumb_mode = ThumbStripMode::Files;
        self.full_cache.clear();
        self.drag_preview = None;
        self.thumb_textures.clear();
        self.thumb_dimensions.clear();
        self.thumb_failed.clear();
        self.thumb_failures.clear();
        self.thumb_fail_counts.clear();
        self.thumb_lru.clear();
        self.pending_image = None;
        self.prefetched_fits.clear();
        self.pool.retain_fit_prefetch(|_, _| false);
        self.thumb_lru_pending.clear();
        self.last_drawn_corners = None;
        self.raster_detail = None;
        self.loading = false;
        self.offset = Vec2::ZERO;
        self.target_offset = Vec2::ZERO;
        self.pool.retain_current_full(None);
        self.engine.clear();
        crate::view_engine::release_shared_pdf_decoder();
        self.last_engine_sync = None;
    }

    fn is_engine_managed_key(&self, key: &ImageKey, kind: FileKind) -> bool {
        let is_webp = key
            .path
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("webp"));
        !is_webp
            && matches!(
                kind,
                FileKind::Raster | FileKind::Psd | FileKind::Pdf | FileKind::AiPdf | FileKind::Tiff
            )
    }

    pub fn select_index(&mut self, index: usize, dir: f32) {
        self.slideshow_last_tick = Instant::now();
        if self.files.is_empty() {
            return;
        }
        self.pinned_filter_view = None;
        let index = index % self.files.len();
        self.navigation_dir = if dir < 0.0 { -1 } else { 1 };
        self.selection_anchor = Some(index);
        self.multi_selected.clear();
        self.goto_page_open = false;
        if self.current_idx == Some(index) && self.error.is_none()
        {
            return;
        }
        self.current_idx = Some(index);
        self.pdf_password_target = None;
        self.pdf_password_input.clear();
        self.pdf_password_wrong = false;
        self.hi_res_last_req = None;
        self.hi_res_logical_size = None;
        self.page = 0;
        self.reset_transform_for_new_file();
        self.begin_image_change();
        // 立即清空上一张文件的元信息，防止新图解码完成前顶栏残留旧页数/尺寸信息
        self.meta = crate::decode::FileMeta::default();
        self.page_count = self
            .pdf_page_count_hint
            .get(&self.files[index])
            .copied()
            .unwrap_or(1)
            .max(1);
        self.error = None;

        let path = self.files[index].clone();
        let kind = decode::detect_kind(&path);
        if kind != FileKind::Psd {
        }
        self.kind = Some(kind);
        self.gif_frames.clear();
        self.gif_frame_idx = 0;

        if !kind.supports_pages() || self.page_count <= 1 {
            self.thumb_mode = ThumbStripMode::Files;
        }

        self.meta.page_count = self.page_count;
        self.hi_res_blocked_above.clear();
        self.hi_res_failed_at.clear();
        self.hi_res_inflight = None;
        self.meta_light_inflight = None;
        if !is_paste_temp_path(&path) {
            self.config.push_recent(&path);
            self.save_config_async();
        }

        self.request_full_current();
    }

    pub fn select_page(&mut self, new_page: usize, dir: f32) {
        self.slideshow_last_tick = Instant::now();
        if new_page >= self.page_count || new_page == self.page {
            return;
        }
        self.navigation_dir = if dir < 0.0 { -1 } else { 1 };
        self.page = new_page;
        self.hi_res_last_req = None;
        self.hi_res_logical_size = None;
        self.reset_transform_for_new_file();
        self.begin_image_change();
        self.error = None;
        self.request_full_current();
    }

    fn sync_engine_page_count(&mut self) {
        let kind_supports_pages = self
            .kind
            .or_else(|| self.current_path().map(decode::detect_kind))
            .is_some_and(FileKind::supports_pages);
        if !kind_supports_pages {
            return;
        }
        let Some(cur_path) = self.current_path() else {
            return;
        };
        if !self.engine.is_key_active(cur_path, self.page) {
            return;
        }
        if let Some(pc) = self.engine.current_page_count()
            && pc != self.page_count
        {
            self.record_page_count(cur_path.to_path_buf(), pc);
        }
    }

    fn record_page_count(&mut self, path: PathBuf, count: usize) {
        self.page_count = count.max(1);
        self.page = self.page.min(self.page_count - 1);
        self.meta.page_count = self.page_count;
        if let Some(view) = self.view.as_mut().filter(|view| view.key.path == path) {
            view.meta.page_count = self.page_count;
        }
        self.pdf_page_count_hint.insert(path, self.page_count);
    }

    pub fn next(&mut self) {
        self.sync_engine_page_count();
        if self.page_count > 1 && self.page + 1 < self.page_count {
            self.select_page(self.page + 1, 1.0);
            return;
        }
        self.next_file();
    }

    pub fn prev(&mut self) {
        self.sync_engine_page_count();
        if self.page_count > 1 && self.page > 0 {
            self.select_page(self.page - 1, -1.0);
            return;
        }
        self.prev_file();
    }

    pub fn next_file(&mut self) {
        self.sync_engine_page_count();
        if self.files.len() <= 1 {
            if self.has_files() {
                self.toast("当前目录只有一个文件");
            }
            return;
        }
        if let Some(cur) = self.current_idx {
            if cur + 1 < self.files.len() {
                self.select_index(cur + 1, 1.0);
            } else if self.config.loop_navigation {
                self.select_index(0, 1.0);
            } else {
                self.toast("已经是最后一张了（可在浏览菜单开启循环翻页）");
            }
        }
    }

    pub fn prev_file(&mut self) {
        self.sync_engine_page_count();
        if self.files.len() <= 1 {
            if self.has_files() {
                self.toast("当前目录只有一个文件");
            }
            return;
        }
        if let Some(cur) = self.current_idx {
            if cur > 0 {
                self.select_index(cur - 1, -1.0);
            } else if self.config.loop_navigation {
                self.select_index(self.files.len() - 1, -1.0);
            } else {
                self.toast("已经是第一张了（可在浏览菜单开启循环翻页）");
            }
        }
    }

    fn slideshow_pause_active(&self) -> bool {
        self.rename_target.is_some()
            || self.rotate_save_confirm
            || self.pdf_password_target.is_some()
            || self.png_export_target.is_some()
            || self.png_export_preparing
            || self.goto_page_open
            || self.rotate_save_in_progress
            || !self.pending_delete_paths.is_empty()
            || self.show_help
            || self.show_menu
            || self.context_menu_path.is_some()
    }

    pub fn tick_slideshow(&mut self, ctx: &egui::Context) {
        if !self.slideshow_active {
            return;
        }
        let window_unfocused = ctx.input(|i| i.viewport().focused == Some(false) || i.viewport().minimized == Some(true));
        if window_unfocused || ctx.text_edit_focused() || self.slideshow_pause_active() {
            self.slideshow_last_tick = Instant::now();
            ctx.request_repaint_after(Duration::from_millis(300));
            return;
        }
        let secs = self.config.slideshow_interval_secs.clamp(1, 3600);
        if self.slideshow_last_tick.elapsed() >= Duration::from_secs(u64::from(secs)) {
            self.slideshow_last_tick = Instant::now();
            if self.page_count > 1 && self.page + 1 < self.page_count {
                self.next_page();
            } else if self.page_count > 1 && self.files.len() <= 1 && self.config.loop_navigation {
                self.select_page(0, -1.0);
            } else if self.files.len() > 1 {
                let prev_idx = self.current_idx;
                self.next();
                if !self.config.loop_navigation && self.current_idx == prev_idx && self.page == 0 {
                    self.slideshow_active = false;
                    self.toast("已到最后一张，幻灯片放映结束");
                }
            } else if self.config.loop_navigation {
                self.select_page(0, -1.0);
            } else {
                self.slideshow_active = false;
                self.toast("幻灯片放映已结束");
            }
            ctx.request_repaint();
        }
        ctx.request_repaint_after(Duration::from_millis(250));
    }

    pub fn toggle_slideshow(&mut self, ctx: &egui::Context) {
        self.slideshow_active = !self.slideshow_active;
        self.slideshow_last_tick = Instant::now();
        if self.slideshow_active {
            self.toast_accent(format!("幻灯片放映中 · 每 {} 秒一张（按 Esc 或 F5 停止）", self.config.slideshow_interval_secs));
        } else {
            self.toast("已停止幻灯片放映");
        }
        ctx.request_repaint();
    }

    pub fn start_rename_current(&mut self) {
        let Some(path) = self.current_path().map(Path::to_path_buf) else {
            return;
        };
        let stem = path.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
        self.rename_text = stem;
        self.rename_target = Some(path);
        self.rotate_save_confirm = false;
    }

    pub fn confirm_rename(&mut self) {
        let Some(old) = self.rename_target.clone() else { return };
        let old_norm = norm_key(&old);
        let raw_stem = self.rename_text.as_str();
        let cur_stem = old.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
        // 框内只填主文件名；仅当用户多输了与原文件相同的扩展名时剥掉，
        // 「报告.v2」「image.min」这类主文件名里的点号后缀原样保留。
        let stem = strip_matching_extension(raw_stem, old.extension().map(|e| e.to_string_lossy()).as_deref());
        if stem.trim().is_empty() {
            self.toast_error("文件名不能为空");
            return;
        }
        if stem.ends_with(' ') || stem.ends_with('.') {
            self.toast_error("文件名不能以空格或点结尾");
            return;
        }
        if stem == cur_stem {
            self.rename_target = None;
            return;
        }
        self.release_path_resources(&old);
        let stem = stem.to_string();
        let target_name = match old.extension().map(|e| e.to_string_lossy().to_string()) {
            Some(ext) if !ext.is_empty() => format!("{stem}.{ext}"),
            _ => stem.clone(),
        };
        let old_name = old.file_name().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
        let case_only = old_name.to_lowercase() == target_name.to_lowercase() && old_name != target_name;
        let mut res = if case_only {
            file_ops::rename_case_only(&old, &target_name)
        } else {
            file_ops::rename_file(&old, &target_name)
        };
        if res.is_err() {
            for _ in 0..3 {
                std::thread::sleep(Duration::from_millis(40));
                res = if case_only {
                    file_ops::rename_case_only(&old, &target_name)
                } else {
                    file_ops::rename_file(&old, &target_name)
                };
                if res.is_ok() {
                    break;
                }
            }
        }
        self.last_engine_sync = None;
        match res {
            Ok(new_path) => {
                self.rename_target = None;
                let new_norm = norm_key(&new_path);
                let old_cur_key = self.current_path().map(|p| norm_key(p) == old_norm);
                self.invalidate_changed_path_caches(&old);
                self.remap_path_in_metadata(&old, &new_path);
                self.file_snapshots.remove(&norm_key(&new_path));
                self.establish_baseline_for_paths(&[new_path.clone()]);
                browse::sort_with_props(
                    &mut self.all_files,
                    self.config.sort_order,
                    self.config.sort_descending,
                    &self.file_snapshots,
                );
                self.invalidate_changed_path_caches(&new_path);
                self.apply_browse_filter(Some(&new_norm));
                if old_cur_key == Some(true)
                    && self.current_path().is_some_and(|p| norm_key(p) == new_norm)
                {
                    self.reload_current_after_external_change();
                }
                self.push_undo(UndoEntry::Rename {
                    from: old.clone(),
                    to: new_path.clone(),
                });
                self.save_config_async();
                self.toast_success(format!("已重命名为 {}（按 Ctrl+Z 可撤销）", new_path.file_name().unwrap_or_default().to_string_lossy()));
            }
            Err(e) => {
                self.last_engine_sync = None;
                self.sync_engine_for_current_now();
                self.toast_error(e);
            }
        }
    }

    pub fn request_rotate_save(&mut self) {
        if self.gif_frames.len() > 1 {
            self.toast("动图不支持直接覆盖保存（会丢失动画帧），请用导出保存当前帧");
            return;
        }
        if !self.can_save_rotation_in_place() {
            if self.rotate_save_in_progress {
                self.toast("正在保存旋转结果，请稍候…");
            } else {
                self.toast("当前格式不支持覆盖保存旋转，请使用「导出」保存副本");
            }
            return;
        }
        let Some(path) = self.current_path().map(Path::to_path_buf) else { return };
        let angle = ((self.target_angle_deg.round() as i32) % 360 + 360) % 360;
        let exif_orientation = crate::exif_meta::exif_orientation(&path);
        if angle == 0
            && !self.flip_h
            && !self.flip_v
            && !(2..=8).contains(&exif_orientation)
        {
            self.toast("当前没有旋转或翻转，无需覆盖原文件");
            return;
        }
        self.rotate_save_confirm = true;
        self.rename_target = None;
    }

    pub fn confirm_rotate_save(&mut self) {
        if self.rotate_save_in_progress {
            self.rotate_save_confirm = false;
            self.toast("正在保存旋转结果，请稍候…");
            return;
        }
        if !self.can_save_rotation_in_place() {
            self.rotate_save_confirm = false;
            self.toast_error("当前状态不支持覆盖保存旋转");
            return;
        }
        let Some(path) = self.current_path().map(Path::to_path_buf) else {
            self.rotate_save_confirm = false;
            return;
        };
        let angle = ((self.target_angle_deg.round() as i32) % 360 + 360) % 360;
        let fh = self.flip_h;
        let fv = self.flip_v;
        self.rotate_save_confirm = false;
        self.rotate_save_in_progress = true;
        self.toast("正在保存旋转结果…");
        let tx = self.export_done_tx.clone();
        let ctx = self.ui_ctx.clone();
        let active_backups: HashSet<String> = self
            .undo_stack
            .iter()
            .filter_map(|entry| match entry {
                UndoEntry::Overwrite { backup, .. } => Some(norm_key(backup)),
                _ => None,
            })
            .collect();
        std::thread::spawn(move || {
            let backup_result = create_overwrite_backup(&path, &active_backups);
            let (backup, result) = match backup_result {
                Ok(bak) => {
                    let res = decode_full_resolution_rgba(&path)
                        .map(|rgba| transform_image(&rgba, angle, fh, fv))
                        .and_then(|img| file_ops::save_rotated_in_place(&path, &img));
                    (Some(bak), res)
                }
                Err(e) => (None, Err(format!("无法备份原文件，已取消覆盖保存：{e}"))),
            };
            let _ = tx.send(ExportEvent::InPlaceSaved {
                path,
                backup,
                result,
            });
            if let Some(ctx) = ctx {
                ctx.request_repaint();
            }
        });
    }

    fn on_file_replaced_in_place(&mut self, path: &Path) {
        self.invalidate_changed_path_caches(path);
        self.drag_preview = None;
        self.meta_dirty = true;
        let nk = norm_key(path);
        if self.current_path().is_some_and(|p| norm_key(p) == nk) {
            self.file_snapshots.insert(
                nk,
                crate::worker::file_stamp(path).map(browse::FileProps::from_stamp),
            );
            self.reload_current_after_external_change();
        }
    }

    fn sync_engine_for_current_now(&mut self) {
        if let Some(ctx) = self.ui_ctx.clone() {
            self.sync_engine_for_current(&ctx);
            self.engine.poll(&ctx);
        }
    }

    pub fn prepare_canvas_frame(&mut self, ctx: &egui::Context) {
        self.sync_engine_for_current(ctx);
        self.engine.poll(ctx);
    }

    pub fn next_page(&mut self) {
        self.sync_engine_page_count();
        if self.page_count > 1 && self.page + 1 < self.page_count {
            self.select_page(self.page + 1, 1.0);
        }
    }

    pub fn prev_page(&mut self) {
        self.sync_engine_page_count();
        if self.page_count > 1 && self.page > 0 {
            self.select_page(self.page - 1, -1.0);
        }
    }

    pub fn first_page_or_file(&mut self) {
        self.sync_engine_page_count();
        if self.page_count > 1 && self.files.len() <= 1 {
            self.select_page(0, -1.0);
            return;
        }
        if self.files.is_empty() {
            return;
        }
        if self.current_idx == Some(0) {
            if self.page > 0 {
                self.select_page(0, -1.0);
            }
            return;
        }
        self.select_index(0, -1.0);
    }

    pub fn last_page_or_file(&mut self) {
        self.sync_engine_page_count();
        if self.page_count > 1 && self.files.len() <= 1 {
            self.select_page(self.page_count - 1, 1.0);
            return;
        }
        let last = self.files.len().saturating_sub(1);
        if self.files.is_empty() {
            return;
        }
        self.select_index(last, 1.0);
    }

    fn reset_transform_for_new_file(&mut self) {
        let keep_fit = self.lock_zoom && self.fit_mode;
        let kept_zoom = self.target_zoom;
        self.target_offset = Vec2::ZERO;
        self.offset = Vec2::ZERO;
        self.target_angle_deg = 0.0;
        self.angle_deg = 0.0;
        self.flip_h = false;
        self.flip_v = false;
        self.flip_anim_h = 1.0;
        self.flip_anim_v = 1.0;
        self.pan_velocity = Vec2::ZERO;
        if !self.lock_zoom {
            self.fit_mode = true;
        } else if !keep_fit {
            self.fit_mode = false;
            self.target_zoom = kept_zoom;
            self.zoom = kept_zoom;
        }
    }

    fn begin_image_change(&mut self) {
        // Keep the last painted image while decoding. Once the new texture is
        // drawn, there is only one quad on the canvas.
        let target_is_engine = self.current_image_key().is_some_and(|k| {
            let kind = decode::detect_kind(&k.path);
            self.is_engine_managed_key(&k, kind)
        });
        if target_is_engine {
            // 引擎路径下 main.rs 只在 view 或 engine.fit_texture() 非空时调用 draw_canvas_image，
            // 因此把上一帧留在 view 中直接作为 engine.draw 的 fallback，避免旧引擎清空后闪白。
            if self.view.is_none()
                && let Some(prev) = self.pending_image.take()
                && Some(prev.key.path.as_path()) != self.current_path()
            {
                self.view = Some(CurrentImage {
                    key: prev.key,
                    texture: prev.texture,
                    meta: prev.meta,
                    kind: prev.kind,
                    provisional: true,
                    logical_size: None,
                });
            } else {
                self.pending_image = None;
            }
            self.last_drawn_corners = None;
        } else if let Some(corners) = self.last_drawn_corners.take()
            && let Some(view) = self.view.take()
        {
            self.pending_image = Some(PendingImage {
                key: view.key,
                texture: view.texture,
                meta: view.meta,
                kind: view.kind,
                corners,
            });
        } else if self.pending_image.is_some() {
            self.view = None;
        }
        self.drag_preview = None;
        self.raster_detail = None;
        self.raster_detail_failed = None;
        self.raster_detail_inflight = None;
        self.hi_res_inflight = None;
        self.hi_res_last_req = None;
        self.meta_light_inflight = None;
        self.engine.clear();
        crate::region_decoder::clear_fallback_cache();
        self.last_engine_sync = None;
        self.hud_last_action = None;
        self.loading_since = Instant::now();
    }

    fn sync_engine_for_current(&mut self, ctx: &egui::Context) {
        let Some(path) = self.current_path().map(Path::to_path_buf) else {
            self.engine.clear();
            self.last_engine_sync = None;
            return;
        };
        let page = self.page;
        let key = (path.clone(), page);
        if self.last_engine_sync.as_ref() == Some(&key) {
            return;
        }
        let kind = self.kind.unwrap_or_else(|| decode::detect_kind(&path));
        if self.is_engine_managed_key(&ImageKey { path: path.clone(), page }, kind) {
            let cur_key = ImageKey { path: path.clone(), page };
            let initial_fit = self.take_prefetched_fit(&cur_key);
            self.engine.open(ctx, &path, page, kind, initial_fit);
            self.last_engine_sync = Some(key);
            self.raster_detail = None;
            self.raster_detail_failed = None;
            self.engine.poll(ctx);
        } else {
            self.engine.clear();
            self.last_engine_sync = None;
        }
    }

    fn adjacent_targets(&self) -> Vec<ImageKey> {
        let Some(current) = self.current_image_key() else {
            return Vec::new();
        };
        let kind = self.kind.unwrap_or_else(|| decode::detect_kind(&current.path));
        if kind.supports_pages() && self.page_count > 1 {
            let mut targets = Vec::new();
            for dir in [self.navigation_dir, -self.navigation_dir] {
                if dir == 0 {
                    continue;
                }
                let next = current.page as isize + isize::from(dir);
                if next >= 0 && next < self.page_count as isize {
                    targets.push(ImageKey { path: current.path.clone(), page: next as usize });
                }
            }
            return targets;
        }
        let Some(index) = self.current_idx else {
            return Vec::new();
        };
        let n = self.files.len();
        if n <= 1 {
            return Vec::new();
        }
        let mut targets = Vec::new();
        for dir in [self.navigation_dir, -self.navigation_dir] {
            if dir == 0 {
                continue;
            }
            let next = if dir > 0 { (index + 1) % n } else { (index + n - 1) % n };
            let path = self.files[next].clone();
            let target = ImageKey { path, page: 0 };
            if target != current && !targets.contains(&target) {
                targets.push(target);
            }
        }
        targets
    }

    fn prefetch_adjacent(&mut self) {
        let targets = self.adjacent_targets();
        self.pool.retain_fit_prefetch(|p, page| {
            targets
                .iter()
                .any(|t| t.path == p && t.page == page)
        });
        self.prune_prefetched_fits();

        let Some(current) = self.current_image_key() else { return };
        let kind = self.kind.unwrap_or_else(|| decode::detect_kind(&current.path));
        if self.is_engine_managed_key(&current, kind) {
            for target in &targets {
                let target_kind = decode::detect_kind(&target.path);
                if !self.is_engine_managed_key(target, target_kind) || target_kind == FileKind::Tiff {
                    continue;
                }
                let target_size = self
                    .snapshot_stamp(&target.path)
                    .map(|st| st.1)
                    .unwrap_or(0);
                if target_size > 150 * 1024 * 1024
                    || self.prefetched_fits.iter().any(|entry| entry.key == *target)
                    || self.pool.is_inflight(&JobKey::FitPrefetch {
                        path: target.path.clone(),
                        page: target.page,
                    })
                {
                    continue;
                }
                self.pool.submit_prefetch(JobKey::FitPrefetch {
                    path: target.path.clone(),
                    page: target.page,
                });
            }
            return;
        }

        let cur_size = self
            .file_snapshots
            .get(&norm_key(&current.path))
            .and_then(|p| p.map(|props| props.size))
            .or_else(|| { #[cfg(test)] record_ui_disk_io_for_test(); std::fs::metadata(&current.path).ok().map(|m| m.len()) })
            .unwrap_or(u64::MAX);
        if kind == FileKind::Tiff || cur_size > 150 * 1024 * 1024 {
            return;
        }
        let Some(target) = targets.into_iter().next() else {
            return;
        };
        let target_size = self
            .file_snapshots
            .get(&norm_key(&target.path))
            .and_then(|p| p.map(|props| props.size))
            .or_else(|| { #[cfg(test)] record_ui_disk_io_for_test(); std::fs::metadata(&target.path).ok().map(|m| m.len()) })
            .unwrap_or(u64::MAX);
        if target_size > 150 * 1024 * 1024
            || self.full_cache.iter().any(|entry| entry.key == target)
            || decode::detect_kind(&target.path) == FileKind::Tiff
        {
            return;
        }
        self.pool.submit_prefetch(JobKey::Full {
            path: target.path,
            page: target.page,
        });
    }

    fn snapshot_stamp_matches(&self, path: &Path, observed: Option<FileStamp>) -> bool {
        self.snapshot_stamp(path).is_none_or(|known| Some(known) == observed)
    }

    fn prune_prefetched_fits(&mut self) {
        let current = self.current_image_key();
        let adjacent = self.adjacent_targets();
        let snapshots = &self.file_snapshots;
        self.prefetched_fits.retain(|entry| {
            let still_relevant = current.as_ref() == Some(&entry.key)
                || adjacent.iter().any(|k| k == &entry.key);
            let stamp_ok = snapshots
                .get(&norm_key(&entry.key.path))
                .copied()
                .flatten()
                .and_then(browse::FileProps::stamp)
                .is_none_or(|known| Some(known) == entry.stamp);
            still_relevant && stamp_ok
        });
        while self.prefetched_fits.len() > 2 {
            let cur_key = current.as_ref();
            let pos = self
                .prefetched_fits
                .iter()
                .position(|entry| cur_key != Some(&entry.key))
                .unwrap_or(0);
            self.prefetched_fits.remove(pos);
        }
    }

    fn cache_prefetched_fit(
        &mut self,
        key: ImageKey,
        stamp: Option<FileStamp>,
        decoded: &DecodedFull,
    ) {
        let current = self.current_image_key();
        if current.as_ref() == Some(&key)
            || !self.snapshot_stamp_matches(&key.path, stamp)
            || !self.adjacent_targets().contains(&key)
        {
            return;
        }
        let fit_scale = decoded
            .rgba
            .width()
            .max(1) as f32
            / decoded.meta.width.max(decoded.rgba.width()).max(1) as f32;
        self.prefetched_fits.retain(|entry| entry.key != key);
        self.prefetched_fits.push_back(PrefetchedFit {
            key,
            stamp,
            rgba: decoded.rgba.clone(),
            meta: decoded.meta.clone(),
            fit_scale,
        });
        self.prune_prefetched_fits();
    }

    fn take_prefetched_fit(&mut self, key: &ImageKey) -> Option<crate::view_engine::InitialFit> {
        let pos = self
            .prefetched_fits
            .iter()
            .position(|entry| &entry.key == key)?;
        if !self.snapshot_stamp_matches(&key.path, self.prefetched_fits[pos].stamp) {
            self.prefetched_fits.remove(pos);
            return None;
        }
        let entry = self.prefetched_fits.remove(pos).unwrap();
        let rgba = Arc::try_unwrap(entry.rgba).unwrap_or_else(|arc| arc.as_ref().clone());
        if rgba.width() == 0 || rgba.height() == 0 {
            return None;
        }
        let logical_width = entry.meta.width.max(rgba.width());
        let logical_height = entry.meta.height.max(rgba.height());
        Some(crate::view_engine::InitialFit {
            rgba,
            fit_scale: entry.fit_scale,
            logical_width,
            logical_height,
            page_count: entry.meta.page_count.max(1),
        })
    }

    fn request_full_current(&mut self) {
        let Some(key) = self.current_image_key() else {
            return;
        };
        self.meta_light_seq = self.meta_light_seq.wrapping_add(1).max(1);
        self.meta_light_latest_seq.store(
            self.meta_light_seq,
            std::sync::atomic::Ordering::Relaxed,
        );
        self.meta_light_active_seq = 0;
        self.pool.prune_queued_thumbs(|p, page| {
            self.thumb_open && p == key.path && (page == 0 || page == key.page)
        });
        let cur_kind = self.kind.unwrap_or_else(|| decode::detect_kind(&key.path));
        self.loading_since = Instant::now();
        if self.is_engine_managed_key(&key, cur_kind) {
            self.pool.retain_current_full(None);
            self.loading = false;
            self.error = None;
            self.pending_image = None;
            if self.meta_light_req_tx.is_none() {
                let (req_tx, req_rx) = mpsc::channel::<(
                    u64,
                    PathBuf,
                    usize,
                    FileKind,
                    Option<egui::Context>,
                )>();
                let latest = std::sync::Arc::clone(&self.meta_light_latest_seq);
                let tx = self.meta_light_tx.clone();
                let handle = std::thread::Builder::new()
                    .name("kakaview-meta-light".into())
                    .spawn(move || {
                        while let Ok(mut req) = req_rx.recv() {
                            while let Ok(next) = req_rx.try_recv() {
                                req = next;
                            }
                            let (seq, path, page, kind, ctx) = req;
                            let cancelled =
                                || latest.load(std::sync::atomic::Ordering::Relaxed) != seq;
                            if cancelled() {
                                continue;
                            }
                            let stamp = crate::worker::file_stamp(&path);
                            let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                crate::view_engine::read_lightweight_meta_cancellable(
                                    &path, page, kind, &cancelled,
                                )
                            }))
                            .unwrap_or_else(|_| Err("元信息读取异常".into()));
                            if cancelled() {
                                continue;
                            }
                            if tx.send((seq, path, page, stamp, res)).is_err() {
                                break;
                            }
                            if let Some(c) = ctx {
                                c.request_repaint();
                            }
                        }
                    });
                match handle {
                    Ok(h) => {
                        self.meta_light_worker = Some(h);
                        self.meta_light_req_tx = Some(req_tx);
                    }
                    Err(err) => {
                        eprintln!("无法启动轻量元信息线程: {err}");
                    }
                }
            }
            let seq = self.meta_light_seq;
            if let Some(tx) = &self.meta_light_req_tx
                && tx.send((
                    seq,
                    key.path.clone(),
                    key.page,
                    cur_kind,
                    self.ui_ctx.clone(),
                )).is_ok()
            {
                self.meta_light_active_seq = seq;
                self.meta_light_inflight = Some((key.path.clone(), key.page));
            }
            if self.thumb_open {
                self.submit_thumb_job(&key.path, key.page, 1);
            }
            self.prefetch_adjacent();
            return;
        }
        let job = JobKey::Full {
            path: key.path.clone(),
            page: key.page,
        };
        self.pool.retain_current_full(Some(&job));

        self.loading = true;
        if let Some(pos) = self.full_cache.iter().position(|entry| entry.key == key) {
            let entry = self.full_cache.remove(pos).unwrap();
            let kind = self.kind.unwrap_or_else(|| decode::detect_kind(&key.path));
            self.drag_preview = Some(entry.drag_preview.clone());
            self.install_current_texture(
                key,
                entry.texture.clone(),
                kind,
                entry.meta.clone(),
                false,
            );
            self.full_cache.push_back(entry);
            self.loading = false;
            self.prefetch_adjacent();
            return;
        }

        let kind = self.kind.unwrap_or_else(|| decode::detect_kind(&key.path));
        if !matches!(kind, FileKind::Psd | FileKind::AiEps | FileKind::Eps) {
            self.submit_thumb_job(&key.path, key.page, 1);
        }

        self.pool.submit(job, 0);
    }

    fn tick_loading_watchdog(&mut self) {
        if !self.loading || self.error.is_some() || self.pdf_password_target.is_some() {
            return;
        }
        if self.loading_since.elapsed() < Duration::from_millis(2500) {
            return;
        }
        let Some(key) = self.current_image_key() else {
            return;
        };
        let kind = self.kind.unwrap_or_else(|| decode::detect_kind(&key.path));
        if self.is_engine_managed_key(&key, kind)
            && (self.engine.is_ready_or_active() || self.meta_light_inflight.is_some())
        {
            return;
        }
        if self
            .pool
            .has_pending_full(&key.path, key.page)
        {
            self.loading_since = Instant::now();
            return;
        }
        if self.loading_retry_key.as_ref() != Some(&key) {
            self.loading_retry_key = Some(key.clone());
            self.loading_retry_count = 0;
        }
        if self.loading_retry_count < 3 {
            self.loading_retry_count += 1;
            self.loading_since = Instant::now();
            self.request_full_current();
        } else {
            self.loading = false;
            self.error = Some("加载未能完成，请按 Ctrl+R 刷新或重新打开文件".into());
            self.pending_image = None;
        }
    }

    fn release_path_resources(&mut self, path: &Path) {
        if self
            .engine
            .current_key()
            .is_some_and(|(p, _)| p == path)
        {
            self.engine.clear();
            if self.last_engine_sync.as_ref().is_some_and(|(p, _)| p == path) {
                self.last_engine_sync = None;
            }
        }
        self.engine.release_path_caches(path);
        crate::png_stream::release_path(path);
        let norm = norm_key(path);
        self.full_cache.retain(|c| norm_key(&c.key.path) != norm);
        self.prefetched_fits.retain(|entry| norm_key(&entry.key.path) != norm);
    }

    fn install_current_texture(
        &mut self,
        key: ImageKey,
        tex: TextureHandle,
        kind: FileKind,
        meta: crate::decode::FileMeta,
        provisional: bool,
    ) {
        if provisional {
            if self.current_image_key().as_ref() != Some(&key) {
                return;
            }
            if self.engine.is_key_active(&key.path, key.page) && self.engine.is_ready() {
                return;
            }
            let new_px = tex.size()[0].max(tex.size()[1]);
            if let Some(existing) = self.view.as_ref()
                && existing.key == key
            {
                let cur_px = existing.texture.size()[0].max(existing.texture.size()[1]);
                if !existing.provisional || cur_px >= new_px {
                    return;
                }
            }
        }
        if !provisional {
            self.pending_image = None;
            self.cancelled_password_paths.remove(&norm_key(&key.path));
        }
        self.last_drawn_corners = None;
        self.kind = Some(kind);
        if !provisional {
            let pc = meta.page_count.max(1);
            self.meta = meta.clone();
            self.page_count = pc;
            if self.page >= self.page_count {
                self.page = self.page_count - 1;
            }
        }
        let logical_size = if matches!(kind, FileKind::Svg) && meta.width > 0 && meta.height > 0 {
            Some((meta.width as f32, meta.height as f32))
        } else if provisional {
            Some((meta.width.max(1) as f32, meta.height.max(1) as f32))
        } else if matches!(kind, FileKind::Pdf | FileKind::AiPdf) {
            self.hi_res_logical_size
                .or(Some((tex.size()[0] as f32, tex.size()[1] as f32)))
        } else if matches!(kind, FileKind::Raster | FileKind::Psd | FileKind::Tiff)
            && meta.width > 0
            && meta.height > 0
        {
            Some((meta.width as f32, meta.height as f32))
        } else {
            None
        };
        if !provisional {
            if matches!(kind, FileKind::Pdf | FileKind::AiPdf) {
                if self.hi_res_logical_size.is_none() {
                    self.hi_res_logical_size = logical_size;
                }
            } else {
                self.hi_res_logical_size = None;
            }
        }
        let mut logical_size = logical_size;
        if matches!(kind, FileKind::Pdf | FileKind::AiPdf)
            && self.engine.is_key_active(&key.path, key.page)
        {
            if let Some((lw, lh)) = self.engine.logical_size() {
                logical_size = Some((lw as f32, lh as f32));
            }
        }
        self.view = Some(CurrentImage {
            key: key.clone(),
            texture: tex,
            meta: if provisional { meta } else { self.meta.clone() },
            kind,
            provisional,
            logical_size,
        });
        if !provisional {
            self.hi_res_blocked_above.remove(&(key.path, key.page));
        }
    }

    pub fn tick_hi_res_rerender(&mut self, ctx: &egui::Context) {
        self.sync_pixels_per_point(ctx.pixels_per_point());
        self.drain_raster_detail_results(ctx);
        self.drain_hi_res_results(ctx);
        self.sync_engine_for_current(ctx);
        self.engine.poll(ctx);
        self.flush_thumb_lru_touches();
        self.drain_lightweight_meta();
        self.sync_engine_page_count();
        if let Some((lw, lh)) = self.engine.logical_size()
            && self.engine.fit_texture().is_some()
            && let Some(cur_path) = self.current_path()
            && self.engine.is_key_active(cur_path, self.page)
            && (self.meta.width != lw || self.meta.height != lh)
        {
            self.meta.width = lw;
            self.meta.height = lh;
            if let Some(view) = self.view.as_mut() {
                view.meta.width = lw;
                view.meta.height = lh;
                view.logical_size = Some((lw as f32, lh as f32));
            }
        }

        // 只有正式底图（BaseReady）就绪后，才把引擎 fit 纹理同步进 view 并结束 provisional 状态；
        // 预取 initial_fit 阶段保留 view 原标记，避免半清晰预览阻断后续更好的预览或干扰保留帧判断。
        if self.engine.is_ready() {
            if let Some((lw, lh)) = self.engine.logical_size() {
                if let Some(cur_key) = self.current_image_key() {
                    if self.engine.is_key_active(&cur_key.path, cur_key.page) {
                        let fit_tex = self.engine.fit_texture();
                        let need_install = match (&self.view, &fit_tex) {
                            (None, Some(_)) => true,
                            (Some(v), Some(_)) => v.key != cur_key || v.provisional,
                            _ => false,
                        };
                        if need_install {
                            if let Some(ft) = fit_tex {
                                let kind = self.kind.unwrap_or_else(|| decode::detect_kind(&cur_key.path));
                                let mut m = self.meta.clone();
                                m.width = lw;
                                m.height = lh;
                                m.page_count = self.page_count;
                                self.install_current_texture(cur_key.clone(), ft, kind, m, false);
                            }
                        } else if let Some(view) = self.view.as_mut() {
                            if view.key == cur_key {
                                view.logical_size = Some((lw as f32, lh as f32));
                                if !matches!(self.kind, Some(FileKind::Pdf | FileKind::AiPdf)) {
                                    view.meta.width = lw;
                                    view.meta.height = lh;
                                }
                                if let Some(ft) = &fit_tex {
                                    if view.texture.id() != ft.id() {
                                        view.texture = ft.clone();
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }

        let current_is_engine_key = self.current_image_key().is_some_and(|ck| {
            self.engine.is_key_active(&ck.path, ck.page)
        });
        if current_is_engine_key {
            if self.engine.is_ready() {
                self.loading = false;
            }
            self.raster_detail = None;
        }

        let Some(kind) = self.kind else { return };
        if current_is_engine_key {
            return;
        }
        if !matches!(kind, FileKind::Pdf | FileKind::AiPdf | FileKind::Svg) {
            return;
        }
        let Some(view) = self.view.as_ref() else { return };
        if view.provisional || self.loading || view.key.page != self.page {
            return;
        }
        let cur_key = view.key.clone();
        let is_svg = kind == FileKind::Svg;
        let Some((lw, lh)) = view.logical_size else { return };
        let scale_factor = if is_svg { 2.0 } else { 1.25 };
        let needed_px = ((lw.max(lh) * self.target_zoom * ctx.pixels_per_point() * scale_factor) as u32).min(8192);
        let cur_px = view.texture.size()[0].max(view.texture.size()[1]) as u32;
        let min_px = if is_svg { 2400 } else { 1800 };
        if needed_px < min_px || needed_px <= (cur_px as f32 * 1.35) as u32 {
            return;
        }
        let page_key = (cur_key.path.clone(), cur_key.page);
        if let Some(&blocked_px) = self.hi_res_blocked_above.get(&page_key)
            && needed_px <= blocked_px
        {
            return;
        }
        if self
            .hi_res_failed_at
            .get(&page_key)
            .is_some_and(|t| t.elapsed() < Duration::from_secs(5))
        {
            return;
        }
        if let Some((k, px)) = &self.hi_res_inflight
            && k == &cur_key
        {
            if *px >= needed_px / 2 {
                return;
            }
            if self
                .hi_res_last_req
                .as_ref()
                .is_some_and(|(lk, _, t)| lk == &cur_key && t.elapsed() < HI_RES_MIN_INTERVAL)
            {
                return;
            }
        }
        if self
            .hi_res_last_req
            .as_ref()
            .is_some_and(|(lk, _, t)| lk == &cur_key && t.elapsed() < HI_RES_MIN_INTERVAL)
        {
            return;
        }
        self.hi_res_inflight = Some((cur_key.clone(), needed_px));
        self.hi_res_last_req = Some((cur_key.clone(), needed_px, Instant::now()));
        let tx = self.hi_res_tx.clone();
        let ctx_c = ctx.clone();
        std::thread::spawn(move || {
            let stamp = crate::worker::file_stamp(&cur_key.path);
            let res = decode::decode_vector_for_zoom(&cur_key.path, cur_key.page, needed_px);
            let _ = tx.send((cur_key, stamp, res));
            ctx_c.request_repaint();
        });
    }

    fn drain_lightweight_meta(&mut self) {
        while let Ok((seq, path, page, stamp, res)) = self.meta_light_rx.try_recv() {
            if seq != self.meta_light_active_seq {
                continue;
            }
            if self.meta_light_inflight.as_ref() == Some(&(path.clone(), page)) {
                self.meta_light_inflight = None;
            }
            self.meta_light_active_seq = 0;
            if !self.stamp_matches_accepted(&path, stamp) {
                continue;
            }
            if self.current_path() != Some(path.as_path()) || self.page != page {
                continue;
            }
            match res {
                Ok((meta, pc)) => {
                    if !(self.meta.width > 0
                        && self.meta.width != meta.width
                        && matches!(self.kind, Some(FileKind::Pdf | FileKind::AiPdf)))
                    {
                        self.meta = meta;
                    }
                    let kind_supports_pages = self
                        .kind
                        .unwrap_or_else(|| decode::detect_kind(&path))
                        .supports_pages();
                    if kind_supports_pages {
                        let engine_count = self.engine.is_key_active(&path, page)
                            .then(|| self.engine.current_page_count())
                            .flatten();
                        self.record_page_count(path, engine_count.unwrap_or(pc));
                    } else {
                        self.page_count = 1;
                        self.page = 0;
                    }
                    self.loading = false;
                }
                Err(err) => {
                    if err.contains("取消") || err.contains("cancelled") {
                        continue;
                    }
                    if decode::is_pdf_password_required_err(&err) || err.contains("PDF_PASSWORD_REQUIRED") {
                        self.loading = false;
                        if self.cancelled_password_paths.contains(&norm_key(&path)) {
                            self.pdf_password_target = None;
                            self.error = Some("此 PDF 已加密，需要密码打开".into());
                        } else {
                            self.pdf_password_target = Some(path);
                            self.pdf_password_attempted = false;
                            self.error = None;
                        }
                    }
                }
            }
        }
    }

    fn drain_hi_res_results(&mut self, ctx: &egui::Context) {
        while let Ok((key, stamp, res)) = self.hi_res_rx.try_recv() {
            let inflight_req_px = self
                .hi_res_inflight
                .as_ref()
                .and_then(|(k, px)| if k == &key { Some(*px) } else { None });
            // 先释放同 key 的 hi_res_inflight（与 stamp 拒绝顺序解耦），避免被 stamp 丢弃的结果永久阻塞后续高分辨率请求
            if inflight_req_px.is_some() {
                self.hi_res_inflight = None;
            }
            if !self.stamp_matches_accepted(&key.path, stamp) {
                continue;
            }
            let is_current = self.current_image_key().as_ref() == Some(&key)
                && self.view.as_ref().is_some_and(|v| v.key == key);
            match &res {
                Ok(d) => {
                    let out_px = d.rgba.width().max(d.rgba.height());
                    let cur_px = self
                        .view
                        .as_ref()
                        .filter(|v| v.key == key)
                        .map(|v| v.texture.size()[0].max(v.texture.size()[1]) as u32)
                        .unwrap_or(0);
                    let req_px = inflight_req_px.or_else(|| {
                        self.hi_res_last_req
                            .as_ref()
                            .and_then(|(lk, px, _)| if lk == &key { Some(*px) } else { None })
                    });
                    if let Some(requested) = req_px
                        && out_px <= cur_px.max(1)
                    {
                        let ceiling = requested.max(out_px).max(cur_px);
                        self.hi_res_blocked_above
                            .entry((key.path.clone(), key.page))
                            .and_modify(|v| *v = (*v).min(ceiling))
                            .or_insert(ceiling);
                    }
                    self.hi_res_failed_at.remove(&(key.path.clone(), key.page));
                }
                Err(_) => {
                    self.hi_res_failed_at
                        .insert((key.path.clone(), key.page), Instant::now());
                }
            }
            if !is_current {
                continue;
            }
            if let Ok(d) = res {
                let tex = upload_color_image(
                    ctx,
                    to_color_image(&d.rgba),
                    &format!("hires-{}", key.path.to_string_lossy()),
                );
                let is_svg = view_is_svg(self.view.as_ref(), &key);
                let logical = if is_svg {
                    Some((
                        self.meta.width.max(1) as f32,
                        self.meta.height.max(1) as f32,
                    ))
                } else {
                    self.hi_res_logical_size
                };
                if let Some(view) = self.view.as_mut()
                    && view.key == key
                    && tex.size()[0].max(tex.size()[1]) >= view.texture.size()[0].max(view.texture.size()[1])
                {
                    view.texture = tex.clone();
                    view.provisional = false;
                    if let Some(entry) = self.full_cache.iter_mut().find(|e| e.key == key) {
                        entry.texture = tex;
                    }
                    if logical.is_none() {
                        view.logical_size = Some((d.meta.width.max(1) as f32, d.meta.height.max(1) as f32));
                    } else {
                        view.logical_size = logical;
                    }
                }
            }
        }
    }

    pub fn submit_pdf_password(&mut self) {
        let Some(path) = self.pdf_password_target.clone() else { return };
        let pw = self.pdf_password_input.clone();
        if pw.is_empty() {
            self.toast_error("请输入密码");
            return;
        }
        decode::set_pdf_password(&path, &pw);
        self.cancelled_password_paths.remove(&norm_key(&path));
        let path_norm = norm_key(&path);
        self.thumb_password_failed.retain(|k| match k {
            JobKey::Thumb { path: p, .. } => norm_key(p) != path_norm,
            _ => true,
        });
        self.thumb_failures.retain(|k, _| match k {
            JobKey::Thumb { path: p, .. } => norm_key(p) != path_norm,
            _ => true,
        });
        self.thumb_fail_counts.retain(|k, _| match k {
            JobKey::Thumb { path: p, .. } => norm_key(p) != path_norm,
            _ => true,
        });
        self.pdf_password_input.clear();
        self.pdf_password_target = None;
        self.pdf_password_wrong = false;
        self.pdf_password_attempted = true;
        self.error = None;
        self.release_path_resources(&path);
        self.engine.clear();
        self.last_engine_sync = None;
        self.view = None;
        self.meta_light_inflight = None;
        self.meta_light_seq = self.meta_light_seq.wrapping_add(1).max(1);
        self.meta_light_latest_seq.store(
            self.meta_light_seq,
            std::sync::atomic::Ordering::Relaxed,
        );
        self.meta_light_active_seq = 0;
        // 在后台释放共享 PDF 解码器（不在 UI 线程阻塞等 PDFium 锁），旧密码打开的实例绝不会被复用。
        std::thread::spawn(|| crate::view_engine::release_shared_pdf_decoder_blocking());
        self.request_full_current();
        self.sync_engine_for_current_now();
    }

    pub fn drain_results(&mut self, ctx: &egui::Context) {
        if self.ui_ctx.is_none() {
            self.ui_ctx = Some(ctx.clone());
        }
        self.poll_async_events();
        if let Some(err) = self.engine.take_error() {
            if self.current_image_key().is_some() {
                self.loading = false;
                if decode::is_pdf_password_required_err(&err) {
                    if let Some(path) = self.current_path().map(Path::to_path_buf) {
                        if self.cancelled_password_paths.contains(&norm_key(&path)) {
                            self.pdf_password_target = None;
                            self.error = Some("此 PDF 已加密，需要密码打开".into());
                        } else {
                            self.pdf_password_wrong = self.pdf_password_attempted
                                || decode::get_pdf_password(&path).is_some();
                            self.pdf_password_attempted = false;
                            self.pdf_password_input.clear();
                            self.pdf_password_target = Some(path);
                            self.error = None;
                        }
                    }
                } else {
                    self.error = Some(err);
                }
                if self.error.is_some()
                    && self
                        .view
                        .as_ref()
                        .is_some_and(|view| view.provisional || view.key.page != self.page)
                {
                    self.view = None;
                    self.last_drawn_corners = None;
                }
                self.pending_image = None;
                if let Some(cur_key) = self.current_image_key()
                    && self.view.as_ref().is_some_and(|v| v.key != cur_key)
                {
                    self.view = None;
                    self.last_drawn_corners = None;
                }
            }
        }
        for out in self.pool.drain() {
            let JobOutput {
                key: output_key,
                result,
                provisional,
                color_image,
                drag_preview: prepared_drag_preview,
                prefetch,
                source_stamp,
            } = out;
            if !provisional
                && let JobKey::FitPrefetch { path, page } = &output_key
            {
                if let Ok(decoded) = &result
                    && decoded.rgba.width() > 0
                {
                    self.cache_prefetched_fit(
                        ImageKey { path: path.clone(), page: *page },
                        source_stamp,
                        decoded,
                    );
                }
                continue;
            }
            if !provisional
                && let JobKey::Full { path, .. }
                | JobKey::Thumb { path, .. } = &output_key
                && !self.stamp_matches_accepted(path, source_stamp)
            {
                if matches!(&output_key, JobKey::Full { .. })
                    && !prefetch
                    && self.current_path().is_some_and(|p| norm_key(p) == norm_key(path))
                {
                    self.loading_since = Instant::now();
                }
                continue;
            }
            match output_key {
                JobKey::Full { path, page } => {
                    let key = ImageKey {
                        path: path.clone(),
                        page,
                    };
                    let is_current = self.current_image_key().as_ref() == Some(&key);
                    if prefetch && !is_current {
                        if provisional {
                            continue;
                        }
                        if let Ok(decoded) = result {
                            if decoded.gif_frames.len() <= 1 {
                                let tex = upload_color_image(
                                    ctx,
                                    color_image.unwrap_or_else(|| to_color_image(decoded.rgba.as_ref())),
                                    &format!("prefetch-{}-{}", path.to_string_lossy(), page),
                                );
                                let drag_preview = prepared_drag_preview
                                    .unwrap_or_else(|| Arc::new(make_drag_preview(decoded.rgba.as_ref())));
                                self.cache_full_texture(CachedImage {
                                    key,
                                    texture: tex,
                                    meta: decoded.meta,
                                    drag_preview,
                                });
                            }
                        }
                        continue;
                    }
                    if !is_current {
                        continue;
                    }
                    match result {
                        Ok(mut decoded) => {
                            let upload_started = Instant::now();
                            if provisional {
                                let tex = upload_color_image(
                                    ctx,
                                    color_image.unwrap_or_else(|| to_color_image(&decoded.rgba)),
                                    &format!("preview-{}-{}", path.to_string_lossy(), page),
                                );
                                crate::perf::mark("ui-upload-preview", &path, upload_started);
                                self.install_current_texture(
                                    key,
                                    tex,
                                    decoded.kind,
                                    decoded.meta,
                                    true,
                                );
                                continue;
                            }
                            let tex = upload_color_image(
                                ctx,
                                color_image.unwrap_or_else(|| to_color_image(&decoded.rgba)),
                                &format!("full-{}", path.to_string_lossy()),
                            );
                            crate::perf::mark("ui-drain-full", &path, upload_started);
                            crate::perf::mark("ui-upload-full", &path, upload_started);
                            let drag_preview = prepared_drag_preview
                                .unwrap_or_else(|| Arc::new(make_drag_preview(&decoded.rgba)));
                            self.drag_preview = Some(drag_preview.clone());
                            // Animated textures mutate during playback and cannot act as still cache entries.
                            if decoded.gif_frames.len() <= 1 {
                                self.cache_full_texture(CachedImage {
                                    key: key.clone(),
                                    texture: tex.clone(),
                                    meta: decoded.meta.clone(),
                                    drag_preview,
                                });
                            }
                            if self.current_image_key().as_ref() == Some(&key) {
                                self.meta = decoded.meta.clone();
                                self.kind = Some(decoded.kind);
                                self.page_count = decoded.meta.page_count.max(1);
                                self.gif_frames = std::mem::take(&mut decoded.gif_frames);
                                self.gif_frame_idx = 0;
                                self.gif_last_advance = Instant::now();
                                if decoded.kind.supports_pages() {
                                    self.pdf_page_count_hint
                                        .insert(path.clone(), decoded.meta.page_count.max(1));
                                }
                                self.install_current_texture(
                                    key,
                                    tex,
                                    decoded.kind,
                                    self.meta.clone(),
                                    false,
                                );
                                self.loading = false;
                                self.error = None;
                                self.loading_retry_key = None;
                                self.loading_retry_count = 0;
                                self.prefetch_adjacent();
                            }
                        }
                        Err(err) => {
                            if err.contains("已取消") {
                                continue;
                            }
                            if self.current_image_key().as_ref() == Some(&key) {
                                self.loading = false;
                                self.loading_retry_key = None;
                                self.loading_retry_count = 0;
                                if decode::is_pdf_password_required_err(&err) {
                                    if self.cancelled_password_paths.contains(&norm_key(&path)) {
                                        self.pdf_password_target = None;
                                        self.error = Some("此 PDF 已加密，需要密码打开".into());
                                    } else {
                                        self.pdf_password_wrong = self.pdf_password_attempted || decode::get_pdf_password(&path).is_some();
                                        self.pdf_password_attempted = false;
                                        self.pdf_password_input.clear();
                                        self.pdf_password_target = Some(path.clone());
                                        self.error = None;
                                    }
                                } else {
                                    let kind = self.kind.unwrap_or_else(|| decode::detect_kind(&path));
                                    if matches!(kind, FileKind::AiEps | FileKind::Eps)
                                        && !err.contains("矢量解析失败")
                                    {
                                        self.error = Some(format!("矢量解析失败：{err}"));
                                    } else {
                                        self.error = Some(err);
                                    }
                                }
                                self.pending_image = None;
                                if self
                                    .view
                                    .as_ref()
                                    .is_some_and(|view| view.key == key && view.provisional)
                                {
                                    self.view = None;
                                    self.last_drawn_corners = None;
                                }
                            }
                        }
                    }
                }
                JobKey::Thumb { path, page } => {
                    let tk = ThumbKey {
                        path: path.clone(),
                        page,
                    };
                    let already_loaded = self
                        .thumb_textures
                        .get(&tk)
                        .and_then(|v| v.as_ref())
                        .is_some();
                    let still_relevant = self.all_files.iter().any(|p| norm_key(p) == norm_key(&path));
                    if !already_loaded && still_relevant {
                        match result {
                            Ok(decoded) => {
                                // 缩略图纹理由 GPU 直接采样解码缓冲，上传后立即释放 CPU 端像素，避免双份常驻内存
                                let tex = upload_color_image(
                                    ctx,
                                    color_image.unwrap_or_else(|| to_color_image(&decoded.rgba)),
                                    &format!("thumb-{}-{}", path.to_string_lossy(), page),
                                );
                                let source_size =
                                    if decoded.meta.width > 0 && decoded.meta.height > 0 {
                                        (decoded.meta.width, decoded.meta.height)
                                    } else {
                                        (decoded.rgba.width(), decoded.rgba.height())
                                    };
                                self.thumb_dimensions.insert(tk.clone(), source_size);
                                self.thumb_textures.insert(tk.clone(), Some(tex.clone()));
                                self.thumb_failed.remove(&tk);
                                self.thumb_failures.remove(&JobKey::Thumb {
                                    path: path.clone(),
                                    page,
                                });
                                self.thumb_fail_counts.remove(&JobKey::Thumb {
                                    path: path.clone(),
                                    page,
                                });
                                self.thumb_lru.retain(|k| k != &tk);
                                self.thumb_lru.push_back(tk);
                                let current_key = self.current_image_key();
                                let mut loaded_count = self
                                    .thumb_textures
                                    .values()
                                    .filter(|tex| tex.is_some())
                                    .count();
                                while loaded_count > MAX_THUMB_TEXTURES {
                                    let victim = self.thumb_lru.iter().position(|key| {
                                        !current_key.as_ref().is_some_and(|cur| {
                                            cur.path == key.path && cur.page == key.page
                                        }) && self
                                            .thumb_textures
                                            .get(key)
                                            .is_some_and(|tex| tex.is_some())
                                    });
                                    let Some(pos) = victim else {
                                        break;
                                    };
                                    if let Some(old) = self.thumb_lru.remove(pos) {
                                        self.thumb_textures.remove(&old);
                                        self.thumb_dimensions.remove(&old);
                                        self.thumb_failed.remove(&old);
                                        loaded_count -= 1;
                                    }
                                }
                            }
                            Err(err) => {
                                let job_key = JobKey::Thumb {
                                    path: path.clone(),
                                    page,
                                };
                                if decode::is_pdf_password_required_err(&err)
                                    || err.contains("PDF_PASSWORD_REQUIRED")
                                {
                                    self.thumb_password_failed.insert(job_key.clone());
                                    self.thumb_failures.remove(&job_key);
                                } else {
                                    self.record_thumb_failure(job_key);
                                }
                                self.thumb_failed.insert(tk.clone());
                                self.thumb_textures.insert(tk, None);
                            }
                        }
                    }
                }
                JobKey::FitPrefetch { .. } => {}
            }
        }
        self.tick_loading_watchdog();
        self.sync_engine_page_count();
    }

    fn cache_full_texture(&mut self, entry: CachedImage) {
        if let Some(pos) = self
            .full_cache
            .iter()
            .position(|cached| cached.key == entry.key)
        {
            self.full_cache.remove(pos);
        }
        self.full_cache.push_back(entry);
        while self.full_cache.len() > 1
            && (self.full_cache.len() > 5
                || self
                    .full_cache
                    .iter()
                    .map(|entry| entry.texture.size()[0] * entry.texture.size()[1] * 4)
                    .sum::<usize>()
                    > FULL_CACHE_BYTES)
        {
            self.full_cache.pop_front();
        }
    }

    fn record_thumb_failure(&mut self, key: JobKey) {
        let count = self.thumb_fail_counts.entry(key.clone()).or_insert(0);
        *count = count.saturating_add(1);
        self.thumb_failures.insert(key.clone(), Instant::now());
        while self.thumb_failures.len() > MAX_THUMB_FAILURES {
            let Some(oldest) = self
                .thumb_failures
                .iter()
                .min_by_key(|(_, failed_at)| **failed_at)
                .map(|(key, _)| key.clone())
            else {
                break;
            };
            self.thumb_failures.remove(&oldest);
            self.thumb_fail_counts.remove(&oldest);
        }
        while self.thumb_fail_counts.len() > MAX_THUMB_FAILURES * 2 {
            let Some(stale) = self
                .thumb_fail_counts
                .keys()
                .find(|k| !self.thumb_failures.contains_key(*k))
                .cloned()
            else {
                break;
            };
            self.thumb_fail_counts.remove(&stale);
        }
    }

    fn thumb_retry_delay(&self, job_key: &JobKey) -> Option<Duration> {
        self.thumb_failures.get(job_key)?;
        let count = self.thumb_fail_counts.get(job_key).copied().unwrap_or(1);
        if count <= 1 {
            Some(THUMB_RETRY_DELAYS[0])
        } else if count <= 3 {
            Some(THUMB_RETRY_DELAYS[(count as usize - 1).min(2)])
        } else {
            None
        }
    }

    fn thumb_auto_retry_blocked(&self, job_key: &JobKey) -> bool {
        self.thumb_fail_counts.get(job_key).copied().unwrap_or(0) >= 4
            || self.thumb_password_failed.contains(job_key)
    }

    fn thumb_backoff_active(&self, job_key: &JobKey) -> bool {
        match self.thumb_retry_delay(job_key) {
            Some(delay) => self
                .thumb_failures
                .get(job_key)
                .is_some_and(|t| t.elapsed() < delay),
            None => false,
        }
    }

    pub fn submit_thumb_job(&mut self, path: &Path, page: usize, priority: u8) {
        self.submit_thumb_job_inner(path, page, priority, false);
    }

    fn submit_thumb_job_inner(&mut self, path: &Path, page: usize, priority: u8, manual: bool) {
        let key = ThumbKey {
            path: path.to_path_buf(),
            page,
        };
        let job_key = JobKey::Thumb {
            path: path.to_path_buf(),
            page,
        };
        let already_done = self
            .thumb_textures
            .get(&key)
            .and_then(|v| v.as_ref())
            .is_some();
        if already_done {
            return;
        }
        if manual {
            self.thumb_failures.remove(&job_key);
            self.thumb_fail_counts.remove(&job_key);
            self.thumb_password_failed.remove(&job_key);
        } else {
            if self.thumb_backoff_active(&job_key) || self.thumb_auto_retry_blocked(&job_key) {
                self.thumb_failed.insert(key.clone());
                self.thumb_textures.insert(key, None);
                return;
            }
            self.thumb_failures.remove(&job_key);
        }
        self.thumb_textures.entry(key.clone()).or_insert(None);
        self.thumb_failed.remove(&key);
        self.pool.submit(job_key, priority);
    }

    /// 用户点击失败缩略图上的「重试」：清空退避与失败计数后立即重新提交。
    pub fn retry_thumb_job(&mut self, path: &Path, page: usize) {
        self.submit_thumb_job_inner(path, page, 1, true);
    }

    pub fn touch_thumb(&mut self, path: &Path, page: usize) {
        let frame = self
            .ui_ctx
            .as_ref()
            .map(|ctx| ctx.cumulative_frame_nr())
            .unwrap_or(self.thumb_lru_frame);
        if frame != self.thumb_lru_frame {
            self.flush_thumb_lru_touches();
            self.thumb_lru_frame = frame;
        }
        let should_queue = self.with_thumb_key(path, page, |key| {
            self.thumb_textures.get(key).is_some_and(|tex| tex.is_some())
                && !self.thumb_lru_pending.contains(key)
        });
        if should_queue {
            self.thumb_lru_pending.push(ThumbKey {
                path: path.to_path_buf(),
                page,
            });
        }
    }

    pub(crate) fn flush_thumb_lru_touches(&mut self) {
        if self.thumb_lru_pending.is_empty() {
            return;
        }
        let pending: Vec<ThumbKey> = std::mem::take(&mut self.thumb_lru_pending);
        self.thumb_lru.retain(|k| !pending.contains(k));
        self.thumb_lru.extend(pending);
    }

    fn with_thumb_key<R>(&self, path: &Path, page: usize, f: impl FnOnce(&ThumbKey) -> R) -> R {
        let mut scratch = self.thumb_lookup_scratch.borrow_mut();
        scratch.path.clear();
        scratch.path.push(path);
        scratch.page = page;
        f(&scratch)
    }

    pub fn thumb_for_path(&self, path: &Path) -> Option<&TextureHandle> {
        self.with_thumb_key(path, 0, |k| {
            self.thumb_textures.get(k).and_then(|entry| entry.as_ref())
        })
    }

    pub fn thumb_for_page(&self, path: &Path, page: usize) -> Option<TextureHandle> {
        self.with_thumb_key(path, page, |k| {
            self.thumb_textures.get(k).and_then(|entry| entry.clone())
        })
    }

    pub fn thumb_snapshot_for_path(&self, path: &Path) -> (Option<TextureHandle>, bool) {
        self.with_thumb_key(path, 0, |k| {
            let entry = self.thumb_textures.get(k);
            let tex = entry.and_then(|v| v.as_ref()).cloned();
            let failed = entry.is_some_and(|v| v.is_none()) && self.thumb_failed.contains(k);
            (tex, failed)
        })
    }

    pub fn thumb_filter_options(&self) -> (Vec<String>, Vec<String>) {
        let mut cache = self.thumb_filter_cache.borrow_mut();
        if cache.exts_dirty {
            let mut exts: Vec<String> = self
                .all_files
                .iter()
                .filter_map(|p| p.extension().map(|e| e.to_string_lossy().to_lowercase()))
                .collect();
            exts.sort();
            exts.dedup();
            cache.exts = exts;
            cache.exts_dirty = false;
        }
        if cache.tags_rev != self.config.tags_rev {
            cache.tags = self.config.all_tags();
            cache.tags_rev = self.config.tags_rev;
        }
        (cache.exts.clone(), cache.tags.clone())
    }

    pub fn thumb_source_dimensions(&self, path: &Path, page: usize) -> Option<(u32, u32)> {
        self.thumb_dimensions
            .get(&ThumbKey {
                path: path.to_path_buf(),
                page,
            })
            .copied()
    }

    /// 该缩略图是否"加载失败"（区别于"尚未加载"）。main.rs 据此画破损图标。
    /// 重试期内为 true；超过重试间隔重新入队后回到 false（显示为加载中）。
    pub fn thumb_failed(&self, path: &Path, page: usize) -> bool {
        self.with_thumb_key(path, page, |k| {
            self.thumb_textures.get(k).is_some_and(|v| v.is_none())
                && self.thumb_failed.contains(k)
        })
    }

    /// 当前画面的 CPU 小图（用于柔焦色晕背景，无需回读 GPU 纹理）
    pub fn ambient_source(&self) -> (Option<PathBuf>, Option<Arc<image::RgbaImage>>) {
        let path = self.current_path().map(Path::to_path_buf);
        let view_ready = self.view.as_ref().map(|v| !v.provisional).unwrap_or(false)
            || self.engine.is_ready();
        let img = self
            .drag_preview
            .as_ref()
            .filter(|_| view_ready)
            .cloned();
        (path, img)
    }

    pub fn trigger_hud(&mut self) {
        self.hud_last_action = Some(Instant::now());
    }

    pub fn panels_must_exclude(win_width: f32) -> bool {
        win_width < 2.0 * crate::theme::DRAWER_W + 360.0 + 28.0 + 28.0
    }

    pub fn set_thumb_panel(&mut self, open: bool, win_width: f32) {
        if open && Self::panels_must_exclude(win_width) && self.info_open {
            self.info_open = false;
        }
        self.thumb_open = open;
        self.sync_ui_state_to_config();
    }

    pub fn set_info_panel(&mut self, open: bool, win_width: f32) {
        if open && Self::panels_must_exclude(win_width) && self.thumb_open {
            self.thumb_open = false;
        }
        self.info_open = open;
        self.sync_ui_state_to_config();
    }

    pub fn toggle_thumb_panel(&mut self, win_width: f32) {
        if !self.has_files() {
            self.toast("打开图片后可显示缩略图面板");
            return;
        }
        self.set_thumb_panel(!self.thumb_open, win_width);
    }

    pub fn toggle_info_panel(&mut self, win_width: f32) {
        if !self.has_files() {
            self.toast("打开图片后可显示信息面板");
            return;
        }
        self.set_info_panel(!self.info_open, win_width);
    }

    pub fn rotate_cw(&mut self) {
        self.target_angle_deg = (self.target_angle_deg / 90.0).round() * 90.0 + 90.0;
        self.trigger_hud();
    }
    pub fn rotate_ccw(&mut self) {
        self.target_angle_deg = (self.target_angle_deg / 90.0).round() * 90.0 - 90.0;
        self.trigger_hud();
    }
    pub fn toggle_flip_h(&mut self) {
        self.flip_h = !self.flip_h;
        self.trigger_hud();
    }
    pub fn toggle_flip_v(&mut self) {
        self.flip_v = !self.flip_v;
        self.trigger_hud();
    }

    pub fn fit_to_window(&mut self) {
        self.fit_mode = true;
        self.target_offset = Vec2::ZERO;
        self.offset = Vec2::ZERO;
        self.pan_velocity = Vec2::ZERO;
        self.trigger_hud();
    }

    pub fn actual_size(&mut self) {
        self.fit_mode = false;
        let zoom = 1.0 / self.pixels_per_point.max(0.5);
        self.zoom = zoom;
        self.target_zoom = zoom;
        self.target_offset = Vec2::ZERO;
        self.offset = Vec2::ZERO;
        self.pan_velocity = Vec2::ZERO;
        self.clamp_pan_offset();
        self.trigger_hud();
    }

    /// 以屏幕坐标 `screen_pos` 为锚点切到物理 1:1，使点击处像素在屏幕上保持不动。
    /// 对 1:1 绘制时的物理像素吸附做残差补偿，保证点击处的源像素在放大后仍落在原屏幕位置。
    pub fn actual_size_at(&mut self, screen_pos: Pos2, canvas_rect: Rect) {
        self.last_canvas_rect = Some(canvas_rect);
        let ppp = self.pixels_per_point.max(0.5);
        let origin = self.canvas_origin(canvas_rect);
        if self.fit_mode {
            self.zoom = self.target_zoom;
        }
        let center_before = origin + self.offset;
        let zoom_before = self.zoom.max(1e-6);
        let base_size = self.current_base_size();

        let zoom = 1.0 / ppp;
        let factor = zoom / zoom_before;
        let c = screen_pos - origin;
        let new_offset0 = (self.offset - c) * factor + c;
        self.fit_mode = false;
        self.zoom = zoom;
        self.target_zoom = zoom;
        self.offset = new_offset0;
        self.target_offset = new_offset0;
        self.clamp_pan_offset();

        if let Some((lw, lh)) = base_size {
            // 放大前屏幕点击位置对应的精确源坐标 u_b：
            let ub = (screen_pos.x - center_before.x) / zoom_before + lw * 0.5;
            let vb = (screen_pos.y - center_before.y) / zoom_before + lh * 0.5;
            // 引擎在 1:1 时物理左上角 tpx = round(center_phys - lw*0.5)，源像素 u 覆盖屏幕物理区间 [tpx+u, tpx+u+1)。
            // 令 u_b 的纹素中心 (floor(ub)+0.5) 尽量贴近点击物理像素位置，求出理想 tpx：
            let scale_phys = 1.0f32;
            let tpx = (screen_pos.x * ppp - (ub.floor() + 0.5) * scale_phys).round();
            let tpy = (screen_pos.y * ppp - (vb.floor() + 0.5) * scale_phys).round();
            let cx_target_phys = tpx + lw * 0.5 * scale_phys;
            let cy_target_phys = tpy + lh * 0.5 * scale_phys;
            self.offset = Vec2::new(cx_target_phys / ppp - origin.x, cy_target_phys / ppp - origin.y);
            self.target_offset = self.offset;
        }
        self.pan_velocity = Vec2::ZERO;
        self.trigger_hud();
    }

    pub fn zoom_by(&mut self, factor: f32, cursor_rel_center: Option<Vec2>) {
        // 以当前实际显示的缩放为基准，避免自适应模式下 zoom 变量未同步导致“滚轮第一下跳变”
        if self.fit_mode {
            self.zoom = self.target_zoom;
        }
        self.fit_mode = false;
        let base_zoom = self.target_zoom.max(1e-4);
        let scale = self.pixels_per_point.max(0.5);
        let new_zoom = (base_zoom * factor).clamp(0.02 / scale, 32.0 / scale);
        let actual_factor = new_zoom / base_zoom;
        if let Some(c) = cursor_rel_center {
            self.target_offset = (self.target_offset - c) * actual_factor + c;
        }
        self.target_zoom = new_zoom;
        // 即时生效（无拖尾阻尼），保证滚轮“指哪缩哪”绝不跟慢半拍
        self.zoom = self.target_zoom;
        self.offset = self.target_offset;
        self.pan_velocity = Vec2::ZERO;
        self.clamp_pan_offset();
        self.trigger_hud();
    }

    fn current_base_size(&self) -> Option<(f32, f32)> {
        if self.engine.is_ready_or_active() {
            if let Some((w, h)) = self.engine.logical_size() {
                if w > 0 && h > 0 {
                    return Some((w as f32, h as f32));
                }
            }
        }
        if let Some(v) = &self.view {
            let s = v.display_base_size();
            if s.x > 0.0 && s.y > 0.0 {
                return Some((s.x, s.y));
            }
        }
        if self.meta.width > 0 && self.meta.height > 0 {
            return Some((self.meta.width as f32, self.meta.height as f32));
        }
        None
    }

    pub fn clamp_pan_offset(&mut self) {
        let Some(canvas) = self.last_canvas_rect else { return };
        let Some((base_w, base_h)) = self.current_base_size() else { return };
        let w_pt = base_w * self.zoom;
        let h_pt = base_h * self.zoom;
        let (sin, cos) = self.angle_deg.to_radians().sin_cos();
        let half_w = ((w_pt * cos.abs() + h_pt * sin.abs()) * 0.5).abs();
        let half_h = ((w_pt * sin.abs() + h_pt * cos.abs()) * 0.5).abs();
        let origin = self.canvas_origin(canvas);
        let margin = 48.0_f32;
        let max_ox = (half_w + canvas.width() * 0.5 - margin).max(0.0);
        let max_oy = (half_h + canvas.height() * 0.5 - margin).max(0.0);
        // origin 相对画布中心有 bottom_reserve / toolbar_reserve 偏移，先按画布中心计算再换算回 origin 偏移
        let canvas_center = canvas.center();
        let cx_off = self.offset.x + (origin.x - canvas_center.x);
        let cy_off = self.offset.y + (origin.y - canvas_center.y);
        let nx = cx_off.clamp(-max_ox, max_ox) - (origin.x - canvas_center.x);
        let ny = cy_off.clamp(-max_oy, max_oy) - (origin.y - canvas_center.y);
        self.offset = Vec2::new(nx, ny);
        self.target_offset = self.offset;
    }

    /// 立即 1:1 平移（拖拽中零阻尼零惯性，松手即停，与 2345看图王一致）
    pub fn pan_by_delta(&mut self, d: Vec2) {
        self.target_offset += d;
        self.offset = self.target_offset;
        self.pan_velocity = Vec2::ZERO;
        self.clamp_pan_offset();
    }

    /// 图像未偏移时的屏幕中心（缩放光标锚点必须与绘制中心严格一致，否则缩放时画面会漂）
    pub fn canvas_origin(&self, canvas_rect: Rect) -> Pos2 {
        pos2(
            canvas_rect.center().x,
            canvas_rect.center().y - self.bottom_reserve * 0.5 - self.toolbar_reserve * 0.5,
        )
    }

    pub fn image_base_center(&self, canvas_rect: Rect) -> Pos2 {
        self.canvas_origin(canvas_rect)
    }

    pub fn rotated_base_size(&self, base_w: f32, base_h: f32) -> (f32, f32) {
        let rad = self.angle_deg.to_radians();
        let (s, c) = rad.sin_cos();
        (
            (base_w * c.abs() + base_h * s.abs()).max(1.0),
            (base_w * s.abs() + base_h * c.abs()).max(1.0),
        )
    }

    pub fn display_target_size(&self, base_w: f32, base_h: f32, canvas_size: Vec2) -> (Vec2, f32) {
        let target_rad = self.target_angle_deg.to_radians();
        let (ts, tc) = target_rad.sin_cos();
        let tw = base_w * tc.abs() + base_h * ts.abs();
        let th = base_w * ts.abs() + base_h * tc.abs();
        // 底部缩略图栏展开时给画布留出空间，浮动工具栏作为覆盖层不参与缩放计算。
        let pad_x = 48.0;
        let pad_y = 44.0 + self.toolbar_reserve + self.bottom_reserve.clamp(0.0, 220.0);
        let avail = (canvas_size - Vec2::new(pad_x, pad_y)).max(Vec2::new(40.0, 40.0));
        let fit_factor = (avail.x / tw.max(1.0))
            .min(avail.y / th.max(1.0))
            .min(1.0)
            .max(0.01);
        let factor = if self.fit_mode {
            fit_factor
        } else {
            self.target_zoom
        };
        let (dw, dh) = self.rotated_base_size(base_w, base_h);
        (Vec2::new(dw * factor, dh * factor), fit_factor)
    }

    pub fn update_gif(&mut self, ctx: &egui::Context) {
        if self.gif_frames.len() <= 1 {
            return;
        }
        let cur_frame = &self.gif_frames[self.gif_frame_idx % self.gif_frames.len()];
        let elapsed = self.gif_last_advance.elapsed().as_millis() as u32;
        if elapsed >= cur_frame.delay_ms {
            self.gif_last_advance = Instant::now();
            self.gif_frame_idx = (self.gif_frame_idx + 1) % self.gif_frames.len();
            if let Some(cur) = &mut self.view {
                let img = &self.gif_frames[self.gif_frame_idx].image;
                cur.texture.set(to_color_image(img), TextureOptions::LINEAR);
                self.meta.width = img.width();
                self.meta.height = img.height();
                ctx.request_repaint();
            }
        }
        let next = &self.gif_frames[self.gif_frame_idx];
        let elapsed = self.gif_last_advance.elapsed().as_millis() as u32;
        ctx.request_repaint_after(Duration::from_millis(
            next.delay_ms.saturating_sub(elapsed).max(10) as u64,
        ));
    }

    pub fn draw_pending_image(&mut self, ui: &mut Ui, canvas: Rect) -> bool {
        self.last_canvas_rect = Some(canvas);
        if let Some(image) = &self.pending_image {
            draw_canvas_quad(ui, canvas, &image.texture, &image.corners, 1.0);
            true
        } else {
            false
        }
    }

    pub fn image_contains(&self, pos: Pos2) -> bool {
        let Some(corners) = self
            .last_drawn_corners
            .or_else(|| self.pending_image.as_ref().map(|image| image.corners))
        else {
            return false;
        };
        let mut positive = false;
        let mut negative = false;
        for index in 0..4 {
            let a = corners[index];
            let b = corners[(index + 1) % 4];
            let side = (b.x - a.x) * (pos.y - a.y) - (b.y - a.y) * (pos.x - a.x);
            positive |= side > 0.5;
            negative |= side < -0.5;
        }
        !(positive && negative)
    }

    fn engine_showing_retained_view(&self) -> bool {
        let Some(view) = self.view.as_ref() else { return false };
        self.current_image_key().is_some_and(|ck| {
            view.key != ck
                && self.engine.is_key_active(&ck.path, ck.page)
                && !self.engine.is_ready()
        })
    }

    pub fn canvas_view_texture(&self) -> Option<TextureHandle> {
        let cur = self.current_image_key();
        let engine_fit_for_cur = cur.as_ref().and_then(|ck| {
            if self.engine.is_key_active(&ck.path, ck.page) {
                self.engine.fit_texture()
            } else {
                None
            }
        });
        let engine_ready = cur.as_ref().is_some_and(|ck| {
            self.engine.is_key_active(&ck.path, ck.page) && self.engine.is_ready()
        });
        if let Some(view) = self.view.as_ref() {
            if Some(&view.key) == cur.as_ref() {
                return if engine_ready {
                    engine_fit_for_cur.or_else(|| Some(view.texture.clone()))
                } else {
                    Some(view.texture.clone())
                };
            }
            if engine_ready {
                return engine_fit_for_cur.or_else(|| Some(view.texture.clone()));
            }
            if self.engine_showing_retained_view() || engine_fit_for_cur.is_none() {
                return Some(view.texture.clone());
            }
        }
        engine_fit_for_cur.or_else(|| self.view.as_ref().map(|v| v.texture.clone()))
    }

    pub fn base_size_for_texture(&self, tex: &TextureHandle) -> Vec2 {
        if let Some(view) = self.view.as_ref()
            && view.texture.id() == tex.id()
        {
            return view.display_base_size();
        }
        if let Some(ck) = self.current_image_key()
            && self.engine.is_key_active(&ck.path, ck.page)
            && let Some((w, h)) = self.engine.logical_size()
        {
            return Vec2::new(w as f32, h as f32);
        }
        if let Some(view) = self.view.as_ref()
            && self.current_image_key().as_ref() == Some(&view.key)
        {
            return view.display_base_size();
        }
        Vec2::new(tex.size()[0] as f32, tex.size()[1] as f32)
    }

    pub fn draw_canvas_image(
        &mut self,
        ui: &mut egui::Ui,
        canvas_rect: Rect,
        tex: &TextureHandle,
        _dt: f32,
    ) {
        self.last_canvas_rect = Some(canvas_rect);
        self.sync_pixels_per_point(ui.ctx().pixels_per_point());
        // 先同步并轮询引擎，再读取纹理与几何：新图 fit_tex 在本帧 poll 中刚就绪时，
        // 当帧立即按新图尺寸与 fit 缩放绘制，绝不出现“用旧图缩放画一帧新图、下一帧再缩回”的跳动。
        self.sync_engine_for_current(ui.ctx());
        self.engine.poll(ui.ctx());
        let engine_for_current = self.current_image_key().is_some_and(|ck| {
            self.engine.is_key_active(&ck.path, ck.page)
        });
        let checker = self.canvas_bg == CanvasBg::Checkerboard;

        if self.engine_showing_retained_view() {
            let draw_tex = self.view.as_ref().map(|v| v.texture.clone()).unwrap_or_else(|| tex.clone());
            let base_size = self.base_size_for_texture(&draw_tex);
            let (base_w, base_h) = (base_size.x, base_size.y);
            if self.fit_mode {
                let (_, fit_factor) = self.display_target_size(base_w, base_h, canvas_rect.size());
                self.target_zoom = fit_factor;
            }
            self.pan_velocity = Vec2::ZERO;
            self.zoom = self.target_zoom;
            self.offset = self.target_offset;
            self.angle_deg = self.target_angle_deg;
            self.flip_anim_h = if self.flip_h { -1.0 } else { 1.0 };
            self.flip_anim_v = if self.flip_v { -1.0 } else { 1.0 };
            self.lift_amount = 0.0;
            self.lift_active = false;
            self.clamp_pan_offset();
            let center = self.canvas_origin(canvas_rect) + self.offset;
            let (sin, cos) = self.angle_deg.to_radians().sin_cos();
            let (hw, hh) = (base_w * self.zoom * 0.5, base_h * self.zoom * 0.5);
            let (w, h) = (hw * self.flip_anim_h, hh * self.flip_anim_v);
            let corners = [(-w, -h), (w, -h), (w, h), (-w, h)]
                .map(|(x, y)| pos2(center.x + x * cos - y * sin, center.y + x * sin + y * cos));
            self.last_drawn_corners = Some(corners);
            draw_canvas_quad(ui, canvas_rect, &draw_tex, &corners, 1.0);
            self.loading = false;
            ui.ctx().request_repaint();
            return;
        }

        let base_size = self.base_size_for_texture(tex);
        let (base_w, base_h) = (base_size.x, base_size.y);
        let origin = self.canvas_origin(canvas_rect);
        let (_, fit_factor) = self.display_target_size(base_w, base_h, canvas_rect.size());
        if self.fit_mode {
            self.target_zoom = fit_factor;
        }

        self.pan_velocity = Vec2::ZERO;
        self.zoom = self.target_zoom;
        self.offset = self.target_offset;
        self.flip_anim_h = if self.flip_h { -1.0 } else { 1.0 };
        self.flip_anim_v = if self.flip_v { -1.0 } else { 1.0 };
        self.angle_deg = self.target_angle_deg;
        self.lift_amount = 0.0;
        self.lift_active = false;
        self.clamp_pan_offset();
        let center = origin + self.offset;
        let rad = self.angle_deg.to_radians();
        let (sin, cos) = rad.sin_cos();
        let (hw, hh) = (base_w * self.zoom * 0.5, base_h * self.zoom * 0.5);
        let (w, h) = (hw * self.flip_anim_h, hh * self.flip_anim_v);
        let corners = [(-w, -h), (w, -h), (w, h), (-w, h)]
            .map(|(x, y)| pos2(center.x + x * cos - y * sin, center.y + x * sin + y * cos));
        let engine_handled = engine_for_current
            && self.engine.draw(
                ui,
                canvas_rect,
                tex,
                center,
                self.zoom,
                rad,
                self.flip_h,
                self.flip_v,
                checker,
            );

        if engine_handled {
            self.last_drawn_corners = Some(corners);
            self.raster_detail = None;
            self.loading = false;
        } else {
            self.last_drawn_corners = Some(corners);
            draw_canvas_quad(ui, canvas_rect, tex, &corners, 1.0);
            if !engine_for_current {
                self.draw_raster_detail_overlay(
                    ui,
                    canvas_rect,
                    center,
                    base_size,
                    self.zoom,
                    self.flip_anim_h,
                    self.flip_anim_v,
                    cos,
                    sin,
                );
            } else {
                self.raster_detail = None;
            }
        }

        if (self.zoom - self.target_zoom).abs() > 0.0001
            || (self.offset - self.target_offset).length_sq() > 0.01
            || (self.angle_deg - self.target_angle_deg).abs() > 0.05

        {
            ui.ctx().request_repaint();
        }
    }

    fn draw_raster_detail_overlay(
        &mut self,
        ui: &mut Ui,
        clip: Rect,
        center: Pos2,
        base_size: Vec2,
        scale: f32,
        flip_h: f32,
        flip_v: f32,
        cos: f32,
        sin: f32,
    ) {
        if self.gif_frames.len() > 1 {
            self.raster_detail = None;
            return;
        }
        let Some((key, source_width, source_height, preview_density)) = self
            .view
            .as_ref()
            .filter(|view| {
                !view.provisional
                    && matches!(view.kind, FileKind::Raster | FileKind::Tiff)
            })
            .map(|view| {
                let [preview_width, preview_height] = view.texture.size();
                (
                    view.key.clone(),
                    view.meta.width,
                    view.meta.height,
                    (preview_width as f32 / base_size.x.max(1.0))
                        .min(preview_height as f32 / base_size.y.max(1.0)),
                )
            })
        else {
            return;
        };
        if source_width == 0 || source_height == 0 {
            return;
        }

        let screen_density = scale * self.pixels_per_point;
        if screen_density <= preview_density * 1.04 {
            return;
        }
        let Some(visible) = visible_source_bounds(
            clip,
            center,
            base_size,
            scale,
            flip_h,
            flip_v,
            cos,
            sin,
        ) else {
            return;
        };
        let source_size = [source_width, source_height];
        let Some(requested) = padded_raster_region(visible, source_size) else {
            return;
        };

        let tile_covers_view = self.raster_detail.as_ref().is_some_and(|tile| {
            tile.key == key
                && raster_region_contains(
                    [
                        tile.x as f32,
                        tile.y as f32,
                        tile.x as f32 + tile.texture.size()[0] as f32,
                        tile.y as f32 + tile.texture.size()[1] as f32,
                    ],
                    visible,
                )
        });
        if !tile_covers_view {
            self.request_raster_detail(ui.ctx(), key.clone(), requested);
        }
        if !tile_covers_view {
            return;
        }

        let Some(tile) = self.raster_detail.as_ref() else {
            return;
        };
        let tile_width = tile.texture.size()[0] as f32;
        let tile_height = tile.texture.size()[1] as f32;
        let tile_corners = [
            (tile.x as f32, tile.y as f32),
            (tile.x as f32 + tile_width, tile.y as f32),
            (tile.x as f32 + tile_width, tile.y as f32 + tile_height),
            (tile.x as f32, tile.y as f32 + tile_height),
        ]
        .map(|(x, y)| {
            let local_x = (x - base_size.x * 0.5) * scale * flip_h;
            let local_y = (y - base_size.y * 0.5) * scale * flip_v;
            pos2(
                center.x + local_x * cos - local_y * sin,
                center.y + local_x * sin + local_y * cos,
            )
        });
        draw_textured_quad(ui, clip, &tile.texture, &tile_corners, Color32::WHITE);
    }

    fn request_raster_detail(&mut self, ctx: &egui::Context, key: ImageKey, region: [u32; 4]) {
        if self.raster_detail_failed.as_ref() == Some(&key) {
            return;
        }
        if self.raster_detail_inflight.is_some() {
            return;
        }
        if self
            .raster_detail_last_req
            .as_ref()
            .is_some_and(|(last_key, at)| {
                last_key == &key && at.elapsed() < Duration::from_millis(100)
            })
        {
            return;
        }

        self.raster_detail_serial = self.raster_detail_serial.wrapping_add(1);
        let serial = self.raster_detail_serial;
        self.raster_detail_inflight = Some((serial, key.clone()));
        self.raster_detail_last_req = Some((key.clone(), Instant::now()));
        let tx = self.raster_detail_tx.clone();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let stamp = crate::worker::file_stamp(&key.path);
            let result = crate::fast_preview::decode_raster_region(&key.path, key.page, region);
            let _ = tx.send((serial, key, stamp, result));
            ctx.request_repaint();
        });
    }

    fn drain_raster_detail_results(&mut self, ctx: &egui::Context) {
        if self.gif_frames.len() > 1 {
            self.raster_detail = None;
            self.raster_detail_inflight = None;
            while self.raster_detail_rx.try_recv().is_ok() {}
            return;
        }
        while let Ok((serial, key, stamp, result)) = self.raster_detail_rx.try_recv() {
            if self
                .raster_detail_inflight
                .as_ref()
                .is_some_and(|(current_serial, _)| *current_serial == serial)
            {
                self.raster_detail_inflight = None;
            }
            if !self.stamp_matches_accepted(&key.path, stamp) {
                continue;
            }
            let Ok(region) = result else {
                if self.current_image_key().as_ref() == Some(&key) {
                    self.raster_detail_failed = Some(key);
                }
                continue;
            };
            if self.current_image_key().as_ref().is_some_and(|ck| {
                self.kind.is_some_and(|k| self.is_engine_managed_key(ck, k))
            }) {
                continue;
            }
            if !self.view.as_ref().is_some_and(|view| {
                view.key == key
                    && !view.provisional
                    && matches!(view.kind, FileKind::Raster | FileKind::Tiff)
            }) {
                continue;
            }
            let texture = upload_color_image(
                ctx,
                to_color_image(&region.rgba),
                &format!("raster-detail-{}-{serial}", key.path.to_string_lossy()),
            );
            self.raster_detail = Some(RasterDetail {
                key,
                x: region.x,
                y: region.y,
                texture,
            });
        }
    }

    /// 拎起原文件。只有需要位图的接收方请求像素时才解码。
    pub fn trigger_file_drag(&mut self, path: &Path) -> Result<bool, String> {
        let source = crate::platform::DragPixelSource {
            page: self.page,
            angle: (self.target_angle_deg.round() as i32).rem_euclid(360),
            flip_h: self.flip_h,
            flip_v: self.flip_v,
        };
        self.run_drag(path, source, self.drag_preview.clone())
    }

    pub fn trigger_thumb_drag(
        &mut self,
        path: &Path,
        page: usize,
    ) -> Result<bool, String> {
        self.run_drag(
            path,
            crate::platform::DragPixelSource {
                page,
                ..Default::default()
            },
            None,
        )
    }

    fn run_drag(
        &mut self,
        path: &Path,
        source: crate::platform::DragPixelSource,
        preview: Option<Arc<image::RgbaImage>>,
    ) -> Result<bool, String> {
        self.suppress_drag_until_release = true;
        self.press_started = None;
        self.lift_active = false;
        self.panning_active = false;
        self.gesture_latched_pan = false;
        self.gesture_latched_lift = false;
        let result = crate::platform::begin_image_drag(crate::platform::DragSpec {
            path: path.to_path_buf(),
            pixels: None,
            pixel_source: Some(source),
            preview,
        });
        self.post_ole_release_pending = true;
        result
    }

    pub fn open_in_ps(&mut self, path: &Path) {
        match crate::platform::open_in_photoshop(path) {
            Ok(()) => self.toast_accent("已在 Photoshop 中打开"),
            Err(e) => {
                self.toast_error(e);
            }
        }
    }

    pub fn copy_image_async(&mut self) {
        let Some(path) = self.current_path().map(|p| p.to_path_buf()) else {
            return;
        };
        let page = self.page;
        let anim_frame = self.current_animation_frame();
        let angle = ((self.target_angle_deg.round() as i32) % 360 + 360) % 360;
        let fh = self.flip_h;
        let fv = self.flip_v;
        // 解码 + 写剪贴板都在后台线程；完成后再提示成功或失败，不再先报成功再静默失败
        let tx = self.copy_done_tx.clone();
        let ctx = self.ui_ctx.clone();
        std::thread::spawn(move || {
            let decoded = if let Some(frame) = anim_frame {
                Ok(frame.as_ref().clone())
            } else {
                decode::decode_for_clipboard(&path, page).map(|d| d.rgba.as_ref().clone())
            };
            let result = decoded.and_then(|rgba| {
                let mut img = transform_image(&rgba, angle, fh, fv);
                let raw = std::mem::take(&mut img);
                let (w, h) = (raw.width() as usize, raw.height() as usize);
                crate::platform::copy_image_to_clipboard(raw.as_raw(), w, h)
            });
            let _ = tx.send(result);
            if let Some(ctx) = ctx {
                ctx.request_repaint();
            }
        });
    }

    pub fn export_png(&mut self) {
        self.export_image(ExportFormat::Png);
    }

    pub fn export_image(&mut self, format: ExportFormat) {
        let Some(path) = self.current_path().map(|p| p.to_path_buf()) else {
            return;
        };
        if self.png_export_preparing {
            self.toast("正在准备导出，请稍候…");
            return;
        }
        if self.png_export_target.is_some() {
            self.toast("导出窗口已打开，请先完成或取消");
            return;
        }
        self.png_export_format = format;
        self.png_export_native_dims = None;
        let (ext, filter_name) = match format {
            ExportFormat::Png => ("png", "PNG 图片"),
            ExportFormat::Jpeg { .. } => ("jpg", "JPG 图片"),
            ExportFormat::WebP => ("webp", "WebP 图片"),
        };
        let default_name = path
            .file_stem()
            .and_then(|s| s.to_str())
            .map(|s| format!("{s}.{ext}"))
            .unwrap_or_else(|| format!("export.{ext}"));
        let Some(target) = rfd::FileDialog::new()
            .add_filter(filter_name, &[ext])
            .set_file_name(&default_name)
            .set_directory(path.parent().unwrap_or_else(|| Path::new(".")))
            .save_file()
        else {
            return;
        };
        let target = ensure_extension(target, ext);
        let page = self.page;
        let kind = self.kind.unwrap_or_else(|| decode::detect_kind(&path));
        let anim_frame = self.current_animation_frame();
        let angle = ((self.target_angle_deg.round() as i32) % 360 + 360) % 360;
        let fh = self.flip_h;
        let fv = self.flip_v;
        // 解码 + 旋转翻转放到后台线程；完成后才弹出尺寸对话框，UI 线程不再卡顿
        self.png_export_preparing = true;
        self.toast("正在准备导出…");
        let tx = self.export_done_tx.clone();
        let ctx = self.ui_ctx.clone();
        std::thread::spawn(move || {
            let decoded = decode_export_rgba_source(&path, page, kind, anim_frame);
            let event = match decoded {
                Ok(rgba) => {
                    let flat = if matches!(format, ExportFormat::Jpeg { .. }) {
                        flatten_over_white(&rgba)
                    } else {
                        rgba
                    };
                    let image = transform_image(&flat, angle, fh, fv);
                    let native_dims = (image.width(), image.height());
                    ExportEvent::Prepared {
                        target,
                        image,
                        native_dims,
                    }
                }
                Err(e) => ExportEvent::PrepareFailed(format!("导出失败：{e}")),
            };
            let _ = tx.send(event);
            if let Some(ctx) = ctx {
                ctx.request_repaint();
            }
        });
    }

    pub fn png_export_dimensions(&self) -> Option<(u32, u32)> {
        let source = self.png_export_source.as_ref()?;
        let (source_w, source_h) = source.dimensions();
        if source_w == 0 || source_h == 0 {
            return None;
        }
        if self.png_export_size_mode == PngExportSizeMode::Original {
            return Some((source_w, source_h));
        }
        let (width, height) = match self.png_export_size_mode {
            PngExportSizeMode::Original => (source_w, source_h),
            PngExportSizeMode::Percent => {
                let percent = match self.png_export_percent {
                    PngExportPercent::P25 => 25,
                    PngExportPercent::P50 => 50,
                    PngExportPercent::P75 => 75,
                    PngExportPercent::Custom => self.png_export_custom_percent,
                };
                if percent == 0 || percent > 1000 {
                    return None;
                }
                let width = (u64::from(source_w) * u64::from(percent) + 50) / 100;
                let height = (u64::from(source_h) * u64::from(percent) + 50) / 100;
                (
                    u32::try_from(width.max(1)).ok()?,
                    u32::try_from(height.max(1)).ok()?,
                )
            }
            PngExportSizeMode::Width => {
                let width = self.png_export_width;
                if width == 0 {
                    return None;
                }
                let height = (u64::from(source_h) * u64::from(width) + u64::from(source_w) / 2)
                    / u64::from(source_w);
                (width, u32::try_from(height.max(1)).ok()?)
            }
            PngExportSizeMode::Height => {
                let height = self.png_export_height;
                if height == 0 {
                    return None;
                }
                let width = (u64::from(source_w) * u64::from(height) + u64::from(source_h) / 2)
                    / u64::from(source_h);
                (u32::try_from(width.max(1)).ok()?, height)
            }
        };
        // Keep a mistaken custom value from attempting an unbounded allocation.
        let pixels = u64::from(width).saturating_mul(u64::from(height));
        if width > 32_768 || height > 32_768 || pixels > 64_000_000 {
            return None;
        }
        Some((width, height))
    }

    /// 导出弹窗「原始尺寸」显示值：优先取后台计算的真实原生像素尺寸。
    pub fn png_export_source_dims(&self) -> (u32, u32) {
        if let Some(dims) = self.png_export_native_dims {
            return dims;
        }
        self.png_export_source
            .as_ref()
            .map(|img| (img.width(), img.height()))
            .unwrap_or((0, 0))
    }

    pub fn quick_export_png(&mut self) {
        if self.png_export_preparing {
            self.toast("正在准备导出，请稍候…");
            return;
        }
        let Some(path) = self.current_path().map(Path::to_path_buf) else {
            self.toast("请先打开一张图片再快速导出");
            return;
        };
        let dir = path.parent().unwrap_or_else(|| Path::new("."));
        let stem = path
            .file_stem()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| "image".into());
        let Some(target) = next_available_export_path(dir, &stem, "png", &path) else {
            self.toast_error("无法在原图目录创建导出文件名");
            return;
        };
        let page = self.page;
        let kind = self.kind.unwrap_or_else(|| decode::detect_kind(&path));
        let anim_frame = self.current_animation_frame();
        let angle = ((self.target_angle_deg.round() as i32) % 360 + 360) % 360;
        let fh = self.flip_h;
        let fv = self.flip_v;
        self.png_export_preparing = true;
        self.png_export_format = ExportFormat::Png;
        self.png_export_size_mode = PngExportSizeMode::Original;
        self.toast("正在快速导出原尺寸 PNG…");
        let tx = self.export_done_tx.clone();
        let ctx = self.ui_ctx.clone();
        std::thread::spawn(move || {
            let decoded = decode_export_rgba_source(&path, page, kind, anim_frame);
            let event = match decoded {
                Ok(rgba) => {
                    let img = transform_image(&rgba, angle, fh, fv);
                    match file_ops::save_image_to_path_with_icc(
                        &img,
                        &target,
                        ExportFormat::Png,
                        crate::icc::srgb_icc_bytes().map(|v| v.as_slice()),
                    ) {
                        Ok(()) => ExportEvent::QuickSaved {
                            name: target.file_name().unwrap_or_default().to_string_lossy().to_string(),
                        },
                        Err(e) => ExportEvent::SaveFailed(format!("快速导出失败：{e}")),
                    }
                }
                Err(e) => ExportEvent::PrepareFailed(format!("快速导出失败：{e}")),
            };
            let _ = tx.send(event);
            if let Some(ctx) = ctx {
                ctx.request_repaint();
            }
        });
    }

    pub fn cancel_png_export(&mut self) {
        self.png_export_target = None;
        self.png_export_source = None;
        self.png_export_native_dims = None;
    }

    pub fn remove_from_list_current(&mut self) {
        if let Some(idx) = self.current_idx {
            self.remove_at(idx);
        } else if let Some(pinned) = self.pinned_filter_view.take() {
            self.all_files.retain(|p| norm_key(p) != norm_key(&pinned));
            self.file_snapshots.remove(&norm_key(&pinned));
            if self.files.is_empty() {
                self.clear_current_to_home();
            }
        }
    }

    pub fn confirm_png_export(&mut self) {
        let Some((width, height)) = self.png_export_dimensions() else {
            self.toast_error("导出尺寸无效，请输入合理的宽度、高度或百分比");
            return;
        };
        let Some(target) = self.png_export_target.take() else {
            self.png_export_source = None;
            return;
        };
        let Some(source) = self.png_export_source.take() else {
            self.toast_error("导出失败：没有可用的图像数据");
            return;
        };
        self.png_export_native_dims = None;
        // 缩放（Lanczos3）与 PNG 写盘都放到后台线程，完成后再提示，UI 线程不再卡顿
        self.toast("正在导出…");
        let format = match self.png_export_format {
            ExportFormat::Png => ExportFormat::Png,
            ExportFormat::Jpeg { .. } => ExportFormat::Jpeg {
                quality: self.png_export_jpeg_quality.clamp(10, 100),
            },
            ExportFormat::WebP => ExportFormat::WebP,
        };
        let tx = self.export_done_tx.clone();
        let ctx = self.ui_ctx.clone();
        std::thread::spawn(move || {
            let resized = if source.dimensions() == (width, height) {
                source
            } else {
                image::imageops::resize(
                    &source,
                    width,
                    height,
                    image::imageops::FilterType::Lanczos3,
                )
            };
            let image = if matches!(format, ExportFormat::Jpeg { .. }) {
                flatten_over_white(&resized)
            } else {
                resized
            };
            let event = match file_ops::save_image_to_path_with_icc(
                &image,
                &target,
                format,
                crate::icc::srgb_icc_bytes().map(|v| v.as_slice()),
            ) {
                Ok(()) => ExportEvent::Saved {
                    name: target
                        .file_name()
                        .unwrap_or_default()
                        .to_string_lossy()
                        .to_string(),
                    target: target.clone(),
                    width,
                    height,
                    refresh_current: true,
                },
                Err(e) => ExportEvent::SaveFailed(e),
            };
            let _ = tx.send(event);
            if let Some(ctx) = ctx {
                ctx.request_repaint();
            }
        });
    }

    pub fn paste_clipboard(&mut self) {
        match crate::platform::paste_from_clipboard() {
            Ok(crate::platform::PasteContent::Files(files)) => {
                self.open_paths(files);
            }
            Ok(crate::platform::PasteContent::Image(img)) => {
                self.paste_counter += 1;
                let stamp = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs())
                    .unwrap_or(0);
                let dir = std::env::temp_dir().join("kakaview-paste");
                let _ = std::fs::create_dir_all(&dir);
                let out = dir.join(format!("paste-{stamp}-{}.png", self.paste_counter));
                match img.save_with_format(&out, image::ImageFormat::Png) {
                    Ok(()) => {
                        self.files.push(out);
                        let idx = self.files.len() - 1;
                        self.select_index(idx, 1.0);
                        self.toast_accent("已粘贴图片");
                    }
                    Err(e) => self.toast_error(format!("保存剪贴板图片失败：{e}")),
                }
            }
            Ok(crate::platform::PasteContent::Text(t)) => {
                let p = PathBuf::from(t.trim().trim_matches('"'));
                if p.is_file() || p.is_dir() {
                    self.open_target(&p);
                } else {
                    self.toast("剪贴板文本不是有效的文件路径");
                }
            }
            Err(e) => self.toast_error(e),
        }
    }

    pub fn delete_current_to_recycle_bin(&mut self) {
        self.request_delete_current();
    }

    fn delete_paths_now(&mut self, paths: &[PathBuf]) {
        if paths.is_empty() {
            return;
        }
        let expected = if self.pending_delete_stamps.is_empty() {
            self.establish_baseline_for_paths(paths);
            match self.accepted_delete_stamps(paths) {
                Some(stamps) => stamps,
                None => {
                    self.cancel_pending_delete();
                    self.toast_error("删除目标已被外部修改或移除，已取消删除，请核对后重试");
                    return;
                }
            }
        } else {
            self.pending_delete_stamps.clone()
        };
        if !self.delete_stamps_match_current(paths, &expected) {
            self.cancel_pending_delete();
            self.toast_error("删除目标已被外部修改或移除，已取消删除，请核对后重试");
            return;
        }
        self.cancel_pending_delete();
        self.slideshow_active = false;
        self.rotate_save_confirm = false;
        self.rename_target = None;
        self.pdf_password_target = None;

        let old_cur_path = self.current_path().map(Path::to_path_buf);
        let old_cur_idx = self.current_idx.unwrap_or(0);
        let mut requested: Vec<PathBuf> = Vec::new();
        let mut seen_req = HashSet::new();
        for p in paths {
            if seen_req.insert(norm_key(p)) {
                requested.push(p.clone());
            }
        }

        let mut succeeded: Vec<PathBuf> = Vec::new();
        let mut recycle_ok: Vec<PathBuf> = Vec::new();
        let mut failures: Vec<(PathBuf, String)> = Vec::new();
        for path in &requested {
            let is_temp = crate::platform::is_app_temp_image(path) || is_paste_temp_path(path);
            let attempt = || {
                if is_temp {
                    std::fs::remove_file(path).map_err(|e| e.to_string())
                } else {
                    crate::platform::move_to_recycle_bin(path)
                }
            };
            let mut res = attempt();
            for _ in 0..3 {
                if res.is_ok() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(30));
                res = attempt();
            }
            match res {
                Ok(()) => {
                    if !is_temp {
                        recycle_ok.push(path.clone());
                    }
                    succeeded.push(path.clone());
                }
                Err(e) => failures.push((path.clone(), e)),
            }
        }

        let ok_norms: HashSet<String> = succeeded.iter().map(|p| norm_key(p)).collect();
        if ok_norms.is_empty() {
            if let Some((_, err)) = failures.first() {
                self.toast_error(format!("删除失败：{err}"));
            }
            return;
        }

        let deleted_cur_idx = self.files.iter().position(|p| ok_norms.contains(&norm_key(p)));
        let current_deleted = old_cur_path
            .as_ref()
            .is_some_and(|p| ok_norms.contains(&norm_key(p)));

        for p in &succeeded {
            self.release_path_resources(p);
            let pn = norm_key(p);
            self.thumb_textures.retain(|k, _| norm_key(&k.path) != pn);
            self.thumb_dimensions.retain(|k, _| norm_key(&k.path) != pn);
            self.thumb_failed.retain(|k| norm_key(&k.path) != pn);
            self.thumb_failures.retain(|k, _| match k {
                JobKey::Thumb { path: tp, .. } => norm_key(tp) != pn,
                _ => true,
            });
            self.thumb_password_failed.retain(|k| match k {
                JobKey::Thumb { path: tp, .. } => norm_key(tp) != pn,
                _ => true,
            });
            self.pdf_page_count_hint.retain(|k, _| norm_key(k) != pn);
            self.cancelled_password_paths.remove(&pn);
        }
        self.files.retain(|p| !ok_norms.contains(&norm_key(p)));
        self.all_files.retain(|p| !ok_norms.contains(&norm_key(p)));
        self.multi_selected.retain(|p| !ok_norms.contains(&norm_key(p)));
        self.file_snapshots.retain(|k, _| !ok_norms.contains(k));
        self.last_engine_sync = None;

        let recycled_count = recycle_ok.len();
        if recycled_count > 0 {
            self.push_undo(UndoEntry::Recycle(recycle_ok));
        }

        if self.files.is_empty() {
            if !self.all_files.is_empty() {
                // 例如筛选结果里的图被删空：清掉筛选回到全集，绝不残留幽灵图
                self.browse_filter = BrowseFilter::default();
                self.search_query.clear();
                self.pinned_filter_view = None;
                self.current_idx = None;
                self.refresh_browse_view();
            } else {
                self.clear_current_to_home();
                self.error = None;
            }
        } else if current_deleted {
            self.pinned_filter_view = None;
            let next_idx = deleted_cur_idx.unwrap_or(old_cur_idx).min(self.files.len() - 1);
            self.current_idx = None;
            self.select_index(next_idx, 1.0);
        } else if let Some(cur) = &old_cur_path {
            let cn = norm_key(cur);
            if let Some(new_i) = self.files.iter().position(|p| norm_key(p) == cn) {
                self.pinned_filter_view = None;
                self.current_idx = Some(new_i);
                self.selection_anchor = Some(new_i);
            }
        }

        let ok_count = succeeded.len();
        let fail_count = failures.len();
        if fail_count > 0 {
            let detail = failures
                .first()
                .map(|(p, e)| {
                    format!(
                        "；例如 {}：{}",
                        p.file_name().unwrap_or_default().to_string_lossy(),
                        e
                    )
                })
                .unwrap_or_default();
            self.toast_error(format!("已删除 {ok_count} 个，{fail_count} 个删除失败{detail}"));
        } else if ok_count > 1 {
            if recycled_count > 0 {
                self.toast_accent(format!("已将 {ok_count} 个文件移入回收站（按 Ctrl+Z 可撤销）"));
            } else {
                self.toast(format!("已删除 {ok_count} 个临时文件"));
            }
        } else if let Some(first) = succeeded.first() {
            let fname = first.file_name().unwrap_or_default().to_string_lossy().to_string();
            let is_temp = crate::platform::is_app_temp_image(first) || is_paste_temp_path(first);
            if is_temp {
                self.toast(format!("已删除：{fname}"));
            } else {
                self.toast_accent(format!("已移入回收站：{fname}（可在系统回收站还原，Ctrl+Z 撤销）"));
            }
        }
    }

    pub fn handle_shortcuts(
        &mut self,
        ctx: &egui::Context,
        fullscreen: &mut bool,
        cursor_rel_center: Option<Vec2>,
        canvas_menu_open: bool,
    ) {
        if self.goto_page_open
            && ctx.input(|i| {
                i.events.iter().any(|e| {
                    matches!(
                        e,
                        egui::Event::Key {
                            key: egui::Key::G,
                            pressed: true,
                            modifiers,
                            ..
                        } if !modifiers.ctrl && !modifiers.alt
                    )
                })
            })
        {
            ctx.input_mut(|i| {
                i.events
                    .retain(|e| !matches!(e, egui::Event::Key { key: egui::Key::G, .. }));
            });
            self.goto_page_text = (self.page + 1).to_string();
            ctx.data_mut(|d| d.insert_temp(egui::Id::new("goto-page-reselect"), true));
            ctx.memory_mut(|m| m.request_focus(egui::Id::new("goto-page-inline-input")));
            return;
        }
        // 只有真正的文本输入框聚焦时才拦截键盘；普通按钮获得焦点绝不能吞掉 B / Tab / 方向键等看图快捷键
        let text_focused = ctx.text_edit_focused();
        if text_focused {
            let mut action: Option<&'static str> = None;
            ctx.input(|i| {
                if i.modifiers.ctrl && !i.modifiers.alt {
                    if i.modifiers.shift && i.key_pressed(egui::Key::F) {
                        action = Some("search");
                    } else if !i.modifiers.shift && i.key_pressed(egui::Key::O) {
                        action = Some("open");
                    }
                }
            });
            match action {
                Some("open") => self.open_dialog(),
                Some("search") => {
                    if self.has_files() {
                        ctx.memory_mut(|m| m.stop_text_input());
                        self.set_thumb_panel(true, ctx.content_rect().width());
                        self.thumb_mode = ThumbStripMode::Files;
                        self.focus_thumb_search = true;
                    }
                }
                _ => {}
            }
            return;
        }
        // 画布右键菜单开着时，非 Esc 快捷键不穿透到画布；Esc 由外层窗口逻辑处理
        if canvas_menu_open
            || egui::Popup::is_any_open(ctx)
            || self.goto_page_open
            || self.rename_target.is_some()
            || self.rotate_save_confirm
            || self.pdf_password_target.is_some()
            || self.png_export_target.is_some()
            || self.png_export_preparing
            || !self.pending_delete_paths.is_empty()
            || self.show_menu
            || self.context_menu_path.is_some()
        {
            return;
        }
        let button_focused = ctx.memory(|m| m.focused()).is_some_and(|id| id != egui::Id::new("canvas-area"));
        let win_width = ctx.content_rect().width();
        let mut action: Option<&'static str> = None;
        ctx.input(|i| {
            if i.modifiers.alt {
                return;
            }
            if i.modifiers.ctrl {
                if i.key_pressed(egui::Key::O) {
                    action = Some("open");
                } else if i.key_pressed(egui::Key::V) {
                    action = Some("paste");
                } else if i.key_pressed(egui::Key::C) && !i.modifiers.shift {
                    action = Some("copy_img");
                } else if i.key_pressed(egui::Key::A) && !i.modifiers.shift {
                    action = Some("select_all");
                } else if i.key_pressed(egui::Key::S) {
                    action = if i.modifiers.shift { Some("export_jpg") } else { Some("save") };
                } else if i.key_pressed(egui::Key::Plus) || i.key_pressed(egui::Key::Equals) {
                    action = Some("zoom_in");
                } else if i.key_pressed(egui::Key::Minus) {
                    action = Some("zoom_out");
                } else if i.key_pressed(egui::Key::W) {
                    action = Some("close_home");
                } else if i.key_pressed(egui::Key::Num0) {
                    action = Some("fit");
                } else if i.key_pressed(egui::Key::K) {
                    action = Some("lock_zoom");
                } else if i.key_pressed(egui::Key::B) {
                    action = Some("birdseye");
                } else if i.key_pressed(egui::Key::D) {
                    action = Some("favorite");
                } else if i.key_pressed(egui::Key::T) {
                    action = Some("thumbs");
                } else if i.key_pressed(egui::Key::ArrowRight) {
                    action = Some("file_next");
                } else if i.key_pressed(egui::Key::ArrowLeft) {
                    action = Some("file_prev");
                } else if i.key_pressed(egui::Key::F) {
                    if i.modifiers.shift {
                        action = Some("search");
                    } else {
                        action = Some("fullscreen");
                    }
                }
                return;
            }
            // 缩略图是竖排的：↑/↓ 也翻页；←/→ 保留兼容老习惯（四个键互不冲突）
            if i.key_pressed(egui::Key::ArrowRight) || i.key_pressed(egui::Key::ArrowDown) {
                action = Some("next");
            } else if i.key_pressed(egui::Key::ArrowLeft) || i.key_pressed(egui::Key::ArrowUp) {
                action = Some("prev");
            } else if i.key_pressed(egui::Key::PageDown) {
                action = Some("page_next");
            } else if i.key_pressed(egui::Key::PageUp) {
                action = Some("page_prev");

            } else if i.key_pressed(egui::Key::Home) {
                action = Some("home");
            } else if i.key_pressed(egui::Key::End) {
                action = Some("end");
            } else if i.key_pressed(egui::Key::Plus) || i.key_pressed(egui::Key::Equals) {
                action = Some("zoom_in");
            } else if i.key_pressed(egui::Key::Minus) {
                action = Some("zoom_out");
            } else if i.key_pressed(egui::Key::Num0) {
                action = Some("fit");
            } else if i.key_pressed(egui::Key::F) {
                action = Some("fit");
            } else if i.key_pressed(egui::Key::R) {
                if i.modifiers.shift {
                    action = Some("rot_ccw");
                } else {
                    action = Some("rot_cw");
                }
            } else if i.key_pressed(egui::Key::L) && !i.modifiers.shift {
                action = Some("rot_ccw");
            } else if i.key_pressed(egui::Key::H) {
                if !i.modifiers.shift {
                    action = Some("flip_h");
                }
            } else if i.key_pressed(egui::Key::V) && !i.modifiers.shift {
                action = Some("flip_v");
            } else if i.key_pressed(egui::Key::I) && !i.modifiers.shift {
                action = Some("info");
            } else if i.key_pressed(egui::Key::B) && !i.modifiers.shift {
                action = Some("thumbs");
            } else if i.key_pressed(egui::Key::Num1) {
                action = Some("actual");
            } else if i.key_pressed(egui::Key::M) && !i.modifiers.shift {
                action = Some("toggle_move_mode");
            } else if i.key_pressed(egui::Key::F11) {
                action = Some("fullscreen");
            } else if i.key_pressed(egui::Key::Delete) {
                action = Some("delete");
            } else if !text_focused
                && !button_focused
                && i.events.iter().any(|e| {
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
            {
                action = Some("fullscreen");
            } else if i.key_pressed(egui::Key::G) && !i.modifiers.shift {
                action = Some("goto_page");
            } else if i.key_pressed(egui::Key::P) && !i.modifiers.shift {
                action = Some("ps");
            } else if i.key_pressed(egui::Key::F2) {
                action = Some("rename");
            } else if i.key_pressed(egui::Key::F5) {
                action = Some("slideshow");
            } else if i.key_pressed(egui::Key::S) && !i.modifiers.shift {
                action = Some("rotate_save");
            }
        });

        let Some(act) = action else { return };
        if button_focused && matches!(act, "next" | "prev") {
            // 方向键翻图时清掉 begin_pass 设置的方向键焦点导航并消费按键，防止焦点在按钮间漂移后 Enter 误触
            ctx.memory_mut(|m| m.move_focus(egui::FocusDirection::None));
            ctx.input_mut(|i| {
                for key in [
                    egui::Key::ArrowRight,
                    egui::Key::ArrowLeft,
                    egui::Key::ArrowUp,
                    egui::Key::ArrowDown,
                ] {
                    i.consume_key(egui::Modifiers::NONE, key);
                }
            });
        }
        match act {
            "next" => self.next(),
            "prev" => self.prev(),
            "file_next" => self.next_file(),
            "file_prev" => self.prev_file(),
            "page_next" => self.next_page(),
            "page_prev" => self.prev_page(),
            "home" => self.first_page_or_file(),
            "end" => self.last_page_or_file(),
            "zoom_in" => self.zoom_by(1.2, cursor_rel_center),
            "zoom_out" => self.zoom_by(1.0 / 1.2, cursor_rel_center),
            "fit" => {
                self.fit_to_window();
            }
            "actual" => self.actual_size(),
            "rot_cw" => self.rotate_cw(),
            "rot_ccw" => self.rotate_ccw(),
            "flip_h" => self.toggle_flip_h(),
            "flip_v" => self.toggle_flip_v(),
            "info" => self.toggle_info_panel(win_width),
            "thumbs" => self.toggle_thumb_panel(win_width),
            "toggle_move_mode" => {
                self.move_drag_mode = !self.move_drag_mode;
                self.toast(if self.move_drag_mode {
                    "左键拖动平移画面（长按再拖可拎图）"
                } else {
                    "左键拎图优先（按住空格拖动可平移）"
                });
                self.sync_ui_state_to_config();
                self.save_config_async();
            }
            "toggle_toolbar" => {
                self.toolbar_pinned = !self.toolbar_pinned;
            }
            "lock_zoom" => {
                self.lock_zoom = !self.lock_zoom;
                self.toast(if self.lock_zoom {
                    "已锁定缩放：切换图片保持当前缩放倍率"
                } else {
                    "已取消缩放锁定：切换图片恢复适应窗口"
                });
            }
            "birdseye" => {
                self.birdseye_open = !self.birdseye_open;
            }
            "favorite" => {
                if let Some(p) = self.current_path().map(Path::to_path_buf) {
                    self.config.toggle_favorite(&p);
                    self.save_config_async();
                    let fav = self.config.is_favorite(&p);
                    if fav {
                        self.toast_accent("已加入收藏");
                    } else {
                        self.toast("已取消收藏");
                    }
                }
            }
            "fullscreen" => {
                *fullscreen = !*fullscreen;
                ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(*fullscreen));
            }
            "rename" => self.start_rename_current(),
            "slideshow" => self.toggle_slideshow(ctx),
            "rotate_save" => self.request_rotate_save(),

            "export_jpg" => self.export_image(ExportFormat::Jpeg { quality: self.png_export_jpeg_quality }),
            "search" => {
                if !self.has_files() {
                    self.toast("打开图片后可搜索列表中的文件");
                    return;
                }
                self.set_thumb_panel(true, win_width);
                self.thumb_mode = ThumbStripMode::Files;
                self.focus_thumb_search = true;
            }
            "open" => self.open_dialog(),
            "close_home" => self.close_to_home(),
            "paste" => self.paste_clipboard(),
            "copy_img" => self.copy_image_async(),
            "save" => self.export_png(),
            "delete" => self.request_delete_current(),
            "select_all" => {
                if !self.files.is_empty() {
                    self.multi_selected = self.files.iter().cloned().collect();
                    self.selection_anchor = self.current_idx;
                    let n = self.multi_selected.len();
                    self.toast(format!("已选中当前列表全部 {n} 个文件"));
                }
            }
            "goto_page" => self.open_goto_page(),
            "ps" => {
                if let Some(p) = self.current_path().map(|p| p.to_path_buf()) {
                    self.open_in_ps(&p);
                }
            }
            _ => {}
        }
    }

    pub fn open_dialog(&mut self) {
        let mut dialog = rfd::FileDialog::new()
            .add_filter("所有支持的图片与文档", crate::decode::ALL_SUPPORTED_EXTS)
            .add_filter("Photoshop PSD / PSB", &["psd", "psb"])
            .add_filter("Illustrator AI / EPS", &["ai", "eps"])
            .add_filter("PDF 文档", &["pdf"])
            .add_filter(
                "常见图片",
                &["png", "jpg", "jpeg", "webp", "bmp", "gif", "tif", "tiff"],
            )
            .add_filter("所有文件 (*.*)", &["*"])
            .set_title("打开图片或设计文件");
        if let Some(dir) = self.config.last_dir.as_ref().map(PathBuf::from) {
            if dir.is_dir() {
                dialog = dialog.set_directory(dir);
            }
        }
        if let Some(paths) = dialog.pick_files() {
            self.open_paths(paths);
        }
    }

    pub fn open_goto_page(&mut self) {
        if self.current_path().is_none() {
            return;
        }
        self.sync_engine_page_count();
        let kind = self.kind.unwrap_or_else(|| {
            self.current_path()
                .map(decode::detect_kind)
                .unwrap_or(FileKind::Raster)
        });
        self.kind = Some(kind);
        if !kind.supports_pages() {
            self.toast("当前文件不是多页文档，无需跳转页码");
            return;
        }
        if self.page_count <= 1 {
            if self.meta_light_inflight.is_some() {
                self.toast("正在读取文档页数，请稍候再按 G 跳转");
            } else {
                self.toast("当前文档只有 1 页");
            }
            return;
        }
        self.goto_page_open = true;
        self.goto_page_text = (self.page + 1).to_string();
    }

    pub fn goto_page(&mut self, page_1based: usize) {
        self.sync_engine_page_count();
        let supports = self.page_count > 1 && self.kind.is_some_and(FileKind::supports_pages);
        if !supports {
            self.goto_page_open = false;
            self.goto_page_text.clear();
            self.toast("当前文件只有 1 页");
            return;
        }
        let target = page_1based.saturating_sub(1).min(self.page_count - 1);
        let dir = if target >= self.page { 1.0 } else { -1.0 };
        self.select_page(target, dir);
        self.goto_page_open = false;
        self.goto_page_text.clear();
        self.slideshow_last_tick = Instant::now();
    }

    pub fn toggle_favorite_batch(&mut self) {
        let targets = self.multi_selected_targets();
        if self.multi_selected.len() > 1 && !targets.is_empty() {
            let all_fav = targets.iter().all(|p| self.config.is_favorite(p));
            for p in &targets {
                let fav = self.config.is_favorite(p);
                if (all_fav && fav) || (!all_fav && !fav) {
                    self.config.toggle_favorite(p);
                }
            }
            self.save_config_async();
            if all_fav {
                self.toast(format!("已取消 {} 个文件的收藏", targets.len()));
            } else {
                self.toast_success(format!("已收藏 {} 个文件", targets.len()));
            }
            return;
        }
        if let Some(p) = self.current_path().map(Path::to_path_buf) {
            self.config.toggle_favorite(&p);
            self.save_config_async();
            if self.config.is_favorite(&p) {
                self.toast_accent("已加入收藏");
            } else {
                self.toast("已取消收藏");
            }
        }
    }

    pub fn delete_selected_files(&mut self) {
        if self.multi_selected.is_empty() {
            self.request_delete_current();
            return;
        }
        let mut targets = self.multi_selected_targets();
        if targets.is_empty() {
            targets = self.multi_selected.iter().cloned().collect();
        }
        self.route_delete_targets(targets);
    }

    pub fn remove_selected_from_list(&mut self) {
        let targets = self.multi_selected_targets();
        if targets.is_empty() {
            return;
        }
        let removed: HashSet<String> = targets.iter().map(|p| norm_key(p)).collect();
        let old_cur = self.current_path().map(Path::to_path_buf);
        let old_idx = self.current_idx.unwrap_or(0);
        let cur_removed = old_cur
            .as_ref()
            .is_some_and(|p| removed.contains(&norm_key(p)));
        self.files.retain(|p| !removed.contains(&norm_key(p)));
        self.all_files.retain(|p| !removed.contains(&norm_key(p)));
        self.multi_selected.clear();
        self.thumb_textures
            .retain(|k, _| !removed.contains(&norm_key(&k.path)));
        self.thumb_dimensions
            .retain(|k, _| !removed.contains(&norm_key(&k.path)));
        self.thumb_failed
            .retain(|k| !removed.contains(&norm_key(&k.path)));
        self.thumb_failures.retain(|k, _| {
            !job_key_path_matches_set(k, &removed)
        });
        self.thumb_fail_counts.retain(|k, _| {
            !job_key_path_matches_set(k, &removed)
        });
        self.file_snapshots.retain(|k, _| !removed.contains(k));
        if self.files.is_empty() {
            if self.all_files.is_empty() {
                self.clear_current_to_home();
            } else {
                self.clear_browse_filters();
            }
        } else if cur_removed {
            self.pinned_filter_view = None;
            self.current_idx = None;
            self.select_index(old_idx.min(self.files.len() - 1), 1.0);
        } else if let Some(cur) = old_cur {
            if let Some(i) = self.files.iter().position(|p| norm_key(p) == norm_key(&cur)) {
                self.current_idx = Some(i);
            }
        }
        self.toast(format!("已从列表移除 {} 个文件（磁盘文件未删除）", removed.len()));
    }

    pub fn undo_last_action(&mut self) {
        let Some(entry) = self.undo_stack.pop_back() else {
            self.toast("没有可撤销的操作");
            return;
        };
        match entry {
            UndoEntry::Recycle(paths) => {
                match crate::platform::undo_last_recycle_restore(&paths) {
                    Ok(n) if n > 0 => {
                        let first_restored = paths.iter().find(|p| p.exists()).cloned();
                        let mut changed = false;
                        for p in &paths {
                            if p.exists() && !self.all_files.iter().any(|q| norm_key(q) == norm_key(p)) {
                                self.all_files.push(p.clone());
                                changed = true;
                            }
                        }
                        if changed {
                            let restored: Vec<PathBuf> = self
                                .all_files
                                .iter()
                                .filter(|p| !self.file_snapshots.contains_key(&norm_key(p)))
                                .cloned()
                                .collect();
                            self.establish_baseline_for_paths(&restored);
                            browse::sort_with_props(
                                &mut self.all_files,
                                self.config.sort_order,
                                self.config.sort_descending,
                                &self.file_snapshots,
                            );
                            self.refresh_browse_view();
                        }
                        if let Some(fp) = first_restored
                            && let Some(i) = self.files.iter().position(|p| norm_key(p) == norm_key(&fp))
                        {
                            self.pinned_filter_view = None;
                            if self.current_idx == Some(i) {
                                // 已经在目标上时 select_index 会提前返回，直接复用
                            } else {
                                self.current_idx = None;
                                self.select_index(i, 1.0);
                            }
                        }
                        self.toast_success(format!("已从回收站还原 {n} 个文件"));
                    }
                    Ok(_) => {
                        self.undo_stack.push_back(UndoEntry::Recycle(paths));
                        self.toast_error("未能从系统回收站找到这些文件，请打开回收站手动还原");
                    }
                    Err(e) => {
                        self.undo_stack.push_back(UndoEntry::Recycle(paths));
                        self.toast_error(format!("撤销删除失败：{e}"));
                    }
                }
            }
            UndoEntry::Overwrite { target, backup } => {
                if self.rotate_save_in_progress {
                    self.undo_stack.push_back(UndoEntry::Overwrite { target, backup });
                    self.toast("正在保存旋转结果，请稍候再撤销");
                    return;
                }
                if !backup.is_file() {
                    self.toast_error("原文件备份已不存在，无法恢复");
                    return;
                }
                match file_ops::restore_overwrite_backup(&target, &backup) {
                    Ok(()) => {
                        self.on_file_replaced_in_place(&target);
                        self.toast_success("已恢复原文件");
                    }
                    Err(e) => {
                        self.undo_stack.push_back(UndoEntry::Overwrite { target, backup });
                        self.toast_error(format!("恢复原文件失败：{e}"));
                    }
                }
            }
            UndoEntry::Rename { from, to } => {
                if !to.exists() || from.exists() {
                    self.undo_stack.push_back(UndoEntry::Rename { from: from.clone(), to: to.clone() });
                    self.toast_error("无法撤销重命名：原名称已被占用或文件已被移动");
                    return;
                }
                match std::fs::rename(&to, &from) {
                    Ok(()) => {
                        let to_norm = norm_key(&to);
                        let from_norm = norm_key(&from);
                        let was_current = self.current_path().is_some_and(|p| norm_key(p) == to_norm);
                        self.invalidate_changed_path_caches(&to);
                        self.remap_path_in_metadata(&to, &from);
                        self.file_snapshots.remove(&from_norm);
                        self.establish_baseline_for_paths(&[from.clone()]);
                        browse::sort_with_props(
                            &mut self.all_files,
                            self.config.sort_order,
                            self.config.sort_descending,
                            &self.file_snapshots,
                        );
                        self.invalidate_changed_path_caches(&from);
                        self.apply_browse_filter(Some(&from_norm));
                        if was_current
                            && self.current_path().is_some_and(|p| norm_key(p) == from_norm)
                        {
                            self.reload_current_after_external_change();
                        }
                        self.save_config_async();
                        self.toast_success("已撤销重命名");
                    }
                    Err(e) => {
                        self.undo_stack.push_back(UndoEntry::Rename { from, to });
                        self.toast_error(format!("撤销重命名失败：{e}"));
                    }
                }
            }
        }
    }

    pub fn copy_files_batch(&mut self) {
        let mut targets = self.multi_selected_targets();
        if targets.is_empty() {
            targets = self
                .current_path()
                .map(Path::to_path_buf)
                .into_iter()
                .collect();
        } else if let Some(cur) = self.current_path()
            && !targets.iter().any(|p| norm_key(p) == norm_key(cur))
        {
            targets.push(cur.to_path_buf());
        }
        if targets.is_empty() {
            self.toast("没有可复制的文件");
            return;
        }
        match crate::platform::copy_files_to_clipboard(&targets) {
            Ok(()) => {
                let n = targets.len();
                self.toast_success(format!("已复制 {n} 个文件（可在文件夹/PS 粘贴）"));
            }
            Err(e) => self.toast_error(format!("复制文件失败：{e}")),
        }
    }

    pub fn export_selected_batch(&mut self) {
        if self.batch_progress.is_some() {
            self.toast("批量导出正在进行中，请稍候…");
            return;
        }
        let targets = self.multi_selected_targets();
        if targets.is_empty() {
            self.toast("请先选择要批量导出的文件");
            return;
        }
        let total = targets.len();
        let Some(out_dir) = rfd::FileDialog::new()
            .set_title("选择批量导出 PNG 的输出文件夹")
            .pick_folder()
        else {
            return;
        };
        self.batch_progress = Some((0, total, "批量导出中".into()));
        let tx = self.batch_export_tx.clone();
        let ctx = self.ui_ctx.clone();
        std::thread::spawn(move || {
            let mut ok = 0usize;
            let mut first_error: Option<String> = None;
            for (i, src) in targets.iter().enumerate() {
                let label = src.file_name().unwrap_or_default().to_string_lossy().to_string();
                let kind = decode::detect_kind(src);
                let decoded = decode_export_rgba_source(src, 0, kind, None);
                let item_result = decoded.and_then(|rgba| {
                    let stem = src.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_else(|| "export".into());
                    let dst = next_available_export_path(&out_dir, &stem, "png", src)
                        .ok_or_else(|| "无法生成输出文件名".to_string())?;
                    file_ops::save_image_to_path_with_icc(
                        &rgba,
                        &dst,
                        ExportFormat::Png,
                        crate::icc::srgb_icc_bytes().map(|v| v.as_slice()),
                    )
                });
                match item_result {
                    Ok(()) => ok += 1,
                    Err(e) => {
                        if first_error.is_none() {
                            first_error = Some(format!("{label}：{e}"));
                        }
                    }
                }
                let done = i + 1;
                let _ = tx.send(BatchExportEvent::Progress {
                    done,
                    total,
                    label,
                });
                if let Some(c) = &ctx {
                    c.request_repaint();
                }
            }
            let _ = tx.send(BatchExportEvent::Finished { ok, total, first_error });
            if let Some(c) = &ctx {
                c.request_repaint();
            }
        });
    }

    pub fn reload_directory(&mut self) {
        let Some((scan_gen, dir)) = self.begin_reload_directory() else {
            return;
        };
        let dir_for_worker = dir.clone();
        let cfg = self.config.clone();
        self.spawn_dir_scan_task(
            DirScanMode::RefreshDirectory { dir },
            scan_gen,
            move || match scan_dir_images_filtered(&dir_for_worker, &cfg) {
                Ok(scanned) => scanned.into_outcome(),
                Err(err) => DirScanOutcome::Err(err),
            },
        );
    }

    /// 尝试发起一次目录刷新并返回本次 (扫描代次, 目录)；
    /// 已在刷新中或没有可刷新目录时提示并返回 None。
    fn begin_reload_directory(&mut self) -> Option<(u64, PathBuf)> {
        if self.dir_scan.active_refresh.is_some() {
            self.toast("正在刷新列表，请稍候…");
            return None;
        }
        if self.dir_scan.open_inflight() {
            self.toast("正在打开列表，请稍候…");
            return None;
        }
        let Some(dir) = self
            .current_path()
            .and_then(Path::parent)
            .map(Path::to_path_buf)
            .or_else(|| self.all_files.first().and_then(|p| p.parent()).map(Path::to_path_buf))
        else {
            self.toast("当前没有可刷新的文件夹");
            return None;
        };
        let scan_gen = self.dir_scan.mark_refresh_started(&dir);
        Some((scan_gen, dir))
    }

    pub fn cancel_pdf_password(&mut self) {
        if let Some(p) = self.pdf_password_target.take() {
            self.cancelled_password_paths.insert(norm_key(&p));
            self.pool.retain_current_full(None);
        }
        self.pdf_password_input.clear();
        self.pdf_password_wrong = false;
        self.pdf_password_attempted = false;
        self.loading = false;
        self.pending_image = None;
        self.error = Some("已取消输入密码：此 PDF 已加密，需要密码打开".into());
    }

    /// 强制重新解码当前文件（用于外部依赖组件安装完成后原地重试，不要求文件 mtime 变化）。
    pub fn retry_current(&mut self) {
        self.reload_current_after_external_change();
    }

    pub fn retry_pdf_password(&mut self) {
        let path = self
            .current_path()
            .map(Path::to_path_buf)
            .or_else(|| self.pdf_password_target.clone())
            .or_else(|| {
                self.all_files
                    .iter()
                    .find(|p| self.cancelled_password_paths.contains(&norm_key(p)))
                    .cloned()
            });
        let Some(path) = path else {
            return;
        };
        decode::clear_pdf_password(&path);
        self.cancelled_password_paths.remove(&norm_key(&path));
        self.pdf_password_input.clear();
        self.pdf_password_wrong = false;
        self.pdf_password_attempted = false;
        self.error = None;
        self.loading = false;
        self.pdf_password_target = Some(path);
    }

    pub fn is_current_pdf_password_cancelled(&self) -> bool {
        self.current_path()
            .is_some_and(|p| self.cancelled_password_paths.contains(&norm_key(p)))
    }

    pub fn can_undo(&self) -> bool {
        !self.undo_stack.is_empty()
    }

    pub fn undo_description(&self) -> Option<String> {
        match self.undo_stack.back()? {
            UndoEntry::Recycle(paths) => {
                let first = paths
                    .first()
                    .and_then(|p| p.file_name())
                    .map(|s| s.to_string_lossy().to_string())
                    .unwrap_or_default();
                if paths.len() <= 1 {
                    Some(format!("撤销删除 {first}"))
                } else {
                    Some(format!("撤销删除 {first}（{} 项）", paths.len()))
                }
            }
            UndoEntry::Overwrite { .. } => Some("撤销覆盖保存，恢复原文件".into()),
            UndoEntry::Rename { from, .. } => {
                let old_name = from.file_stem().unwrap_or_default().to_string_lossy();
                Some(format!("撤销重命名为 {old_name}"))
            }
        }
    }

    pub fn can_save_rotation_in_place(&self) -> bool {
        let ext_ok = self
            .current_path()
            .and_then(|p| p.extension())
            .map(|e| matches!(e.to_string_lossy().to_ascii_lowercase().as_str(), "jpg" | "jpeg" | "png" | "bmp" | "webp"))
            .unwrap_or(false);
        ext_ok && self.gif_frames.len() <= 1 && !self.rotate_save_in_progress
    }

    /// 当前目标文件的画面是否尚未可靠呈现：错误卡片（本身就是当前目标的错误）、
    /// 当前文件的预览帧/稳定帧、或引擎已就绪的当前图都算已呈现；
    /// 仍画着上一文件旧帧、尚无画面、或引擎已接管但未就绪时返回 true。
    fn canvas_shows_stale_frame(&self) -> bool {
        if self.error.is_some() {
            return false;
        }
        let Some(cur_key) = self.current_path().map(norm_key) else {
            return false;
        };
        if self
            .view
            .as_ref()
            .is_some_and(|view| norm_key(&view.key.path) == cur_key)
        {
            return false;
        }
        !self.current_image_key().is_some_and(|k| {
            self.engine.is_key_active(&k.path, k.page) && self.engine.is_ready()
        })
    }

    /// 删除目标统一出口：确认开关开时挂起待确认，关闭时直接执行。
    fn route_delete_targets(&mut self, mut targets: Vec<PathBuf>) {
        let mut seen = HashSet::new();
        targets.retain(|p| seen.insert(norm_key(p)));
        if targets.is_empty() {
            return;
        }
        self.establish_baseline_for_paths(&targets);
        let Some(stamps) = self.accepted_delete_stamps(&targets) else {
            self.cancel_pending_delete();
            self.toast_error("删除目标已被外部修改或移除，已取消删除，请核对后重试");
            return;
        };
        self.pending_delete_stamps = stamps;
        if self.config.confirm_delete {
            self.pending_delete_paths = targets;
            self.rotate_save_confirm = false;
        } else {
            self.delete_paths_now(&targets);
        }
    }

    pub fn request_delete_current(&mut self) {
        let Some(cur) = self.current_path().map(Path::to_path_buf) else {
            return;
        };
        if self.canvas_shows_stale_frame() {
            self.toast("画面仍在切换，请等待当前图片显示后再删除");
            return;
        }
        let cur_in_multi = self
            .multi_selected
            .iter()
            .any(|m| norm_key(m) == norm_key(&cur));
        if cur_in_multi && !self.multi_selected.is_empty() {
            let mut targets = self.multi_selected_targets();
            if targets.is_empty() {
                targets = self.multi_selected.iter().cloned().collect();
            }
            self.route_delete_targets(targets);
            return;
        }
        self.route_delete_targets(vec![cur]);
    }

    /// 显式点名删除：缩略图右键或批量所选按各自点名文件处理，不依赖当前画布；
    /// 画布右键的“当前图删除”走 `request_delete_current` 的同一画面保护。
    pub fn request_delete_path(&mut self, path: &Path) {
        let pk = norm_key(path);
        let in_multi = self.multi_selected.iter().any(|m| norm_key(m) == pk);
        if in_multi && self.multi_selected.len() > 1 {
            let mut targets = self.multi_selected_targets();
            if targets.is_empty() {
                targets = self.multi_selected.iter().cloned().collect();
            }
            self.route_delete_targets(targets);
            return;
        }
        self.route_delete_targets(vec![path.to_path_buf()]);
    }

    pub fn confirm_pending_delete(&mut self) {
        let paths = self.pending_delete_paths.clone();
        if paths.is_empty() {
            self.cancel_pending_delete();
            return;
        }
        if !self.delete_stamps_match_current(&paths, &self.pending_delete_stamps) {
            self.cancel_pending_delete();
            self.toast_error("删除目标已被外部修改或移除，已取消删除，请核对后重试");
            return;
        }
        self.delete_paths_now(&paths);
    }

    pub fn cancel_pending_delete(&mut self) {
        self.pending_delete_paths.clear();
        self.pending_delete_stamps.clear();
    }

    pub fn select_thumb_path(&mut self, index: usize, ctrl: bool, shift: bool) {
        if index >= self.files.len() {
            return;
        }
        self.slideshow_last_tick = Instant::now();
        if shift {
            let anchor = self
                .selection_anchor
                .or(self.current_idx)
                .unwrap_or(index)
                .min(self.files.len() - 1);
            let lo = anchor.min(index);
            let hi = anchor.max(index);
            let range_keys: HashSet<String> =
                self.files[lo..=hi].iter().map(|p| norm_key(p)).collect();
            let mut sel: HashSet<PathBuf> = self
                .multi_selected
                .iter()
                .filter(|m| !range_keys.contains(&norm_key(m)))
                .cloned()
                .collect();
            for p in &self.files[lo..=hi] {
                sel.insert(p.clone());
            }
            self.select_index(index, 1.0);
            self.multi_selected = sel;
            self.selection_anchor = Some(anchor);
            return;
        }
        if ctrl {
            let path = self.files[index].clone();
            let pk = norm_key(&path);
            let already = self.multi_selected.iter().any(|m| norm_key(m) == pk);
            let mut sel: HashSet<PathBuf> = self
                .multi_selected
                .iter()
                .filter(|m| norm_key(m) != pk)
                .cloned()
                .collect();
            if !already {
                sel.insert(path);
                self.select_index(index, 1.0);
                self.multi_selected = sel;
                self.selection_anchor = Some(index);
            } else {
                self.multi_selected = sel;
            }
            return;
        }
        self.select_index(index, 1.0);
        self.selection_anchor = Some(index);
    }

    pub fn clear_multi_selection(&mut self) {
        self.multi_selected.clear();
    }

    pub fn open_in_new_window(&mut self) {
        let Some(path) = self.current_path().map(Path::to_path_buf) else {
            self.toast("当前没有可打开的图片");
            return;
        };
        match std::env::current_exe() {
            Ok(exe) => match std::process::Command::new(exe).arg("--new-window").arg(&path).spawn() {
                Ok(_) => self.toast_success("已在新窗口中打开"),
                Err(e) => self.toast_error(format!("打开新窗口失败：{e}")),
            },
            Err(e) => self.toast_error(format!("无法定位程序路径：{e}")),
        }
    }

    fn remap_path_in_metadata(&mut self, old: &Path, new: &Path) {
        let old_norm = norm_key(old);
        let new_norm = norm_key(new);
        if old_norm != new_norm {
            if let Some(snap) = self.file_snapshots.remove(&old_norm) {
                self.file_snapshots.insert(new_norm.clone(), snap);
            }
            let hint_keys: Vec<PathBuf> = self
                .pdf_page_count_hint
                .keys()
                .filter(|k| norm_key(k) == old_norm)
                .cloned()
                .collect();
            for k in hint_keys {
                if let Some(v) = self.pdf_page_count_hint.remove(&k) {
                    self.pdf_page_count_hint.insert(new.to_path_buf(), v);
                }
            }
        }
        let new_raw = new.to_string_lossy().to_string();
        let new_tag_key = new_raw.to_lowercase();
        for list in [&mut self.all_files, &mut self.files] {
            for p in list.iter_mut() {
                if norm_key(p) == old_norm {
                    *p = new.to_path_buf();
                }
            }
        }
        if self.pinned_filter_view.as_ref().is_some_and(|p| norm_key(p) == old_norm) {
            self.pinned_filter_view = Some(new.to_path_buf());
        }
        let old_selected: Vec<PathBuf> = self
            .multi_selected
            .iter()
            .filter(|p| norm_key(p) == old_norm)
            .cloned()
            .collect();
        if !old_selected.is_empty() {
            for p in old_selected {
                self.multi_selected.remove(&p);
            }
            self.multi_selected.insert(new.to_path_buf());
        }

        for r in &mut self.config.recents {
            if norm_key(Path::new(r.as_str())) == old_norm {
                *r = new_raw.clone();
            }
        }
        let mut seen_recent = HashSet::new();
        self.config.recents.retain(|r| seen_recent.insert(norm_key(Path::new(r.as_str()))));

        let old_favs: Vec<String> = self
            .config
            .favorites
            .iter()
            .filter(|f| norm_key(Path::new(f.as_str())) == old_norm)
            .cloned()
            .collect();
        if !old_favs.is_empty() {
            for k in old_favs {
                self.config.favorites.remove(&k);
            }
            if !self.config.favorites.iter().any(|f| norm_key(Path::new(f.as_str())) == norm_key(new)) {
                self.config.favorites.insert(new_raw.clone());
            }
        }

        let old_tag_keys: Vec<String> = self
            .config
            .tags
            .keys()
            .filter(|k| norm_key(Path::new(k.as_str())) == old_norm)
            .cloned()
            .collect();
        if !old_tag_keys.is_empty() {
            let mut merged: Vec<String> = self.config.tags.get(&new_tag_key).cloned().unwrap_or_default();
            for k in old_tag_keys {
                if let Some(tags) = self.config.tags.remove(&k) {
                    for tag in tags {
                        if !merged.iter().any(|t| t.eq_ignore_ascii_case(&tag)) {
                            merged.push(tag);
                        }
                    }
                }
            }
            self.config.tags.insert(new_tag_key, merged);
            self.config.tags_rev = self.config.tags_rev.wrapping_add(1);
        }
    }

    fn multi_selected_targets(&self) -> Vec<PathBuf> {
        let wanted: HashSet<String> = self.multi_selected.iter().map(|p| norm_key(p)).collect();
        let mut out: Vec<PathBuf> = self
            .all_files
            .iter()
            .filter(|p| wanted.contains(&norm_key(p)))
            .cloned()
            .collect();
        for m in &self.multi_selected {
            if !out.iter().any(|p| norm_key(p) == norm_key(m)) {
                out.push(m.clone());
            }
        }
        out
    }
}

impl Drop for ViewerState {
    fn drop(&mut self) {
        self.meta_light_latest_seq
            .store(u64::MAX, std::sync::atomic::Ordering::Relaxed);
        self.meta_light_req_tx.take();
        if let Some(handle) = self.meta_light_worker.take() {
            let _ = handle.join();
        }
    }
}

fn ensure_extension(target: PathBuf, ext: &str) -> PathBuf {
    let matches = target
        .extension()
        .map(|e| e.to_string_lossy().eq_ignore_ascii_case(ext))
        .unwrap_or(false);
    if matches {
        target
    } else {
        target.with_extension(ext)
    }
}

fn flatten_over_white(src: &image::RgbaImage) -> image::RgbaImage {
    let mut out = src.clone();
    for p in out.pixels_mut() {
        let a = u32::from(p[3]);
        if a == 255 {
            continue;
        }
        for c in 0..3 {
            p[c] = ((u32::from(p[c]) * a + 255 * (255 - a) + 127) / 255) as u8;
        }
        p[3] = 255;
    }
    out
}

fn decode_full_resolution_rgba(path: &Path) -> Result<image::RgbaImage, String> {
    let mut limits = image::Limits::default();
    limits.max_alloc = Some(2 * 1024 * 1024 * 1024);
    let mut reader = image::ImageReader::open(path)
        .map_err(|e| format!("无法打开图片：{e}"))?
        .with_guessed_format()
        .map_err(|e| format!("无法识别图片格式：{e}"))?;
    reader.limits(limits);
    let decoder = reader
        .into_decoder()
        .map_err(|e| format!("无法创建图片解码器：{e}"))?;
    if decoder.total_bytes() > 2 * 1024 * 1024 * 1024 {
        return Err("图片原始尺寸过大（解码超过 2GB），请改用屏幕分辨率导出".into());
    }
    let img = image::DynamicImage::from_decoder(decoder)
        .map_err(|e| format!("图片解码失败：{e}"))?;
    let oriented = decode::apply_exif_orientation(img, crate::exif_meta::exif_orientation(path));
    Ok(oriented.into_rgba8())
}

fn decode_full_resolution_srgba(path: &Path) -> Result<image::RgbaImage, String> {
    let mut rgba = decode_full_resolution_rgba(path)?;
    crate::icc::convert_icc_in_place(path, &mut rgba);
    Ok(rgba)
}

fn decode_export_rgba_source(
    path: &Path,
    page: usize,
    kind: FileKind,
    anim_frame: Option<Arc<image::RgbaImage>>,
) -> Result<image::RgbaImage, String> {
    if let Some(frame) = anim_frame {
        return Ok(frame.as_ref().clone());
    }
    if kind == FileKind::Raster {
        return decode_full_resolution_srgba(path);
    }
    let decoded = decode::decode_uncapped(path, page, kind, 0, &|| true)
        .map(|d| d.rgba.as_ref().clone());
    decoded.map(|mut rgba| {
        crate::icc::convert_icc_in_place(path, &mut rgba);
        rgba
    })
}

pub fn transform_image(src: &image::RgbaImage, angle: i32, fh: bool, fv: bool) -> image::RgbaImage {
    // 画布矩阵为 R(angle) * Flip(fh, fv)：先按源局部轴翻转，再顺时针旋转。
    let mut img = src.clone();
    if fh {
        img = image::imageops::flip_horizontal(&img);
    }
    if fv {
        img = image::imageops::flip_vertical(&img);
    }
    match ((angle % 360) + 360) % 360 {
        90 => image::imageops::rotate90(&img),
        180 => image::imageops::rotate180(&img),
        270 => image::imageops::rotate270(&img),
        _ => img,
    }
}

#[cfg(test)]
thread_local! {
    static UI_DISK_IO_TLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(crate) fn record_ui_disk_io_for_test() {
    UI_DISK_IO_TLS.with(|c| c.set(c.get() + 1));
}

pub fn norm_key(p: &Path) -> String {
    p.to_string_lossy().to_lowercase().replace('/', "\\")
}

pub fn normalize_path(p: &Path) -> String {
    #[cfg(test)]
    record_ui_disk_io_for_test();
    let s = p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
    let mut value = s.to_string_lossy().replace('/', "\\");
    if let Some(rest) = value.strip_prefix(r"\\?\UNC\") {
        value = format!(r"\\{rest}");
    } else if let Some(rest) = value.strip_prefix(r"\\?\") {
        value = rest.to_string();
    }
    value.to_lowercase()
}

/// 目录枚举结果：区分“成功但没有图片”、“整个目录读取失败”和“个别条目读取失败”。
pub struct DirScanFiles {
    pub files: Vec<PathBuf>,
    pub stamps: HashMap<String, Option<FileStamp>>,
    /// 无法读取类型的具体条目路径（保留旧项时按 norm_key 对应）
    pub unreadable: Vec<PathBuf>,
    /// 枚举过程中断的原因（此时无法确认哪些旧文件已不存在）
    pub enumeration_error: Option<String>,
}

impl DirScanFiles {
    pub fn partial_note(&self) -> Option<String> {
        let mut parts = Vec::new();
        if let Some(err) = &self.enumeration_error {
            parts.push(format!("目录枚举不完整：{err}"));
        }
        if !self.unreadable.is_empty() {
            let first = self
                .unreadable
                .first()
                .map(|p| p.file_name().unwrap_or_default().to_string_lossy().into_owned())
                .unwrap_or_default();
            if self.unreadable.len() > 1 {
                parts.push(format!(
                    "{} 个条目无法读取（如 {first}）",
                    self.unreadable.len()
                ));
            } else {
                parts.push(format!("条目无法读取：{first}"));
            }
        }
        if parts.is_empty() {
            None
        } else {
            Some(parts.join("；"))
        }
    }

    fn into_outcome(self) -> DirScanOutcome {
        let warning = self.partial_note();
        DirScanOutcome::Ok {
            scan: DirScanSnapshot {
                files: self.files,
                stamps: self.stamps,
            },
            retain: self.unreadable,
            retain_all_old: self.enumeration_error.is_some(),
            warning,
        }
    }
}

/// 枚举目录内的支持图片并在后台线程一并采集文件属性（mtime、长度），
/// 使主线程应用结果与排序时无需逐文件访问磁盘。
fn scan_dir_images_once(
    dir: &Path,
    accept: impl Fn(&Path) -> bool,
) -> Result<DirScanFiles, String> {
    let rd = std::fs::read_dir(dir)
        .map_err(|e| format!("无法读取文件夹 {}：{e}", dir.display()))?;
    let mut files = Vec::new();
    let mut stamps = HashMap::new();
    let mut unreadable = Vec::new();
    let mut enumeration_error = None;
    for entry in rd {
        let entry = match entry {
            Ok(entry) => entry,
            Err(e) => {
                if enumeration_error.is_none() {
                    enumeration_error = Some(format!("枚举目录条目失败：{e}"));
                }
                continue;
            }
        };
        let p = entry.path();
        let file_type = match entry.file_type() {
            Ok(t) => t,
            Err(_) => {
                unreadable.push(p);
                continue;
            }
        };
        if file_type.is_file() && accept(&p) {
            if p.to_string_lossy().contains("kakaview-paste") {
                continue;
            }
            let stamp = entry.metadata().ok().and_then(|md| crate::worker::stamp_from_metadata(&md));
            stamps.insert(norm_key(&p), stamp);
            files.push(p);
        }
    }
    files.sort_by(|a, b| {
        let an = a
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        let bn = b
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        natord::compare_ignore_case(&an, &bn)
    });
    Ok(DirScanFiles {
        files,
        stamps,
        unreadable,
        enumeration_error,
    })
}

/// 在后台线程内做一次收尾复核，避免主线程逐文件访问磁盘时安装过期扫描。
/// 文件在复核后仍可能被外部修改，后续解码与快照门禁会继续拒绝旧版本结果。

pub fn ext_enabled_for_path(cfg: &AppConfig, path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|ext| cfg.is_format_enabled_in_app(ext))
        .unwrap_or(true)
}

pub fn scan_dir_images_filtered(dir: &Path, cfg: &AppConfig) -> Result<DirScanFiles, String> {
    scan_dir_images_with(dir, |p| {
        p.extension()
            .and_then(|e| e.to_str())
            .is_some_and(|ext| decode::is_supported_ext(ext) && cfg.is_format_enabled_in_app(ext))
    })
}

fn scan_dir_images_with(
    dir: &Path,
    accept: impl Fn(&Path) -> bool + Copy,
) -> Result<DirScanFiles, String> {
    for attempt in 0..2 {
        let scan = scan_dir_images_once(dir, accept)?;
        let stable = scan.files.iter().all(|path| {
            let key = norm_key(path);
            let current = std::fs::metadata(path)
                .ok()
                .and_then(|md| crate::worker::stamp_from_metadata(&md));
            scan.stamps.get(&key).copied().flatten() == current
        });
        if stable {
            return Ok(scan);
        }
        if attempt == 1 {
            return Err(format!("文件在扫描期间发生变化：{}", dir.display()));
        }
    }
    unreachable!("目录扫描至少执行一次")
}

pub fn scan_dir_images(dir: &Path) -> Result<DirScanFiles, String> {
    scan_dir_images_with(dir, |p| {
        p.extension()
            .and_then(|e| e.to_str())
            .map(decode::is_supported_ext)
            .unwrap_or(false)
    })
}

pub fn to_color_image(rgba: &image::RgbaImage) -> egui::ColorImage {
    let size = [rgba.width() as usize, rgba.height() as usize];
    egui::ColorImage::from_rgba_unmultiplied(size, rgba.as_raw())
}

pub fn upload_color_image(
    ctx: &egui::Context,
    image: egui::ColorImage,
    name: &str,
) -> TextureHandle {
    let image = crate::view_engine::fit_color_image_to_max_side(ctx, image);
    ctx.load_texture(name.to_string(), image, crate::view_engine::FIT_TEX_OPTS)
}

pub fn upload_rgba(ctx: &egui::Context, rgba: &image::RgbaImage, name: &str) -> TextureHandle {
    upload_color_image(ctx, to_color_image(rgba), name)
}

pub(crate) fn make_drag_preview(rgba: &image::RgbaImage) -> image::RgbaImage {
    let (width, height) = rgba.dimensions();
    let scale = 136.0 / width.max(height).max(136) as f32;
    let w = (width as f32 * scale).round().max(1.0) as u32;
    let h = (height as f32 * scale).round().max(1.0) as u32;
    if width == 0 || height == 0 {
        return image::RgbaImage::new(1, 1);
    }
    image::RgbaImage::from_fn(w, h, |x, y| {
        *rgba.get_pixel(
            (x as u64 * width as u64 / w as u64) as u32,
            (y as u64 * height as u64 / h as u64) as u32,
        )
    })
}

fn visible_source_bounds(
    clip: Rect,
    center: Pos2,
    base_size: Vec2,
    scale: f32,
    flip_h: f32,
    flip_v: f32,
    cos: f32,
    sin: f32,
) -> Option<[f32; 4]> {
    if scale.abs() < 1e-4 || flip_h.abs() < 0.05 || flip_v.abs() < 0.05 {
        return None;
    }
    let screen_corners = [clip.left_top(), clip.right_top(), clip.right_bottom(), clip.left_bottom()];
    let mut left = f32::INFINITY;
    let mut top = f32::INFINITY;
    let mut right = f32::NEG_INFINITY;
    let mut bottom = f32::NEG_INFINITY;
    for point in screen_corners {
        let dx = point.x - center.x;
        let dy = point.y - center.y;
        let local_x = dx * cos + dy * sin;
        let local_y = -dx * sin + dy * cos;
        let x = base_size.x * 0.5 + local_x / (scale * flip_h);
        let y = base_size.y * 0.5 + local_y / (scale * flip_v);
        left = left.min(x);
        top = top.min(y);
        right = right.max(x);
        bottom = bottom.max(y);
    }
    left = left.clamp(0.0, base_size.x);
    top = top.clamp(0.0, base_size.y);
    right = right.clamp(0.0, base_size.x);
    bottom = bottom.clamp(0.0, base_size.y);
    (right > left && bottom > top).then_some([left, top, right, bottom])
}

fn padded_raster_region(visible: [f32; 4], source_size: [u32; 2]) -> Option<[u32; 4]> {
    const MAX_REGION_PIXELS: f64 = 16_000_000.0;
    let [source_width, source_height] = source_size;
    if source_width == 0 || source_height == 0 {
        return None;
    }
    let width = source_width as f32;
    let height = source_height as f32;
    let left = visible[0].clamp(0.0, width);
    let top = visible[1].clamp(0.0, height);
    let right = visible[2].clamp(0.0, width);
    let bottom = visible[3].clamp(0.0, height);
    let visible_width = right - left;
    let visible_height = bottom - top;
    if visible_width <= 0.0
        || visible_height <= 0.0
        || f64::from(visible_width) * f64::from(visible_height) > MAX_REGION_PIXELS
    {
        return None;
    }

    let pad_x = (visible_width * 0.12).max(96.0).min(width * 0.5);
    let pad_y = (visible_height * 0.12).max(96.0).min(height * 0.5);
    let mut region_left = (left - pad_x).max(0.0);
    let mut region_top = (top - pad_y).max(0.0);
    let mut region_right = (right + pad_x).min(width);
    let mut region_bottom = (bottom + pad_y).min(height);
    let region_pixels = f64::from(region_right - region_left)
        * f64::from(region_bottom - region_top);
    if region_pixels > MAX_REGION_PIXELS {
        region_left = left;
        region_top = top;
        region_right = right;
        region_bottom = bottom;
    }
    let x = region_left.floor().clamp(0.0, width) as u32;
    let y = region_top.floor().clamp(0.0, height) as u32;
    let end_x = region_right.ceil().clamp(0.0, width) as u32;
    let end_y = region_bottom.ceil().clamp(0.0, height) as u32;
    let region_width = end_x.saturating_sub(x);
    let region_height = end_y.saturating_sub(y);
    (region_width > 0
        && region_height > 0
        && u64::from(region_width) * u64::from(region_height) <= MAX_REGION_PIXELS as u64)
        .then_some([x, y, region_width, region_height])
}

fn raster_region_contains(region: [f32; 4], visible: [f32; 4]) -> bool {
    region[0] <= visible[0] + 0.5
        && region[1] <= visible[1] + 0.5
        && region[2] >= visible[2] - 0.5
        && region[3] >= visible[3] - 0.5
}

fn draw_canvas_quad(
    ui: &mut Ui,
    clip: Rect,
    texture: &TextureHandle,
    corners: &[Pos2; 4],
    alpha: f32,
) {
    use crate::theme::active_palette;
    if alpha <= 0.001 {
        return;
    }
    let pal = active_palette();
    let painter = ui.painter_at(clip);
    let bounds = Rect::from_points(corners);
    if !bounds.intersects(clip) || bounds.width() < 0.25 || bounds.height() < 0.25 {
        return;
    }
    let axis_aligned = [(corners[1] - corners[0]), (corners[3] - corners[0])]
        .iter()
        .all(|edge| edge.x.abs().min(edge.y.abs()) < 0.2);
    if axis_aligned {
        let mut shadow = pal.shadow_card;
        shadow.color = shadow.color.gamma_multiply(alpha);
        painter.add(shadow.as_shape(bounds, CornerRadius::ZERO));
    }
    draw_textured_quad(
        ui,
        clip,
        texture,
        corners,
        Color32::WHITE.gamma_multiply(alpha),
    );
    painter.add(egui::Shape::closed_line(
        corners.to_vec(),
        egui::Stroke::new(1.0, pal.border_strong.gamma_multiply(alpha)),
    ));
}

fn draw_textured_quad(
    ui: &mut egui::Ui,
    clip: Rect,
    tex: &TextureHandle,
    pts: &[Pos2],
    tint: Color32,
) {
    if pts.len() != 4 {
        return;
    }
    let mut mesh = Mesh::with_texture(tex.id());
    let uvs = [
        pos2(0.0, 0.0),
        pos2(1.0, 0.0),
        pos2(1.0, 1.0),
        pos2(0.0, 1.0),
    ];
    for i in 0..4 {
        mesh.vertices.push(eframe::egui::epaint::Vertex {
            pos: pts[i],
            uv: uvs[i],
            color: tint,
        });
    }
    mesh.indices.extend_from_slice(&[0, 1, 2, 0, 2, 3]);
    let shape = egui::Shape::mesh(mesh);
    ui.painter().with_clip_rect(clip).add(shape);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adjacent_fit_prefetch_cache_stays_bounded_and_stamp_scoped() {
        let (_t, paths) = make_media(&[
            ("a.png", 80, 60),
            ("b.png", 80, 60),
            ("c.png", 80, 60),
            ("d.png", 80, 60),
        ]);
        let ctx = egui::Context::default();
        let mut st = ViewerState::new(test_config());
        st.set_files(paths.clone(), 1);
        st.drain_results(&ctx);
        st.pool.retain_fit_prefetch(|_, _| false);
        st.prefetched_fits.clear();

        let make_fit = |w: u32| DecodedFull {
            rgba: Arc::new(image::RgbaImage::from_pixel(w, 40, image::Rgba([10, 20, 30, 255]))),
            meta: crate::decode::FileMeta {
                width: w,
                height: 40,
                ..Default::default()
            },
            kind: FileKind::Raster,
            gif_frames: Vec::new(),
        };
        // 把非相邻文件 D 塞进来：插入时只拒绝当前图，prune 后立即淘汰非相邻项。
        let far_key = ImageKey { path: paths[3].clone(), page: 0 };
        st.cache_prefetched_fit(far_key.clone(), None, &make_fit(60));
        assert!(st.prefetched_fits.is_empty(), "非相邻预取结果不得常驻缓存");

        // 模拟 A（prev）与 C（next）入缓存，再伪造一条陈旧 stamp 与重复 key 更新。
        let a_key = ImageKey { path: paths[0].clone(), page: 0 };
        let c_key = ImageKey { path: paths[2].clone(), page: 0 };
        st.cache_prefetched_fit(a_key.clone(), st.snapshot_stamp(&a_key.path), &make_fit(60));
        st.cache_prefetched_fit(c_key.clone(), st.snapshot_stamp(&c_key.path), &make_fit(64));
        assert_eq!(st.prefetched_fits.len(), 2);

        // 同一 key 重复写入不增长条数；匹配快照 stamp 可写入，错误 stamp 拒绝写入。
        st.cache_prefetched_fit(c_key.clone(), st.snapshot_stamp(&c_key.path), &make_fit(70));
        assert_eq!(st.prefetched_fits.len(), 2);
        assert!(st.prefetched_fits.iter().any(|e| e.key == c_key && e.rgba.width() == 70));

        // 若文件快照已知具体 stamp，旧 stamp 的结果应被拒绝，匹配 stamp 被接受。
        let a_stamp = st.file_snapshots[&norm_key(&a_key.path)].and_then(|p| p.stamp());
        if let Some(stamp) = a_stamp {
            st.cache_prefetched_fit(a_key.clone(), Some((stamp.0 + 1, stamp.1)), &make_fit(999));
            assert!(st.prefetched_fits.iter().all(|e| e.rgba.width() != 999));
            st.cache_prefetched_fit(a_key.clone(), Some(stamp), &make_fit(72));
            assert!(st.prefetched_fits.iter().any(|e| e.key == a_key && e.rgba.width() == 72));
        }

        let initial = st.take_prefetched_fit(&a_key).map(|fit| fit.rgba.width());
        assert_eq!(initial, Some(72));
        assert!(!st.prefetched_fits.iter().any(|e| e.key == a_key));

        // 导航到最左端再移动：缓存最多保留相邻 2 项，永不无限累积。
        st.select_index(0, -1.0);
        for idx in 0..paths.len() {
            st.select_index(idx, 1.0);
            st.prefetched_fits.push_back(PrefetchedFit {
                key: ImageKey { path: paths[idx].clone(), page: 0 },
                stamp: st.snapshot_stamp(&paths[idx]),
                rgba: Arc::new(image::RgbaImage::new(4, 4)),
                meta: crate::decode::FileMeta { width: 4, height: 4, page_count: 1, ..Default::default() },
                fit_scale: 1.0,
            });
            st.prefetched_fits.push_back(PrefetchedFit {
                key: ImageKey { path: paths[idx].clone(), page: 0 },
                stamp: st.snapshot_stamp(&paths[idx]),
                rgba: Arc::new(image::RgbaImage::new(4, 4)),
                meta: crate::decode::FileMeta { width: 4, height: 4, page_count: 1, ..Default::default() },
                fit_scale: 1.0,
            });
            st.prefetched_fits.push_back(PrefetchedFit {
                key: far_key.clone(),
                stamp: st.snapshot_stamp(&far_key.path),
                rgba: Arc::new(image::RgbaImage::new(4, 4)),
                meta: crate::decode::FileMeta { width: 4, height: 4, page_count: 1, ..Default::default() },
                fit_scale: 1.0,
            });
            st.prune_prefetched_fits();
            assert!(st.prefetched_fits.len() <= 2, "缓存容量不得超过 2");
            let cur = st.current_image_key();
            let adj = st.adjacent_targets();
            assert!(st.prefetched_fits.iter().all(|e| {
                cur.as_ref() == Some(&e.key) || adj.contains(&e.key)
            }));
        }

        st.close_to_home();
        assert!(st.prefetched_fits.is_empty());
        assert!(st.pending_image.is_none());
        assert!(st.view.is_none());
    }

    #[test]
    fn adjacent_fit_prefetch_decodes_on_pool_and_warms_engine_initial_fit() {
        let (_t, paths) = make_media(&[("p1.png", 640, 400), ("p2.png", 640, 400), ("p3.png", 640, 400)]);
        let ctx = egui::Context::default();
        let mut st = ViewerState::new(test_config());
        st.set_files(paths.clone(), 0);
        let warmed = pump_until(&mut st, &ctx, Duration::from_secs(20), |st| {
            st.prefetched_fits
                .iter()
                .any(|entry| entry.key.path == paths[1] || entry.key.path == paths[2])
        });
        assert!(warmed, "引擎路径下相邻 fit 预读应把结果投递进 prefetched_fits 缓存");
        st.pool.retain_fit_prefetch(|_, _| false);
        assert!(st.prefetched_fits.len() <= 2);

        let target_path = st.prefetched_fits[0].key.path.clone();
        let idx = st.files.iter().position(|p| p == &target_path).unwrap();
        st.select_index(idx, 1.0);
        // 立即同步引擎：prefetched fit 应直接作为 initial_fit 安装，无需等待后台底图。
        st.sync_engine_for_current(&ctx);
        assert!(st.engine.is_key_active(&target_path, 0));
        assert!(st.engine.is_ready(), "命中 fit 预取缓存时首帧即具备 fit_tex");
        st.close_to_home();
    }

    #[test]
    fn engine_switch_retains_previous_frame_until_new_fit_and_clears_on_error_or_home() {
        let (_t, paths) = make_media(&[("a-wide.png", 120, 40), ("b-tall.png", 40, 120)]);
        let (a, b) = (paths[0].clone(), paths[1].clone());
        let ctx = egui::Context::default();
        let mut st = ViewerState::new(test_config());
        st.set_files(paths.clone(), 0);
        assert!(pump_until(&mut st, &ctx, Duration::from_secs(20), |st| {
            st.view.as_ref().is_some_and(|v| v.key.path == a && !v.provisional)
                && st.engine.is_key_active(&a, 0)
                && st.engine.is_ready()
        }));
        st.last_drawn_corners = Some([
            pos2(100.0, 80.0),
            pos2(340.0, 80.0),
            pos2(340.0, 160.0),
            pos2(100.0, 160.0),
        ]);
        let a_tex_id = st.view.as_ref().unwrap().texture.id();

        st.select_index(1, 1.0);
        assert_eq!(st.current_path(), Some(b.as_path()));
        let retained_tex = st
            .view
            .as_ref()
            .expect("引擎切换期间 self.view 必须保留旧帧")
            .texture
            .clone();
        assert_eq!(st.view.as_ref().unwrap().key.path, a, "过渡期 view.key 仍标识旧图供 stale-frame 判断");
        assert_eq!(retained_tex.id(), a_tex_id);
        assert_eq!(st.base_size_for_texture(&retained_tex), Vec2::new(120.0, 40.0));

        // 模拟主循环 tick 已让引擎接管 B 但 B 的 fit_tex 尚未就绪：
        // view 保留旧 A，base_size_for_texture 仍使用旧 A 宽高比而不是新 B 逻辑尺寸。
        st.sync_engine_for_current(&ctx);
        if st.engine.is_key_active(&b, 0) && !st.engine.is_ready() {
            assert!(st.engine_showing_retained_view());
            assert_eq!(st.base_size_for_texture(&retained_tex), Vec2::new(120.0, 40.0));
            assert!(st.canvas_shows_stale_frame(), "新图就绪前仍视为 stale frame，拦截删除当前 B");
        }

        // 确认引擎解码错误会清掉保留的旧帧并交给 main.rs 错误卡片展示。
        let corrupt = paths[0].parent().unwrap().join("corrupt.png");
        std::fs::write(&corrupt, b"not a real png payload").unwrap();
        st.files.push(corrupt.clone());
        st.select_index(2, 1.0);
        st.last_drawn_corners = Some([
            pos2(100.0, 80.0),
            pos2(340.0, 80.0),
            pos2(340.0, 160.0),
            pos2(100.0, 160.0),
        ]);
        let saw_error = pump_until(&mut st, &ctx, Duration::from_secs(20), |st| st.error.is_some());
        assert!(saw_error, "损坏 PNG 应触发引擎 BaseFailed 错误状态");
        assert!(st.view.is_none(), "引擎错误确认后必须清空保留的旧帧，避免永久停在旧图");

        st.close_to_home();
        assert!(st.view.is_none() && st.pending_image.is_none());
        assert!(st.prefetched_fits.is_empty());
        assert!(!st.engine.is_key_active(&b, 0));
    }

    #[test]
    fn raster_detail_region_is_padded_and_bounded() {
        let region = padded_raster_region([1000.2, 500.4, 2200.1, 1600.7], [8361, 11181])
            .expect("visible region should fit the detail budget");
        assert!(region[0] < 1001);
        assert!(region[1] < 501);
        assert!(region[0] + region[2] > 2300);
        assert!(region[1] + region[3] > 1700);
        assert!(u64::from(region[2]) * u64::from(region[3]) <= 16_000_000);

        assert!(padded_raster_region([0.0, 0.0, 8361.0, 11181.0], [8361, 11181]).is_none());
    }

    #[test]
    fn actual_size_maps_one_source_pixel_to_one_physical_pixel() {
        let mut state = ViewerState::new(AppConfig::default());
        state.sync_pixels_per_point(1.5);
        state.actual_size();
        assert!((state.zoom * state.pixels_per_point - 1.0).abs() < 1e-6);
        assert_eq!(state.zoom_percent(1.0), 100);

        state.sync_pixels_per_point(2.0);
        assert!((state.zoom * state.pixels_per_point - 1.0).abs() < 1e-6);
        assert_eq!(state.zoom_percent(1.0), 100);
    }

    #[test]
    fn actual_size_at_preserves_anchor_across_dpis() {
        for ppp in [1.0f32, 1.25, 1.5, 1.75, 2.0] {
            let mut state = ViewerState::new(AppConfig::default());
            state.sync_pixels_per_point(ppp);
            state.last_canvas_rect = Some(Rect::from_min_max(pos2(0.0, 0.0), pos2(1600.0, 1000.0)));
            // Provide a logical base size via meta so current_base_size works
            state.meta.width = 5000;
            state.meta.height = 4000;
            state.engine.clear();
            state.fit_to_window();
            let (_, fit_factor) = state.display_target_size(5000.0, 4000.0, egui::vec2(1600.0, 1000.0));
            state.target_zoom = fit_factor;
            state.zoom = fit_factor;
            for (sx, sy) in [(230.3, 410.7), (800.0, 500.0), (1290.2, 210.4)] {
                state.fit_to_window();
                state.zoom = fit_factor;
                state.target_zoom = fit_factor;
                let rect = state.last_canvas_rect.unwrap();
                let origin = state.canvas_origin(rect);
                let u_before = (sx - (origin.x + state.offset.x)) / state.zoom + 2500.0;
                let v_before = (sy - (origin.y + state.offset.y)) / state.zoom + 2000.0;
                let p = pos2(sx, sy);
                state.actual_size_at(p, state.last_canvas_rect.unwrap());
                let scale_logical = (1.0f32 / ppp).round() / ppp;
                let raw_tl_x = origin.x + state.offset.x - 2500.0 * scale_logical;
                let raw_tl_y = origin.y + state.offset.y - 2000.0 * scale_logical;
                let tpx = (raw_tl_x * ppp).round();
                let tpy = (raw_tl_y * ppp).round();
                // 源像素区间 [floor(u), floor(u)+1) 映射到屏幕 [tpx+floor(u), tpx+floor(u)+1)
                let screen_x_phys = tpx + u_before.floor() + 0.5;
                let screen_y_phys = tpy + v_before.floor() + 0.5;
                let err = ((screen_x_phys - sx * ppp).powi(2) + (screen_y_phys - sy * ppp).powi(2)).sqrt();
                assert!(err < 1.0, "ppp={ppp} anchor drift exceeds 1px: {err:.3}");
                // 源像素格中心在放大后距原点击物理位置不超过半像素（严格像素网格极限）
                let cx_delta = (tpx + u_before.floor() + 0.5 - sx * ppp).abs();
                let cy_delta = (tpy + v_before.floor() + 0.5 - sy * ppp).abs();
                assert!(
                    cx_delta <= 0.5001 && cy_delta <= 0.5001,
                    "ppp={ppp} texel center delta exceeds 0.5px: ({cx_delta:.4}, {cy_delta:.4})"
                );
            }
        }
    }

    pub(crate) struct TempDir(pub(crate) PathBuf);
    impl TempDir {
        /// 在系统临时目录下创建进程+线程唯一的临时目录，Drop 时清理（panic 安全）。
        pub(crate) fn create(prefix: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "{prefix}-{}-{:?}",
                std::process::id(),
                std::thread::current().id()
            ));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    pub(super) fn make_images(names: &[&str]) -> (TempDir, Vec<PathBuf>) {
        let entries: Vec<(&str, u32, u32)> = names.iter().map(|n| (*n, 4, 3)).collect();
        let (guard, paths) = make_media_in("kv-state-test", &entries, [10, 20, 30]);
        (guard, paths)
    }

    pub(super) fn test_config() -> AppConfig {
        let mut cfg = AppConfig::default();
        cfg.loop_navigation = false;
        cfg
    }

    #[test]
    fn rapid_thumb_clicks_with_list_filter_and_stale_results() {
        let names: Vec<String> = (0..24).map(|i| format!("pic_{i:02}.png")).collect();
        let entries: Vec<(&str, u32, u32)> =
            names.iter().map(|n| (n.as_str(), 640, 480)).collect();
        let (_t, paths) = make_media(&entries);
        let ctx = egui::Context::default();
        let mut st = ViewerState::new(test_config());
        st.thumb_open = true;
        st.set_files(paths.clone(), 0);

        let mut rng: u64 = 0x1234_5678_9abc_def0;
        for step in 0..800u32 {
            rng = rng.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            let n = st.files.len();
            match step % 13 {
                0 if n > 0 => st.select_thumb_path((rng as usize) % (n + 5), false, false),
                1 if n > 0 => st.select_thumb_path((rng as usize) % n, true, false),
                2 if n > 0 => st.select_thumb_path((rng as usize) % n, false, true),
                3 => st.select_thumb_path(usize::MAX, false, false),
                4 => {
                    st.set_search_query("pic_1".into());
                    st.select_index(0, 1.0);
                }
                5 => st.clear_browse_filters(),
                6 => st.refresh_browse_view(),
                _ if n > 0 => st.select_index((rng as usize) % n, 1.0),
                _ => {}
            }
            if step % 4 == 0 {
                st.tick_hi_res_rerender(&ctx);
                st.drain_results(&ctx);
            }
            assert!(st.current_idx.is_none_or(|idx| idx < st.files.len()));
        }

        st.clear_browse_filters();
        let target = paths[7].clone();
        let final_idx = st.files.iter().position(|p| *p == target).unwrap();
        st.select_thumb_path(final_idx, false, false);
        st.select_thumb_path(final_idx, false, false);
        let stale_stamp = crate::worker::file_stamp(&target);
        let _ = st.meta_light_tx.send((
            0,
            target.clone(),
            0,
            stale_stamp,
            Ok((crate::decode::FileMeta::default(), 1)),
        ));
        st.drain_lightweight_meta();
        assert!(st.error.is_none(), "过期 seq 的元信息结果不应触发 Full 回退");

        let loaded = pump_until(&mut st, &ctx, Duration::from_secs(10), |st| {
            st.current_path() == Some(target.as_path())
                && st.engine.is_key_active(&target, 0)
                && st.engine.is_ready()
        });
        assert!(loaded, "快速连点收敛后当前图应完成解码显示");
        st.drain_lightweight_meta();
        assert!(st.meta_light_inflight.is_none());
        assert_eq!(
            st.meta_light_worker.as_ref().and_then(|h| h.thread().name()).map(str::to_owned),
            Some("kakaview-meta-light".to_string())
        );
    }

    #[test]
    fn export_psd_and_psb_source_keeps_native_pixel_dimensions() {
        use rust_motion_psd::{ColorMode, Compression, PsdBuilder};
        use rust_motion_psd::builder::PixelData;
        let dir = TempDir::create("kv-export-psd-native");
        for (ext, is_psb) in [("psd", false), ("psb", true)] {
            let path = dir.0.join(format!("native-1440x1920.{ext}"));
            let (w, h) = (1440u32, 1920u32);
            let mut rgba = Vec::with_capacity((w * h * 4) as usize);
            for y in 0..h {
                for x in 0..w {
                    rgba.extend_from_slice(&[(x % 251) as u8, (y % 241) as u8, 128, 255]);
                }
            }
            let mut builder = if is_psb {
                PsdBuilder::new(w, h).version(rust_motion_psd::Version::Psb)
            } else {
                PsdBuilder::new(w, h)
            }
            .color_mode(ColorMode::Rgb)
            .compression(Compression::Rle);
            builder.composite(PixelData::Rgba8(rgba));
            std::fs::write(&path, builder.to_bytes().unwrap()).unwrap();

            let out = decode_export_rgba_source(&path, 0, FileKind::Psd, None).unwrap();
            assert_eq!(out.dimensions(), (w, h), "{ext} 导出原始尺寸必须保持 {w}×{h}");
            assert_eq!(out.get_pixel(10, 20).0, [10, 20, 128, 255]);
        }
    }

    #[test]
    fn open_goto_page_gives_feedback_and_handles_page_states() {
        let (_t, paths) = make_media(&[("single.png", 20, 10)]);
        let mut st = ViewerState::new(test_config());
        st.set_files(paths, 0);
        st.open_goto_page();
        assert!(!st.goto_page_open);
        assert!(st.toast.as_ref().is_some_and(|t| t.text.contains("不是多页文档")));

        let pdf = _t.0.join("doc.pdf");
        st.pdf_page_count_hint.insert(pdf.clone(), 8);
        st.set_files(vec![pdf.clone()], 0);
        assert_eq!(st.page_count, 8);
        st.page = 2;
        st.meta_light_inflight = None;
        st.open_goto_page();
        assert!(st.goto_page_open);
        assert_eq!(st.goto_page_text, "3");

        st.goto_page_open = false;
        st.page_count = 1;
        st.pdf_page_count_hint.insert(pdf.clone(), 1);
        st.meta_light_inflight = Some((pdf, 0));
        st.open_goto_page();
        assert!(!st.goto_page_open);
        assert!(st.toast.as_ref().is_some_and(|t| t.text.contains("正在读取文档页数")));

        st.meta_light_inflight = None;
        st.open_goto_page();
        assert!(!st.goto_page_open);
        assert!(st.toast.as_ref().is_some_and(|t| t.text == "当前文档只有 1 页"));
    }

    #[test]
    fn thumb_mode_stays_files_for_single_page_documents() {
        let dir = TempDir::create("kv-thumb-mode");
        let png = dir.0.join("a.png");
        image::RgbImage::from_pixel(4, 3, image::Rgb([10, 20, 30]))
            .save(&png)
            .unwrap();
        let ai = dir.0.join("b-single.ai");
        std::fs::write(&ai, b"%PDF-1.4\nsingle page").unwrap();
        let pdf = dir.0.join("c-single.pdf");
        std::fs::write(&pdf, b"%PDF-1.4\nsingle page").unwrap();
        let tif = dir.0.join("d-single.tif");
        std::fs::write(&tif, b"not-a-real-tiff").unwrap();
        let multi_pdf = dir.0.join("e-multi.pdf");
        std::fs::write(&multi_pdf, b"%PDF-1.4\nmulti page").unwrap();
        let files = vec![png.clone(), ai.clone(), pdf.clone(), tif.clone(), multi_pdf.clone()];

        let mut st = ViewerState::new(test_config());
        st.set_files(files, 0);
        assert_eq!(st.thumb_mode, ThumbStripMode::Files);
        let idx_of = |st: &ViewerState, p: &PathBuf| st.files.iter().position(|f| f == p).unwrap();
        let (png_i, ai_i, pdf_i, tif_i, multi_i) = (
            idx_of(&st, &png),
            idx_of(&st, &ai),
            idx_of(&st, &pdf),
            idx_of(&st, &tif),
            idx_of(&st, &multi_pdf),
        );

        st.pdf_page_count_hint.insert(ai.clone(), 1);
        st.pdf_page_count_hint.insert(pdf.clone(), 1);
        st.pdf_page_count_hint.insert(multi_pdf.clone(), 5);
        for idx in [ai_i, pdf_i, tif_i] {
            st.select_index(idx, 0.0);
            assert_eq!(st.thumb_mode, ThumbStripMode::Files);
        }

        st.select_index(multi_i, 0.0);
        assert_eq!(st.thumb_mode, ThumbStripMode::Files);
        st.thumb_mode = ThumbStripMode::Pages;
        st.page_count = 5;
        st.select_index(png_i, 0.0);
        assert_eq!(st.thumb_mode, ThumbStripMode::Files);
        assert_eq!(st.files.len(), 5);

        st.select_index(multi_i, 0.0);
        assert_eq!(st.thumb_mode, ThumbStripMode::Files);
        st.thumb_mode = ThumbStripMode::Pages;
        st.select_index(ai_i, 0.0);
        assert_eq!(st.thumb_mode, ThumbStripMode::Files);

        st.thumb_mode = ThumbStripMode::Pages;
        st.page_count = 1;
        st.reload_current_after_external_change();
        assert_eq!(st.thumb_mode, ThumbStripMode::Files);
    }

    /// 统一的测试造图步骤：在进程+线程唯一的临时目录里按 (文件名, 宽, 高) 生成 PNG/GIF。
    pub(super) fn make_media_in(
        prefix: &str,
        entries: &[(&str, u32, u32)],
        rgb: [u8; 3],
    ) -> (TempDir, Vec<PathBuf>) {
        let guard = TempDir::create(prefix);
        let mut paths = Vec::new();
        for (name, w, h) in entries {
            let p = guard.0.join(name);
            image::RgbImage::from_pixel(*w, *h, image::Rgb(rgb))
                .save(&p)
                .unwrap();
            paths.push(p);
        }
        (guard, paths)
    }

    /// 生成文件名/尺寸可区分的合成图片（GIF、PNG 都按扩展名编码）。
    pub(super) fn make_media(entries: &[(&str, u32, u32)]) -> (TempDir, Vec<PathBuf>) {
        make_media_in("kv-browse-test", entries, [31, 186, 122])
    }

    /// 指定的独立目录（用于目录扫描/刷新场景），保留目录路径与文件列表。
    pub(super) fn make_dir_media(
        label: &str,
        entries: &[(&str, u32, u32)],
    ) -> (TempDir, PathBuf, Vec<PathBuf>) {
        let prefix = format!("kv-dirscan-test-{label}");
        let (guard, paths) = make_media_in(&prefix, entries, [31, 186, 122]);
        let root = paths.first().and_then(|p| p.parent()).map(Path::to_path_buf);
        let root = root.unwrap_or_else(|| guard.0.clone());
        (guard, root, paths)
    }

    /// 按主循环顺序驱动引擎与解码结果，直到条件满足或超时（失败返回 false）。
    pub(super) fn pump_until(
        st: &mut ViewerState,
        ctx: &egui::Context,
        timeout: Duration,
        mut ready: impl FnMut(&ViewerState) -> bool,
    ) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            st.tick_hi_res_rerender(ctx);
            st.drain_results(ctx);
            if ready(st) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        false
    }

    #[test]
    fn thumb_completion_never_flashes_low_res_thumbnail_on_canvas() {
        let (_t, paths) = make_media(&[("a.png", 600, 400), ("b.png", 800, 600)]);
        let (a, b) = (paths[0].clone(), paths[1].clone());
        let ctx = egui::Context::default();
        let _ = ctx.run_ui(egui::RawInput { max_texture_side: Some(8192), ..Default::default() }, |_| {});
        let mut st = ViewerState::new(test_config());
        st.thumb_open = true;
        st.set_files(vec![a.clone(), b.clone()], 0);
        assert!(pump_until(&mut st, &ctx, Duration::from_secs(10), |st| {
            st.engine.is_key_active(&a, 0) && st.engine.is_ready()
        }), "A 底图应就绪");
        st.tick_hi_res_rerender(&ctx);
        st.drain_results(&ctx);

        // Switch to B without waiting for B's fit texture; B's thumbnail arrives while engine not ready.
        st.select_index(1, 1.0);
        let thumb_meta = crate::decode::FileMeta {
            width: 800,
            height: 600,
            page_count: 1,
            ..Default::default()
        };
        st.pool.deliver_finished_for_test(
            JobKey::Thumb { path: b.clone(), page: 0 },
            st.snapshot_stamp(&b),
            Ok(crate::decode::DecodedImage {
                rgba: Arc::new(image::RgbaImage::new(288, 216)),
                meta: thumb_meta,
                kind: FileKind::Raster,
                gif_frames: Vec::new(),
            }),
        );
        st.drain_results(&ctx);
        assert!(
            st.view.as_ref().is_none_or(|v| v.texture.size()[0].max(v.texture.size()[1]) > 300),
            "缩略图结果绝不得安装成主画布纹理"
        );
        assert!(st.thumb_for_path(&b).is_some(), "缩略图仍正常进入缩略图面板缓存");

        // Direct provisional installation rules: never overwrite a sharper same-key preview or ready engine.
        let hi_tex = ctx.load_texture("test-hi", egui::ColorImage::new([1200, 900], vec![egui::Color32::WHITE; 1200 * 900]), egui::TextureOptions::LINEAR);
        let lo_tex = ctx.load_texture("test-lo", egui::ColorImage::new([288, 216], vec![egui::Color32::WHITE; 288 * 216]), egui::TextureOptions::LINEAR);
        let mut m_hi = crate::decode::FileMeta { width: 800, height: 600, ..Default::default() };
        st.install_current_texture(ImageKey { path: b.clone(), page: 0 }, hi_tex.clone(), FileKind::Raster, m_hi.clone(), true);
        assert!(st.view.as_ref().is_some_and(|v| v.texture.id() == hi_tex.id()));
        // Lower-res provisional arrives later: must be rejected.
        st.install_current_texture(ImageKey { path: b.clone(), page: 0 }, lo_tex.clone(), FileKind::Raster, m_hi.clone(), true);
        assert_eq!(st.view.as_ref().unwrap().texture.id(), hi_tex.id(), "低分辨率临时预览不得覆盖更高清预览");
        m_hi.width = 0;
    }

    #[test]
    fn engine_canvas_geometry_applies_new_fit_in_same_frame_it_appears() {
        let (_t, paths) = make_media(&[("wide.png", 1200, 400), ("tall.png", 400, 1200)]);
        let (wide, tall) = (paths[0].clone(), paths[1].clone());
        let ctx = egui::Context::default();
        let _ = ctx.run_ui(egui::RawInput { max_texture_side: Some(8192), ..Default::default() }, |_| {});
        let mut st = ViewerState::new(test_config());
        st.set_files(vec![wide.clone(), tall.clone()], 0);
        let wide_idx = st.files.iter().position(|p| p == &wide).unwrap();
        st.select_index(wide_idx, 1.0);
        let ok = pump_until(&mut st, &ctx, Duration::from_secs(10), |st| {
            st.engine.is_key_active(&wide, 0) && st.engine.is_ready()
        });
        assert!(ok, "st.engine key={:?} err={:?} view={:?}", st.engine.current_key(), st.error, st.view.as_ref().map(|v| (v.key.path.clone(), v.texture.size(), v.provisional)));
        st.tick_hi_res_rerender(&ctx);
        st.drain_results(&ctx);

        let tall_idx = st.files.iter().position(|p| p == &tall).unwrap();
        st.select_index(tall_idx, 1.0);
        let canvas_rect = Rect::from_min_size(pos2(0.0, 0.0), egui::vec2(1200.0, 900.0));
        let mut saw_new_tex = false;
        for _ in 0..200 {
            st.tick_hi_res_rerender(&ctx);
            st.drain_results(&ctx);
            st.prepare_canvas_frame(&ctx);
            let tex = st.canvas_view_texture();
            if let Some(tex) = tex {
                let drawn_tex_id = st.view.as_ref().map(|v| v.texture.id());
                let _ = ctx.run_ui(egui::RawInput { max_texture_side: Some(8192), ..Default::default() }, |ui| {
                    st.draw_canvas_image(ui, canvas_rect, &tex, 0.016);
                });
                if st.engine.is_key_active(&tall, 0) && st.engine.is_ready() {
                    assert_eq!(Some(tex.id()), drawn_tex_id.or(Some(tex.id())), "引擎就绪后 view 与画布纹理一致");
                    // tall (400x1200) fit factor on 1200x900 canvas must match tall aspect, never wide aspect
                    let expected_fit = st.display_target_size(400.0, 1200.0, canvas_rect.size()).1;
                    assert!((st.zoom - expected_fit).abs() < 1e-4, "新 fit 出现的同一帧 zoom 就必须是新图 fit 值");
                    assert!(!st.engine_showing_retained_view());
                    saw_new_tex = true;
                    break;
                } else if st.view.as_ref().is_some_and(|v| v.key.path == wide) {
                    // While showing retained wide image, zoom and base size must belong to wide (1200x400)
                    let base = st.base_size_for_texture(&tex);
                    assert!((base.x - 1200.0).abs() < 0.01 && (base.y - 400.0).abs() < 0.01);
                    let expected_fit = st.display_target_size(1200.0, 400.0, canvas_rect.size()).1;
                    assert!((st.zoom - expected_fit).abs() < 1e-4, "显示保留帧时缩放系数必须属于保留帧自身");
                }
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(saw_new_tex, "tall 图底图应最终上屏");
    }

    #[test]
    fn disabled_formats_are_excluded_from_folder_scan() {
        let (guard, root, paths) = make_dir_media("ext-filter", &[("a.png", 8, 8)]);
        let _keep = guard;
        let src_png = &paths[0];
        std::fs::copy(src_png, root.join("b.pdf")).unwrap();
        std::fs::copy(src_png, root.join("c.ai")).unwrap();
        std::fs::copy(src_png, root.join("d.psd")).unwrap();
        let mut cfg = test_config();
        cfg.set_format_enabled_in_app("ai", false);
        cfg.set_format_enabled_in_app("PDF", false);
        assert!(!ext_enabled_for_path(&cfg, Path::new("x.ai")));
        assert!(ext_enabled_for_path(&cfg, Path::new("x.png")));
        let scan = scan_dir_images_filtered(&root, &cfg).unwrap();
        let exts: Vec<&str> = scan.files.iter().filter_map(|p| p.extension().and_then(|e| e.to_str())).collect();
        assert_eq!(exts.len(), 2, "expected only png and psd in scan, got {:?}", exts);
        assert!(exts.contains(&"png") && exts.contains(&"psd"));
    }

    fn make_dir_with_disabled_ext(
        label: &str,
        enabled_names: &[&str],
        disabled_name: &str,
    ) -> (TempDir, PathBuf, Vec<PathBuf>) {
        let mut entries: Vec<(&str, u32, u32)> = enabled_names.iter().map(|n| (*n, 8, 8)).collect();
        let fallback_png = "fallback_enabled.png";
        entries.push((fallback_png, 8, 8));
        let (guard, root, mut paths) = make_dir_media(label, &entries);
        let renamed = root.join(disabled_name);
        std::fs::rename(&root.join(fallback_png), &renamed).unwrap();
        paths.retain(|p| p.file_name().and_then(|s| s.to_str()) != Some(fallback_png));
        paths.push(renamed);
        (guard, root, paths)
    }

    #[test]
    fn opening_folder_with_disabled_formats_still_lists_only_enabled_formats() {
        let (guard, root, _) = make_dir_with_disabled_ext("open-disabled", &["a.png"], "b.ai");
        let _keep = guard;
        let mut cfg = test_config();
        cfg.set_format_enabled_in_app("ai", false);
        let ctx = egui::Context::default();
        let mut st = ViewerState::new(cfg);
        st.open_target(&root);
        assert!(pump_until(&mut st, &ctx, Duration::from_secs(5), |st| st.all_files.len() == 1), "expected exactly 1 enabled file, got {}", st.all_files.len());
        assert!(st.all_files[0].extension().is_some_and(|e| e == "png"));
    }

    #[test]
    fn explicitly_opened_disabled_format_stays_visible_in_its_list() {
        let (_guard, root, files) = make_dir_with_disabled_ext("explicit-disabled", &["a.png"], "b.ai");
        let ai = files[1].clone();
        assert!(root.join("b.ai").is_file());
        let mut cfg = test_config();
        cfg.set_format_enabled_in_app("ai", false);
        let mut st = ViewerState::new(cfg);
        st.set_files(files.clone(), 1);
        st.apply_browse_filter(None);
        assert_eq!(st.current_path(), Some(ai.as_path()));
        assert!(st.files.iter().any(|p| p == &ai));
        st.apply_browse_filter(Some(&norm_key(&ai)));
        assert!(st.files.iter().any(|p| p == &ai));
    }

    fn view_path(st: &ViewerState) -> Option<&Path> {
        st.view.as_ref().map(|v| v.key.path.as_path())
    }

    /// 按指定代次与模式投递一次成功的目录扫描完成事件，并走真实 poll_async_events。
    pub(super) fn deliver_dir_scan(
        st: &mut ViewerState,
        scan_gen: u64,
        mode: DirScanMode,
        files: Vec<PathBuf>,
    ) {
        deliver_dir_scan_outcome(
            st,
            scan_gen,
            mode,
            DirScanOutcome::Ok {
                scan: DirScanSnapshot::from_paths(files),
                retain: Vec::new(),
                retain_all_old: false,
                warning: None,
            },
        );
    }

    pub(super) fn deliver_dir_scan_outcome(
        st: &mut ViewerState,
        scan_gen: u64,
        mode: DirScanMode,
        outcome: DirScanOutcome,
    ) {
        st.dir_scan.done_tx
            .send(DirectoryScanEvent {
                scan_gen,
                mode,
                outcome,
            })
            .unwrap();
        st.poll_async_events();
    }

    #[test]
    fn loop_disabled_stops_at_boundaries_and_enabled_wraps() {
        let (_t, paths) = make_images(&["a.png", "b.png", "c.png"]);
        let mut st = ViewerState::new(test_config());
        st.set_files(paths.clone(), 0);
        st.prev();
        assert_eq!(st.current_idx, Some(0));
        st.next();
        st.next();
        st.next();
        assert_eq!(st.current_idx, Some(2));
        st.config.loop_navigation = true;
        st.next();
        assert_eq!(st.current_idx, Some(0));
        st.prev();
        assert_eq!(st.current_idx, Some(2));
    }

    #[test]
    fn filter_and_remove_keep_all_files_consistent() {
        let (_t, paths) = make_images(&["pic1.jpg", "pic2.jpg", "note.png"]);
        let mut st = ViewerState::new(test_config());
        st.set_files(paths.clone(), 0);
        assert_eq!(st.all_files.len(), 3);
        st.set_search_query("pic1".into());
        assert_eq!(st.files.len(), 1);
        assert_eq!(st.all_files.len(), 3);
        assert!(st.is_browse_filtered());
        st.clear_browse_filters();
        assert_eq!(st.files.len(), 3);
        assert!(st.current_path().is_some());
        st.remove_at(0);
        assert_eq!(st.files.len(), 2);
        assert_eq!(st.all_files.len(), 2);
    }

    /// 回归保护：切图触发的异步配置保存必须写进库单测专用的临时路径，
    /// 释放 ViewerState（ConfigSaver::drop 收尾）后，最终落盘的是最后一次切图的结果。
    #[test]
    fn select_index_saves_recents_to_isolated_test_config_after_drop() {
        let (_t, paths) = make_images(&["a.png", "b.png", "c.png"]);
        let config_path = crate::config::test_config_path();
        assert!(config_path.starts_with(std::env::temp_dir()));
        assert_ne!(config_path, crate::config::config_dir().join("config.json"));
        let _ = std::fs::remove_dir_all(config_path.parent().unwrap());
        {
            let mut st = ViewerState::new(test_config());
            st.set_files(paths.clone(), 0);
            st.select_index(1, 1.0);
            st.select_index(2, 1.0);
        }
        let saved: AppConfig =
            serde_json::from_str(&std::fs::read_to_string(&config_path).unwrap()).unwrap();
        let expected: Vec<String> = paths
            .iter()
            .rev()
            .map(|p| p.to_string_lossy().to_string())
            .collect();
        assert_eq!(saved.recents, expected);
        assert_eq!(
            saved.last_dir.as_deref(),
            paths[2].parent().and_then(|p| p.to_str())
        );

        std::fs::remove_dir_all(config_path.parent().unwrap()).ok();
    }

    #[test]
    fn sort_order_change_preserves_current_file() {
        let (_t, paths) = make_images(&["b.png", "a.png", "c.png"]);
        let mut st = ViewerState::new(test_config());
        st.set_files(paths.clone(), 2);
        let cur = st.current_path().map(normalize_path);
        st.set_sort_order(SortOrder::Size);
        assert_eq!(st.current_path().map(normalize_path), cur);
        st.toggle_sort_descending();
        assert_eq!(st.current_path().map(normalize_path), cur);
    }

    // ---- browse_selection_：筛选/排序后高亮、current_path、实际画面与删除确认目标一致 ----

    #[test]
    fn browse_selection_filter_gif_switches_canvas_and_delete_confirm_to_visible_file() {
        // 名称序下 banana 不与 apple 相邻（中间隔 apple2），apple 的相邻预取
        // 不会把 banana 的解码结果提前带回来，避免掩盖“未真正换图”的缺陷
        let (_t, paths) = make_media(&[
            ("apple.gif", 6, 4),
            ("apple2.gif", 3, 3),
            ("banana.gif", 9, 5),
        ]);
        let (apple, banana) = (paths[0].clone(), paths[2].clone());
        let ctx = egui::Context::default();
        let mut st = ViewerState::new(test_config());
        st.set_files(paths.clone(), 0);
        assert_eq!(
            st.files,
            vec![apple.clone(), paths[1].clone(), banana.clone()]
        );
        assert!(
            pump_until(&mut st, &ctx, Duration::from_secs(20), |st| {
                st.view
                    .as_ref()
                    .is_some_and(|v| !v.provisional && v.key.path == apple)
            }),
            "apple.gif 未完成加载"
        );
        assert_eq!(st.view.as_ref().unwrap().meta.width, 6);

        // A 在第 0 项，筛选结果里 B 也在第 0 项：画面必须真的切到 B
        st.set_search_query("banana".into());
        assert_eq!(st.files, vec![banana.clone()]);
        assert!(
            pump_until(&mut st, &ctx, Duration::from_secs(20), |st| {
                st.view
                    .as_ref()
                    .is_some_and(|v| !v.provisional && v.key.path == banana)
            }),
            "筛选后画布未切换到 banana.gif"
        );
        assert_eq!(st.current_path(), Some(banana.as_path()));
        let view = st.view.as_ref().unwrap();
        assert_eq!((view.meta.width, view.meta.height), (9, 5));

        st.config.confirm_delete = true;
        st.request_delete_current();
        assert_eq!(st.pending_delete_paths, vec![banana.clone()]);
        st.cancel_pending_delete();
        assert!(apple.is_file() && banana.is_file());
    }

    #[test]
    fn browse_selection_filter_png_engine_switches_when_current_hidden_at_other_index() {
        let (_t, paths) = make_media(&[
            ("apple.png", 5, 3),
            ("banana.png", 7, 4),
            ("cherry.png", 4, 4),
        ]);
        let (apple, banana, cherry) = (paths[0].clone(), paths[1].clone(), paths[2].clone());
        let ctx = egui::Context::default();
        let mut st = ViewerState::new(test_config());
        st.set_files(paths.clone(), 2); // 旧索引非 0：当前是 cherry
        assert!(
            pump_until(&mut st, &ctx, Duration::from_secs(20), |st| {
                st.engine.is_key_active(&cherry, 0) && st.engine.is_ready()
            }),
            "cherry.png 未完成加载"
        );

        st.set_search_query("banana".into());
        assert_eq!(st.files, vec![banana.clone()]);
        assert!(
            pump_until(&mut st, &ctx, Duration::from_secs(20), |st| {
                st.engine.is_key_active(&banana, 0) && st.engine.is_ready()
            }),
            "筛选后引擎未切换到 banana.png"
        );
        assert_eq!(st.engine.logical_size(), Some((7, 4)));
        assert_eq!(st.current_path(), Some(banana.as_path()));
        assert_eq!(st.current_idx, Some(0));
        assert_eq!(view_path(&st), Some(banana.as_path()));
        let view = st.view.as_ref().expect("engine fit 图像应已安装到 view");
        assert_eq!((view.meta.width, view.meta.height), (7, 4));

        st.config.confirm_delete = true;
        st.request_delete_current();
        assert_eq!(st.pending_delete_paths, vec![banana.clone()]);
        st.cancel_pending_delete();
        for p in [&apple, &banana, &cherry] {
            assert!(p.is_file());
        }
    }

    #[test]
    fn browse_selection_favorites_filter_switches_to_visible_file_and_keeps_current_when_included()
    {
        let (_t, paths) = make_media(&[("apple.png", 5, 3), ("banana.png", 7, 4)]);
        let (apple, banana) = (paths[0].clone(), paths[1].clone());
        let ctx = egui::Context::default();
        let mut st = ViewerState::new(test_config());
        st.set_files(paths.clone(), 0);
        assert!(
            pump_until(&mut st, &ctx, Duration::from_secs(20), |st| {
                st.engine.is_key_active(&apple, 0) && st.engine.is_ready()
            }),
            "apple.png 未完成加载"
        );

        // 非搜索入口（格式筛选）仍包含 A 时：继续显示 A
        st.browse_filter.format_ext = Some("png".into());
        st.refresh_browse_view();
        assert_eq!(st.files, vec![apple.clone(), banana.clone()]);
        assert_eq!(st.current_path(), Some(apple.as_path()));
        assert!(st.engine.is_key_active(&apple, 0));

        // 收藏筛选排除 A：切换到 B 并完成加载
        st.config.toggle_favorite(&banana);
        st.browse_filter.format_ext = None;
        st.browse_filter.favorites_only = true;
        st.refresh_browse_view();
        assert_eq!(st.files, vec![banana.clone()]);
        assert!(
            pump_until(&mut st, &ctx, Duration::from_secs(20), |st| {
                st.engine.is_key_active(&banana, 0) && st.engine.is_ready()
            }),
            "收藏筛选后未切换到 banana.png"
        );
        assert_eq!(view_path(&st), Some(banana.as_path()));

        // 清空筛选：当前仍是 B（实际画面对应文件）
        st.clear_browse_filters();
        assert_eq!(st.files, vec![apple.clone(), banana.clone()]);
        assert_eq!(st.current_path(), Some(banana.as_path()));
        assert!(st.engine.is_key_active(&banana, 0));
    }

    #[test]
    fn browse_selection_filter_keeps_visible_multi_selection_and_batches_match() {
        let (_t, paths) = make_media(&[("a.png", 4, 3), ("b.png", 5, 3), ("c.png", 6, 3)]);
        let (a, b, c) = (paths[0].clone(), paths[1].clone(), paths[2].clone());
        let ctx = egui::Context::default();
        let mut st = ViewerState::new(test_config());
        st.set_files(paths.clone(), 0); // 当前 a
        st.select_thumb_path(1, true, false); // Ctrl 选 b
        st.select_thumb_path(2, true, false); // Ctrl 选 c
        st.select_thumb_path(0, true, false); // Ctrl 选 a，当前回到 a
        assert_eq!(st.multi_selected.len(), 3);
        assert!(
            pump_until(&mut st, &ctx, Duration::from_secs(20), |st| {
                st.engine.is_key_active(&a, 0) && st.engine.is_ready()
            }),
            "a.png 未完成加载"
        );

        // 收藏筛选只留 b、c：a 隐藏后退出批量操作，当前回落到 b
        st.config.toggle_favorite(&b);
        st.config.toggle_favorite(&c);
        st.browse_filter.favorites_only = true;
        st.refresh_browse_view();
        assert_eq!(st.files, vec![b.clone(), c.clone()]);
        assert!(
            pump_until(&mut st, &ctx, Duration::from_secs(20), |st| {
                st.engine.is_key_active(&b, 0) && st.engine.is_ready()
            }),
            "筛选回落后未加载 b.png"
        );
        assert_eq!(st.multi_selected.len(), 2);
        assert!(st.multi_selected.contains(&b) && st.multi_selected.contains(&c));
        assert!(!st.multi_selected.contains(&a));

        // 当前 b 在选中集合里：删除当前 = 批量 b、c；批量删除与右键所选一致；每次取消
        st.config.confirm_delete = true;
        st.request_delete_current();
        assert_eq!(st.pending_delete_paths, vec![b.clone(), c.clone()]);
        st.cancel_pending_delete();
        st.delete_selected_files();
        assert_eq!(st.pending_delete_paths, vec![b.clone(), c.clone()]);
        st.cancel_pending_delete();
        st.request_delete_path(&b);
        assert_eq!(st.pending_delete_paths, vec![b.clone(), c.clone()]);
        st.cancel_pending_delete();

        // 清空筛选：a 不再保持选中（隐藏项已退出批量操作），b、c 仍选中
        st.clear_browse_filters();
        assert_eq!(st.files, vec![a.clone(), b.clone(), c.clone()]);
        assert_eq!(st.multi_selected.len(), 2);
        assert!(st.multi_selected.contains(&b) && st.multi_selected.contains(&c));
        assert!(
            !st.multi_selected.contains(&a),
            "被筛选隐藏的 a 不应保持选中"
        );
        for p in [&a, &b, &c] {
            assert!(p.is_file());
        }
    }

    #[test]
    fn browse_selection_sort_keeps_multi_selection_and_moves_shift_anchor_with_file() {
        let (_t, paths) = make_media(&[("a.png", 2, 2), ("b.png", 8, 6), ("c.png", 5, 3)]);
        let (a, b, c) = (paths[0].clone(), paths[1].clone(), paths[2].clone());
        // SortOrder::Size 按文件字节数排序：保留可解码的 PNG，直接核对字节长度递增
        let (la, lb, lc) = (
            std::fs::metadata(&a).unwrap().len(),
            std::fs::metadata(&b).unwrap().len(),
            std::fs::metadata(&c).unwrap().len(),
        );
        assert!(la < lc && lc < lb, "PNG 字节长度应满足 a < c < b: {la}, {lc}, {lb}");
        let mut st = ViewerState::new(test_config());
        st.set_files(paths.clone(), 0); // 名称序 a,b,c
        st.select_thumb_path(2, false, false); // 当前 c，锚点指向 c（索引 2）
        assert_eq!(st.current_path(), Some(c.as_path()));
        assert_eq!(st.selection_anchor, Some(2));

        // 字节大小升序：a < c < b——锚点随文件 c 移动到索引 1
        st.set_sort_order(SortOrder::Size);
        assert_eq!(st.files, vec![a.clone(), c.clone(), b.clone()]);
        assert_eq!(st.current_path(), Some(c.as_path()));
        assert_eq!(st.current_idx, Some(1));
        assert_eq!(st.selection_anchor, Some(1), "Shift 锚点应随文件 c 移动");

        // 当前 b，显式多选 a、c：排序保留全部显式选中项
        st.current_idx = Some(2);
        st.multi_selected = [a.clone(), c.clone()].into_iter().collect();
        st.set_sort_order(SortOrder::Name);
        assert_eq!(st.current_path(), Some(b.as_path()));
        assert_eq!(st.multi_selected.len(), 2);
        assert!(st.multi_selected.contains(&a) && st.multi_selected.contains(&c));
        // 等当前 b 真正显示后再测删除当前与批量所选
        let ctx = egui::Context::default();
        assert!(
            pump_until(&mut st, &ctx, Duration::from_secs(20), |st| {
                st.engine.is_key_active(&b, 0) && st.engine.is_ready()
            }),
            "b.png 未完成加载"
        );

        st.config.confirm_delete = true;
        st.request_delete_current();
        assert_eq!(st.pending_delete_paths, vec![b.clone()]);
        st.cancel_pending_delete();
        st.delete_selected_files();
        assert_eq!(st.pending_delete_paths, vec![a.clone(), c.clone()]);
        st.cancel_pending_delete();

        // Shift 范围选择以移动后的锚点（c，字节大小序索引 1）为基准
        st.set_sort_order(SortOrder::Size);
        assert_eq!(st.selection_anchor, Some(1));
        st.select_thumb_path(2, false, true); // Shift 点 b：范围 = c..=b
        assert_eq!(st.current_path(), Some(b.as_path()));
        assert_eq!(st.selection_anchor, Some(1));
        assert_eq!(st.multi_selected.len(), 3);
        for p in [&a, &b, &c] {
            assert!(st.multi_selected.contains(p));
        }
        for p in [&a, &b, &c] {
            assert!(p.is_file());
        }
    }

    #[test]
    fn browse_selection_zero_results_pins_canvas_then_restores_actual_canvas_file() {
        let (_t, paths) = make_media(&[("apple.png", 5, 3), ("banana.png", 7, 4)]);
        let (apple, banana) = (paths[0].clone(), paths[1].clone());
        let ctx = egui::Context::default();
        let mut st = ViewerState::new(test_config());
        st.set_files(paths.clone(), 0);
        assert!(
            pump_until(&mut st, &ctx, Duration::from_secs(20), |st| {
                st.engine.is_key_active(&apple, 0) && st.engine.is_ready()
            }),
            "apple.png 未完成加载"
        );

        st.set_search_query("zzz-none".into());
        assert!(st.files.is_empty());
        assert_eq!(st.current_idx, None);
        assert_eq!(st.pinned_filter_view.as_deref(), Some(apple.as_path()));
        assert_eq!(view_path(&st), Some(apple.as_path()), "空态保留原画面");

        st.clear_browse_filters();
        assert_eq!(st.files, vec![apple.clone(), banana.clone()]);
        assert_eq!(
            st.current_path(),
            Some(apple.as_path()),
            "恢复后选中实际画面对应文件"
        );
        assert!(st.engine.is_key_active(&apple, 0));

        // 全集为空时没有当前文件
        st.set_files(Vec::new(), 0);
        assert!(!st.has_files());
        assert_eq!(st.current_idx, None);
        assert_eq!(st.pinned_filter_view, None);

        // apply_browse_filter 的“全集为空 → 回主页”分支：先固定画面，再清空全集
        st.set_files(paths.clone(), 0);
        st.set_search_query("zzz-none".into());
        assert_eq!(st.pinned_filter_view.as_deref(), Some(apple.as_path()));
        st.all_files.clear();
        st.refresh_browse_view();
        assert_eq!(st.pinned_filter_view, None);
        assert_eq!(st.current_idx, None);
        assert!(!st.has_files());
        assert!(st.files.is_empty());
    }

    #[test]
    fn browse_selection_rapid_navigation_blocks_delete_while_old_frame_visible() {
        // 用 GIF（非引擎路径）才能在过渡期保留旧画面 pending_image
        let (_t, paths) = make_media(&[("a.gif", 4, 3), ("b.gif", 5, 3), ("c.gif", 6, 3)]);
        let (a, b, c) = (paths[0].clone(), paths[1].clone(), paths[2].clone());
        let ctx = egui::Context::default();
        let mut st = ViewerState::new(test_config());
        st.set_files(paths.clone(), 0);
        assert!(
            pump_until(&mut st, &ctx, Duration::from_secs(20), |st| {
                st.view
                    .as_ref()
                    .is_some_and(|v| !v.provisional && v.key.path == a)
            }),
            "a.gif 未完成加载"
        );

        // 模拟主循环已绘制过 A（真实界面里 begin_image_change 会把旧 view 移入 pending_image）
        st.last_drawn_corners = Some([
            pos2(0.0, 0.0),
            pos2(10.0, 0.0),
            pos2(10.0, 10.0),
            pos2(0.0, 10.0),
        ]);
        // 快速 A→B→C，不等待加载：过渡期旧画面仍在 pending_image 可见，
        // 删除确认对象是列表高亮/current_path 指向的当前文件 C，而不是旧画面 A
        st.next_file();
        st.next_file();
        assert_eq!(st.current_path(), Some(c.as_path()));
        assert_eq!(view_path(&st), None, "过渡期旧 view 已移入 pending_image");
        assert!(
            st.pending_image.is_some(),
            "过渡期旧画面仍可见（pending_image）"
        );
        // 旧画面 A 仍在画布上（pending_image 可见），当前图 C 尚未显示：
        // 此时不得对 C 发起删除（确认与直接删除两条路径都被拦截）
        st.config.confirm_delete = true;
        st.request_delete_current();
        assert!(
            st.pending_delete_paths.is_empty(),
            "过渡期旧画面仍呈现另一文件时不得设置待删目标"
        );
        // confirm_delete=false 的直接删除分支用同一纯判断拦截，不触发实际文件操作
        assert!(st.canvas_shows_stale_frame());
        for p in [&a, &b, &c] {
            assert!(p.is_file(), "过渡期直接删除也不得移除任何文件");
        }

        assert!(
            pump_until(&mut st, &ctx, Duration::from_secs(20), |st| {
                st.view
                    .as_ref()
                    .is_some_and(|v| !v.provisional && v.key.path == c)
            }),
            "稳定后应显示 c.gif"
        );
        assert_eq!(view_path(&st), Some(c.as_path()));
        // 等 C 真正显示后，由用户重新发起：确认目标才是 C
        st.request_delete_current();
        assert_eq!(st.pending_delete_paths, vec![c.clone()]);
        st.cancel_pending_delete();
        for p in [&a, &b, &c] {
            assert!(p.is_file());
        }
    }

    #[test]
    fn browse_selection_rapid_navigation_engine_path_blocks_current_delete_until_ready() {
        // 引擎路径（PNG）：切到 C 后 C 尚未 ready 前，画布仍显示上一文件/旧帧，拦截当前删除
        let (_t, paths) = make_media(&[("a.png", 5, 3), ("b.png", 6, 4), ("c.png", 7, 5)]);
        let (a, b, c) = (paths[0].clone(), paths[1].clone(), paths[2].clone());
        let ctx = egui::Context::default();
        let mut st = ViewerState::new(test_config());
        st.set_files(paths.clone(), 0);
        assert!(
            pump_until(&mut st, &ctx, Duration::from_secs(20), |st| {
                st.engine.is_key_active(&a, 0) && st.engine.is_ready()
            }),
            "a.png 未完成加载"
        );
        // 模拟已绘制过 A，再快速切到 C（不等待加载）
        st.last_drawn_corners = Some([
            pos2(0.0, 0.0),
            pos2(10.0, 0.0),
            pos2(10.0, 10.0),
            pos2(0.0, 10.0),
        ]);
        st.next_file();
        st.next_file();
        assert_eq!(st.current_path(), Some(c.as_path()));
        assert_eq!(
            view_path(&st),
            Some(a.as_path()),
            "引擎切换过渡期在 view 中保留上一张已绘制帧直到新 fit 底图就绪"
        );
        // 主循环 tick 已让引擎接管 C，但首帧还没就绪（确定性构造，不等线程）
        st.engine.open(&ctx, &c, 0, FileKind::Raster, None);
        assert!(st.engine.is_key_active(&c, 0) && !st.engine.is_ready());
        st.config.confirm_delete = true;
        st.request_delete_current();
        assert!(
            st.pending_delete_paths.is_empty(),
            "引擎路径过渡期也不得挂起待删 C"
        );
        // 显式点名（缩略图右键）按点名文件处理：当前画面过渡不影响点名目标
        st.request_delete_path(&c);
        assert_eq!(st.pending_delete_paths, vec![c.clone()]);
        st.cancel_pending_delete();
        st.request_delete_path(&b);
        assert_eq!(st.pending_delete_paths, vec![b.clone()]);
        st.cancel_pending_delete();
        // C 首帧就绪并安装到 view 后，当前图删除恢复
        assert!(
            pump_until(&mut st, &ctx, Duration::from_secs(20), |st| {
                st.engine.is_key_active(&c, 0)
                    && st.engine.is_ready()
                    && st.view.as_ref().is_some_and(|v| v.key.path == c && !v.provisional)
            }),
            "c.png 未完成加载"
        );
        st.request_delete_current();
        assert_eq!(st.pending_delete_paths, vec![c.clone()]);
        st.cancel_pending_delete();
        for p in [&a, &b, &c] {
            assert!(p.is_file());
        }
    }

    #[test]
    fn browse_selection_single_sibling_scan_keeps_opened_file_with_verbatim_prefix() {
        let (_t, paths) = make_media(&[("apple.png", 5, 3), ("banana.png", 7, 4)]);
        let banana = paths[1].clone();
        let ctx = egui::Context::default();
        let mut st = ViewerState::new(test_config());
        // 模拟拖放/剪贴板给出带 \\?\ 前缀的路径：normalize_path 会剥离前缀，
        // 与列表项的 norm_key 不在同一比较域，补扫完成后不应回落排序首项
        let verbatim = PathBuf::from(format!(r"\\?\{}", banana.display()));
        assert!(verbatim.is_file());
        st.open_target(&verbatim);
        assert!(
            pump_until(&mut st, &ctx, Duration::from_secs(10), |st| st.files.len()
                == 2),
            "同目录补扫未完成"
        );
        assert_eq!(st.files.len(), 2);
        assert_eq!(
            st.current_path().map(norm_key),
            Some(norm_key(&verbatim)),
            "补扫后应保持打开的文件，而不是回落到排序首项"
        );
    }

    #[test]
    fn browse_selection_filter_load_failure_reports_visible_target_error() {
        let (_t, paths) = make_media(&[("apple.png", 5, 3)]);
        let apple = paths[0].clone();
        let broken = paths[0].parent().unwrap().join("broken.gif");
        std::fs::write(&broken, b"not a gif at all").unwrap();
        let ctx = egui::Context::default();
        let mut st = ViewerState::new(test_config());
        st.set_files(vec![apple.clone(), broken.clone()], 0);
        assert!(
            pump_until(&mut st, &ctx, Duration::from_secs(20), |st| {
                st.engine.is_key_active(&apple, 0) && st.engine.is_ready()
            }),
            "apple.png 未完成加载"
        );

        st.set_search_query("broken".into());
        assert_eq!(st.files, vec![broken.clone()]);
        assert_eq!(st.current_path(), Some(broken.as_path()));
        assert!(
            pump_until(&mut st, &ctx, Duration::from_secs(20), |st| st
                .error
                .is_some()),
            "损坏文件未给出加载错误"
        );
        assert_eq!(
            st.current_path(),
            Some(broken.as_path()),
            "加载失败后当前目标仍是 broken.gif"
        );
        st.config.confirm_delete = true;
        st.request_delete_current();
        assert_eq!(st.pending_delete_paths, vec![broken.clone()]);
        st.cancel_pending_delete();
        assert!(apple.is_file() && broken.is_file());
    }

    fn reference_local_flip_then_rotate(
        src: &image::RgbaImage,
        angle: i32,
        fh: bool,
        fv: bool,
    ) -> image::RgbaImage {
        let (w, h) = src.dimensions();
        let flipped = |x: u32, y: u32| -> (u32, u32) {
            let fx = if fh { w - 1 - x } else { x };
            let fy = if fv { h - 1 - y } else { y };
            (fx, fy)
        };
        let turns = angle.rem_euclid(360) / 90;
        let (dw, dh) = if turns % 2 == 1 { (h, w) } else { (w, h) };
        image::RgbaImage::from_fn(dw, dh, |dx, dy| {
            let (lx, ly) = match turns {
                0 => (dx, dy),
                1 => (dy, h - 1 - dx),
                2 => (w - 1 - dx, h - 1 - dy),
                3 => (w - 1 - dy, dx),
                _ => unreachable!(),
            };
            let (sx, sy) = flipped(lx, ly);
            *src.get_pixel(sx, sy)
        })
    }

    #[test]
    fn transform_image_matches_local_flip_then_rotate_all_32_combos() {
        let src = image::RgbaImage::from_fn(4, 2, |x, y| {
            image::Rgba([(x * 40 + 11) as u8, (y * 90 + 23) as u8, (x + y * 4) as u8, 255])
        });
        let angles = [0, 90, 180, 270, 360, 450, 540, 630];
        let mut checked = 0;
        for angle in angles {
            for fh in [false, true] {
                for fv in [false, true] {
                    let got = transform_image(&src, angle, fh, fv);
                    let expected = reference_local_flip_then_rotate(&src, angle, fh, fv);
                    assert_eq!(
                        got.dimensions(),
                        expected.dimensions(),
                        "dims mismatch angle={angle} fh={fh} fv={fv}"
                    );
                    assert!(
                        got.pixels().zip(expected.pixels()).all(|(a, b)| a == b),
                        "pixels mismatch angle={angle} fh={fh} fv={fv}"
                    );
                    checked += 1;
                }
            }
        }
        assert_eq!(checked, 32);

        let quarter = transform_image(&src, 90, true, false);
        assert_eq!(quarter.dimensions(), (2, 4));
        assert_eq!(quarter.get_pixel(1, 3), src.get_pixel(0, 0));
        assert_eq!(quarter.get_pixel(0, 3), src.get_pixel(0, 1));
        assert_eq!(quarter.get_pixel(1, 0), src.get_pixel(3, 0));
    }

    #[test]
    fn strip_matching_extension_only_strips_identical_extension() {
        assert_eq!(strip_matching_extension("报告.v2", Some("psd")), "报告.v2");
        assert_eq!(strip_matching_extension("image.min", Some("psd")), "image.min");
        assert_eq!(strip_matching_extension("foo.psd", Some("psd")), "foo");
        assert_eq!(strip_matching_extension("foo.PSD", Some("psd")), "foo");
        assert_eq!(strip_matching_extension("foo.jpg", Some("psd")), "foo.jpg");
        assert_eq!(strip_matching_extension("v1.2.psd", Some("psd")), "v1.2");
        assert_eq!(strip_matching_extension("foo.psd ", Some("psd")), "foo.psd ");
        assert_eq!(strip_matching_extension("foo.psd", None), "foo.psd");
        assert_eq!(strip_matching_extension(".psd", Some("psd")), ".psd");
    }

    #[test]
    fn thumb_failure_backoff_escalates_then_stops_auto_retry() {
        let mut st = ViewerState::new(test_config());
        let p = PathBuf::from(r"C:\kv-test-nonexistent\pic.png");
        let job_key = JobKey::Thumb {
            path: p.clone(),
            page: 0,
        };
        for expected_delay in [
            Some(Duration::from_secs(2)),
            Some(Duration::from_secs(10)),
            Some(Duration::from_secs(10)),
            None,
        ] {
            st.record_thumb_failure(job_key.clone());
            assert_eq!(st.thumb_retry_delay(&job_key), expected_delay);
        }
        assert!(st.thumb_auto_retry_blocked(&job_key));
        st.submit_thumb_job(&p, 0, 3);
        assert!(st.thumb_failed(&p, 0));
        assert!(st.thumb_fail_counts.contains_key(&job_key));

        st.retry_thumb_job(&p, 0);
        assert_eq!(st.thumb_fail_counts.get(&job_key), None);
        assert!(!st.thumb_failed(&p, 0));
        assert!(st.pool.is_inflight(&job_key));
    }

    #[test]
    fn paste_temp_detection_rejects_user_kakaview_paste_folders() {
        let app_temp = std::env::temp_dir()
            .join("kakaview-paste")
            .join("paste-1700000000-1.png");
        assert!(is_paste_temp_path(&app_temp));

        let user_dir = PathBuf::from(r"D:\Photos\kakaview-paste\paste-1700000000-1.png");
        assert!(!is_paste_temp_path(&user_dir));
        let wrong_name = std::env::temp_dir()
            .join("kakaview-paste")
            .join("holiday.png");
        assert!(!is_paste_temp_path(&wrong_name));
    }

    #[test]
    fn delete_key_only_batches_when_current_file_is_in_multi_selection() {
        let (_t, paths) = make_media(&[("a.png", 4, 3), ("b.png", 4, 3), ("c.png", 4, 3)]);
        let (a, b, c) = (paths[0].clone(), paths[1].clone(), paths[2].clone());
        let ctx = egui::Context::default();
        let mut st = ViewerState::new(test_config());
        st.config.confirm_delete = true;
        st.set_files(paths.clone(), 2);
        assert!(
            pump_until(&mut st, &ctx, Duration::from_secs(20), |st| {
                st.engine.is_key_active(&c, 0) && st.engine.is_ready()
            }),
            "c.png 未完成加载"
        );
        st.multi_selected = [a.clone(), b.clone()].into_iter().collect();

        st.request_delete_current();
        assert_eq!(st.pending_delete_paths, vec![c.clone()]);

        st.cancel_pending_delete();
        st.multi_selected.insert(c.clone());
        st.request_delete_current();
        assert_eq!(st.pending_delete_paths.len(), 3);
        assert!(st.pending_delete_paths.iter().any(|p| p == &a));
        assert!(st.pending_delete_paths.iter().any(|p| p == &b));
        assert!(st.pending_delete_paths.iter().any(|p| p == &c));
        st.cancel_pending_delete();
        for p in [&a, &b, &c] {
            assert!(p.is_file(), "确认前绝不删除磁盘文件");
        }
    }

    #[test]
    fn remap_path_in_metadata_is_symmetric_and_reversible() {
        let mut st = ViewerState::new(test_config());
        let old = PathBuf::from(r"D:\pics\old_name.jpg");
        let new = PathBuf::from(r"D:\pics\new_name.jpg");
        let other = PathBuf::from(r"D:\pics\other.jpg");

        st.files = vec![old.clone(), other.clone()];
        st.all_files = st.files.clone();
        st.multi_selected = [old.clone(), other.clone()].into_iter().collect();
        st.config.recents = vec![
            old.to_string_lossy().to_string(),
            other.to_string_lossy().to_string(),
        ];
        st.config.favorites.insert(old.to_string_lossy().to_string());
        st.config
            .tags
            .insert(old.to_string_lossy().to_lowercase(), vec!["精选".into()]);

        st.remap_path_in_metadata(&old, &new);
        assert_eq!(st.files[0], new);
        assert!(st.multi_selected.contains(&new) && !st.multi_selected.contains(&old));
        assert_eq!(st.config.recents[0], new.to_string_lossy().to_string());
        assert!(st.config.favorites.contains(&new.to_string_lossy().to_string()));
        assert_eq!(
            st.config.tags.get(&new.to_string_lossy().to_lowercase()),
            Some(&vec!["精选".to_string()])
        );

        st.remap_path_in_metadata(&new, &old);
        assert_eq!(st.files[0], old);
        assert!(st.multi_selected.contains(&old) && !st.multi_selected.contains(&new));
        assert_eq!(st.config.recents[0], old.to_string_lossy().to_string());
        assert!(st.config.favorites.contains(&old.to_string_lossy().to_string()));
        assert!(!st.config.favorites.contains(&new.to_string_lossy().to_string()));
        assert_eq!(
            st.config.tags.get(&old.to_string_lossy().to_lowercase()),
            Some(&vec!["精选".to_string()])
        );
        assert_eq!(
            st.config.tags.get(&new.to_string_lossy().to_lowercase()),
            None
        );
    }

    #[test]
    fn push_undo_evicts_old_overwrite_backups_and_restore_keeps_backup() {
        let dir = std::env::temp_dir().join(format!(
            "kv-overwrite-backup-test-{}",
            std::process::id()
        ));
        let _ = std::fs::create_dir_all(&dir);
        let _guard = TempDir(dir.clone());

        let target = dir.join("photo.png");
        std::fs::write(&target, b"rotated-pixels").unwrap();
        let mut backups = Vec::new();
        for i in 0..22 {
            let backup = dir.join(format!("fake-overwrite-{i}.png"));
            std::fs::write(&backup, format!("original-{i}")).unwrap();
            backups.push(backup);
        }

        let mut st = ViewerState::new(test_config());
        for backup in &backups {
            st.push_undo(UndoEntry::Overwrite {
                target: target.clone(),
                backup: backup.clone(),
            });
        }
        assert_eq!(st.undo_stack.len(), 20);
        assert!(!backups[0].exists());
        assert!(!backups[1].exists());
        assert!(backups[2].is_file());
        assert!(backups[21].is_file());

        file_ops::restore_overwrite_backup(&target, &backups[21]).unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"original-21");
        assert!(backups[21].is_file(), "恢复后保留备份以便孤儿清理统一管理");
        file_ops::restore_overwrite_backup(&target, &backups[21]).unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"original-21");

        let leftover_tmp = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with(".kv-restore-"))
            .count();
        assert_eq!(leftover_tmp, 0);
    }

    #[test]
    fn next_file_with_single_file_never_cycles_document_pages() {
        let (_t, paths) = make_images(&["only.png"]);
        let mut st = ViewerState::new(test_config());
        st.set_files(paths, 0);
        st.kind = Some(FileKind::Pdf);
        st.page_count = 5;
        st.page = 1;
        st.next_file();
        assert_eq!(st.page, 1);
        assert_eq!(st.current_idx, Some(0));
        assert_eq!(
            st.toast.as_ref().map(|t| t.text.as_str()),
            Some("当前目录只有一个文件")
        );
        st.prev_file();
        assert_eq!(st.page, 1);
        assert_eq!(st.current_idx, Some(0));
    }

    // ---- dir_scan_：目录刷新与切换文件/目录后的扫描任务、计数、代次与当前路径 ----

    #[test]
    fn dir_scan_refresh_second_press_keeps_single_task_and_completes() {
        let (_t, dir_a, a_files) = make_dir_media("seq1", &[("a1.png", 4, 3), ("a2.png", 3, 2)]);
        let mut st = ViewerState::new(test_config());
        st.set_files(a_files.clone(), 0);

        let (gen_a, dir) = st.begin_reload_directory().expect("首次刷新应可发起");
        assert_eq!(dir, dir_a);
        assert_eq!(st.dir_scan_pending(), 1);
        assert_eq!(
            st.dir_scan.active_refresh.as_ref().map(|a| a.scan_gen),
            Some(gen_a)
        );
        assert_eq!(st.dir_scan.scan_gen, gen_a);

        // 再按 Ctrl+R：同一时间只有一个有效刷新，不新增任务也不推进代次
        st.toast = None;
        st.reload_directory();
        assert_eq!(st.dir_scan_pending(), 1);
        assert_eq!(st.dir_scan.scan_gen, gen_a);
        assert_eq!(
            st.dir_scan.active_refresh.as_ref().map(|a| a.scan_gen),
            Some(gen_a)
        );
        assert!(
            st.toast
                .as_ref()
                .is_some_and(|t| t.text.contains("正在刷新列表"))
        );

        // A 完成：活动任务释放、计数归零，可再次刷新
        st.toast = None;
        deliver_dir_scan(
            &mut st,
            gen_a,
            DirScanMode::RefreshDirectory {
                dir: dir_a.clone(),
            },
            a_files.clone(),
        );
        assert!(st.dir_scan.active_refresh.is_none());
        assert_eq!(st.dir_scan_pending(), 0);
        assert!(
            st.toast
                .as_ref()
                .is_some_and(|t| t.text.contains("列表已刷新"))
        );

        let (gen_again, dir_again) = st.begin_reload_directory().expect("完成后应可再次刷新");
        assert_eq!(dir_again, dir_a);
        assert_ne!(gen_again, gen_a);
        assert_eq!(st.dir_scan_pending(), 1);
        assert!(st.dir_scan.active_refresh.is_some());
    }

    #[test]
    fn dir_scan_refresh_switch_to_file_releases_busy_and_allows_refresh() {
        let (_ta, dir_a, a_files) = make_dir_media("real_file_a", &[("a1.png", 4, 3), ("a2.png", 4, 3)]);
        let (_tb, _dir_b, b_files) = make_dir_media("real_file_b", &[("b1.png", 5, 4), ("b2.png", 3, 3)]);
        let b1 = b_files[0].clone();
        let ctx = egui::Context::default();
        let mut st = ViewerState::new(test_config());
        st.open_target(&dir_a);
        assert!(
            pump_until(&mut st, &ctx, Duration::from_secs(20), |st| {
                st.files.len() == 2
                    && st.dir_scan_pending() == 0
                    && st.current_path().map(norm_key) == Some(norm_key(&a_files[0]))
            }),
            "目录 A 未完成打开"
        );

        // A 刷新结果尚未返回时打开 B 文件
        st.reload_directory();
        assert!(st.dir_scan.active_refresh.is_some());
        st.open_target(&b1);
        assert!(st.dir_scan.active_refresh.is_none());
        assert_eq!(st.current_path(), Some(b1.as_path()));
        assert_eq!(st.dir_scan_pending(), 1);

        assert!(
            pump_until(&mut st, &ctx, Duration::from_secs(20), |st| {
                st.dir_scan_pending() == 0
                    && st.files.len() == 2
                    && st.current_path() == Some(b1.as_path())
                    && st.engine.is_key_active(&b1, 0)
                    && st.engine.is_ready()
            }),
            "B 文件及同目录补扫未完成"
        );
        // 等待并消费可能迟到的 A 旧结果：不得干扰 B
        std::thread::sleep(Duration::from_millis(100));
        st.poll_async_events();
        assert!(st.dir_scan.active_refresh.is_none());
        assert_eq!(st.dir_scan_pending(), 0);
        assert_eq!(st.current_path(), Some(b1.as_path()));
        assert_eq!(st.files.len(), 2);

        // 之后必须还能再次发起刷新
        st.toast = None;
        st.reload_directory();
        assert!(st.dir_scan.active_refresh.is_some());
        assert_eq!(st.dir_scan_pending(), 1);
        assert!(
            st.toast
                .as_ref()
                .is_none_or(|t| !t.text.contains("正在刷新列表"))
        );
        assert!(
            pump_until(&mut st, &ctx, Duration::from_secs(20), |st| {
                st.dir_scan.active_refresh.is_none()
                    && st.dir_scan_pending() == 0
                    && st
                        .toast
                        .as_ref()
                        .is_some_and(|t| t.text.contains("列表已刷新"))
            }),
            "B 目录刷新未完成"
        );
    }

    #[test]
    fn dir_scan_refresh_switch_to_dir_or_paths_releases_busy_and_allows_refresh() {
        let (_ta, dir_a, _a_files) = make_dir_media("real_dir_a", &[("a1.png", 4, 3), ("a2.png", 4, 3)]);
        let (_tb, dir_b, b_files) = make_dir_media("real_dir_b", &[("b1.png", 5, 4), ("b2.png", 3, 3)]);
        let b1 = b_files[0].clone();
        let ctx = egui::Context::default();
        let mut st = ViewerState::new(test_config());
        st.open_target(&dir_a);
        assert!(pump_until(&mut st, &ctx, Duration::from_secs(20), |st| {
            st.files.len() == 2 && st.dir_scan_pending() == 0
        }));

        // 刷新 A 后改开目录 B
        st.reload_directory();
        assert!(st.dir_scan.active_refresh.is_some());
        st.open_target(&dir_b);
        assert!(st.dir_scan.active_refresh.is_none());
        assert!(
            pump_until(&mut st, &ctx, Duration::from_secs(20), |st| {
                st.dir_scan_pending() == 0
                    && st.files.len() == 2
                    && st.current_path().map(norm_key) == Some(norm_key(&b1))
            }),
            "目录 B 未完成打开"
        );
        std::thread::sleep(Duration::from_millis(100));
        st.poll_async_events();
        assert!(st.dir_scan.active_refresh.is_none());
        assert_eq!(st.dir_scan_pending(), 0);
        assert_eq!(st.current_path(), Some(b1.as_path()));

        st.toast = None;
        st.reload_directory();
        assert!(st.dir_scan.active_refresh.is_some());
        assert_eq!(st.dir_scan_pending(), 1);
        assert!(
            st.toast
                .as_ref()
                .is_none_or(|t| !t.text.contains("正在刷新列表"))
        );
        assert!(pump_until(&mut st, &ctx, Duration::from_secs(20), |st| {
            st.dir_scan.active_refresh.is_none()
                && st.dir_scan_pending() == 0
                && st
                    .toast
                    .as_ref()
                    .is_some_and(|t| t.text.contains("列表已刷新"))
        }));

        // 刷新期间改开多文件列表
        st.reload_directory();
        assert!(st.dir_scan.active_refresh.is_some());
        st.open_paths(b_files.clone());
        assert!(st.dir_scan.active_refresh.is_none());
        assert!(
            pump_until(&mut st, &ctx, Duration::from_secs(20), |st| {
                st.dir_scan_pending() == 0
                    && st.files.len() == 2
                    && st.current_path().map(norm_key) == Some(norm_key(&b1))
            }),
            "多文件列表未完成打开"
        );
        std::thread::sleep(Duration::from_millis(100));
        st.poll_async_events();
        assert!(st.dir_scan.active_refresh.is_none());
        assert_eq!(st.dir_scan_pending(), 0);
        assert_eq!(st.current_path(), Some(b1.as_path()));

        st.toast = None;
        st.reload_directory();
        assert!(st.dir_scan.active_refresh.is_some());
        assert_eq!(st.dir_scan_pending(), 1);
        assert!(
            st.toast
                .as_ref()
                .is_none_or(|t| !t.text.contains("正在刷新列表"))
        );
    }

    #[test]
    fn dir_scan_stale_a_after_opening_b_file_does_not_disturb_b() {
        let (_ta, dir_a, a_files) = make_dir_media("ctl_file_a", &[("a1.png", 4, 3), ("a2.png", 3, 2)]);
        let (_tb, dir_b, b_files) = make_dir_media("ctl_file_b", &[("b1.png", 5, 4), ("b2.png", 3, 3)]);
        let b1 = b_files[0].clone();
        let mut st = ViewerState::new(test_config());
        st.set_files(a_files.clone(), 0);

        let (gen_a, dir_a_seen) = st.begin_reload_directory().expect("A 刷新应可发起");
        assert_eq!(dir_a_seen, dir_a);
        assert_eq!(st.dir_scan_pending(), 1);

        // 打开 B 文件：先单图显示，再补扫同目录
        st.set_files(vec![b1.clone()], 0);
        let gen_b = st.dir_scan.scan_gen;
        st.dir_scan.mark_sibling_started(&b1);
        assert!(st.dir_scan.active_refresh.is_none());
        assert_eq!(st.dir_scan_pending(), 1);
        assert_eq!(st.current_path(), Some(b1.as_path()));
        assert_eq!(st.files, vec![b1.clone()]);

        // A 旧结果晚到：不得干扰 B 的扫描计数、活动任务和当前路径
        deliver_dir_scan(
            &mut st,
            gen_a,
            DirScanMode::RefreshDirectory {
                dir: dir_a.clone(),
            },
            a_files.clone(),
        );
        assert_eq!(st.dir_scan.scan_gen, gen_b);
        assert_eq!(st.dir_scan_pending(), 1);
        assert!(st.dir_scan.active_refresh.is_none());
        assert_eq!(st.current_path(), Some(b1.as_path()));
        assert_eq!(st.files, vec![b1.clone()]);

        // B 补扫完成
        deliver_dir_scan(
            &mut st,
            gen_b,
            DirScanMode::SingleSibling { target: b1.clone() },
            b_files.clone(),
        );
        assert_eq!(st.dir_scan_pending(), 0);
        assert_eq!(st.files.len(), 2);
        assert_eq!(st.current_path(), Some(b1.as_path()));

        // 下一次 Ctrl+R 可发起
        let (gen_next, dir_next) = st.begin_reload_directory().expect("B 稳定后应可再次刷新");
        assert_eq!(dir_next, dir_b);
        assert_ne!(gen_next, gen_b);
        assert_eq!(st.dir_scan_pending(), 1);
        assert_eq!(
            st.dir_scan.active_refresh.as_ref().map(|a| a.scan_gen),
            Some(gen_next)
        );
    }

    #[test]
    fn dir_scan_stale_a_after_opening_b_dir_or_paths_does_not_disturb_b() {
        let (_ta, dir_a, a_files) = make_dir_media("ctl_dir_a", &[("a1.png", 4, 3), ("a2.png", 3, 2)]);
        let (_tb, dir_b, b_files) = make_dir_media("ctl_dir_b", &[("b1.png", 5, 4), ("b2.png", 3, 3)]);
        let b1 = b_files[0].clone();
        let mut st = ViewerState::new(test_config());
        st.set_files(a_files.clone(), 0);
        let (gen_a, _) = st.begin_reload_directory().expect("A 刷新应可发起");

        // 打开 B 目录（可控）：尚未完成时收到 A 旧结果
        let gen_open_dir = st.dir_scan.mark_open_started();
        assert_eq!(st.dir_scan_pending(), 1);
        assert!(st.dir_scan.open_inflight());
        deliver_dir_scan(
            &mut st,
            gen_a,
            DirScanMode::RefreshDirectory {
                dir: dir_a.clone(),
            },
            a_files.clone(),
        );
        assert_eq!(st.dir_scan.scan_gen, gen_open_dir);
        assert_eq!(st.dir_scan_pending(), 1);
        assert!(st.dir_scan.active_refresh.is_none());
        assert_eq!(st.current_path(), Some(a_files[0].as_path()));

        deliver_dir_scan(
            &mut st,
            gen_open_dir,
            DirScanMode::OpenFolder,
            b_files.clone(),
        );
        assert_eq!(st.dir_scan_pending(), 0);
        assert_eq!(st.files.len(), 2);
        assert_eq!(st.current_path(), Some(b1.as_path()));
        assert!(st.dir_scan.active_refresh.is_none());

        // 打开多文件列表（可控）：尚未完成时收到 A 旧结果
        let gen_paths = st.dir_scan.mark_open_paths_started();
        deliver_dir_scan(
            &mut st,
            gen_a,
            DirScanMode::RefreshDirectory {
                dir: dir_a.clone(),
            },
            a_files.clone(),
        );
        assert_eq!(st.dir_scan.scan_gen, gen_paths);
        assert_eq!(st.dir_scan_pending(), 1);
        assert!(st.dir_scan.active_refresh.is_none());
        deliver_dir_scan(
            &mut st,
            gen_paths,
            DirScanMode::OpenPaths,
            vec![b_files[1].clone(), b1.clone()],
        );
        assert_eq!(st.dir_scan_pending(), 0);
        assert_eq!(st.files.len(), 2);
        assert_eq!(st.current_path(), Some(b1.as_path()));

        let (_, dir_next) = st.begin_reload_directory().expect("B 打开后应可再次刷新");
        assert_eq!(dir_next, dir_b);
        assert_eq!(st.dir_scan_pending(), 1);
    }

    #[test]
    fn dir_scan_refresh_a_then_b_a_late_then_b_complete() {
        let (_ta, dir_a, a_files) = make_dir_media("seq3_a", &[("a1.png", 4, 3), ("a2.png", 3, 2)]);
        let (_tb, dir_b, b_files) = make_dir_media("seq3_b", &[("b1.png", 5, 4), ("b2.png", 3, 3)]);
        let b1 = b_files[0].clone();
        let mut st = ViewerState::new(test_config());
        st.set_files(a_files.clone(), 0);

        // A 刷新
        let (gen_a, _) = st.begin_reload_directory().expect("A 刷新应可发起");
        assert_eq!(st.dir_scan_pending(), 1);

        // 打开 B 文件
        st.set_files(vec![b1.clone()], 0);
        assert!(st.dir_scan.active_refresh.is_none());

        // B 刷新
        let (gen_b, dir_b_seen) = st.begin_reload_directory().expect("B 刷新应可发起");
        assert_eq!(dir_b_seen, dir_b);
        assert_eq!(st.dir_scan_pending(), 1);
        assert_eq!(
            st.dir_scan.active_refresh.as_ref().map(|a| a.scan_gen),
            Some(gen_b)
        );

        // A 旧结果晚到：只结算自己的任务（被忽略），B 仍忙
        st.toast = None;
        deliver_dir_scan(
            &mut st,
            gen_a,
            DirScanMode::RefreshDirectory {
                dir: dir_a.clone(),
            },
            a_files.clone(),
        );
        assert_eq!(st.dir_scan.scan_gen, gen_b);
        assert_eq!(st.dir_scan_pending(), 1);
        assert_eq!(
            st.dir_scan.active_refresh.as_ref().map(|a| a.scan_gen),
            Some(gen_b)
        );
        assert_eq!(st.current_path(), Some(b1.as_path()));
        assert_eq!(st.files, vec![b1.clone()]);
        assert!(st.toast.is_none());

        // B 完成前仍忙：再按 Ctrl+R 仍提示稍候，不新增任务
        st.reload_directory();
        assert_eq!(st.dir_scan_pending(), 1);
        assert_eq!(st.dir_scan.scan_gen, gen_b);
        assert_eq!(
            st.dir_scan.active_refresh.as_ref().map(|a| a.scan_gen),
            Some(gen_b)
        );
        assert!(
            st.toast
                .as_ref()
                .is_some_and(|t| t.text.contains("正在刷新列表"))
        );

        // A 旧结果再次到达也不影响 B
        st.toast = None;
        deliver_dir_scan(
            &mut st,
            gen_a,
            DirScanMode::RefreshDirectory {
                dir: dir_a.clone(),
            },
            a_files.clone(),
        );
        assert_eq!(st.dir_scan_pending(), 1);
        assert!(st.dir_scan.active_refresh.is_some());

        // B 完成：刷新功能恢复
        deliver_dir_scan(
            &mut st,
            gen_b,
            DirScanMode::RefreshDirectory {
                dir: dir_b.clone(),
            },
            b_files.clone(),
        );
        assert!(st.dir_scan.active_refresh.is_none());
        assert_eq!(st.dir_scan_pending(), 0);
        assert_eq!(st.files, b_files);
        assert_eq!(st.current_path(), Some(b1.as_path()));
        assert!(
            st.toast
                .as_ref()
                .is_some_and(|t| t.text.contains("列表已刷新"))
        );

        let (gen_after, dir_after) = st.begin_reload_directory().expect("B 完成后应恢复可用");
        assert_eq!(dir_after, dir_b);
        assert_ne!(gen_after, gen_b);
        assert_eq!(st.dir_scan_pending(), 1);
        assert!(st.dir_scan.active_refresh.is_some());
    }

    #[test]
    fn dir_scan_refresh_while_browsing_keeps_latest_selection_or_falls_back() {
        let (_t, dir_a, a_files) = make_dir_media(
            "seq4",
            &[("a1.png", 4, 3), ("a2.png", 5, 4), ("a3.png", 3, 2)],
        );
        let ctx = egui::Context::default();
        let mut st = ViewerState::new(test_config());
        st.set_files(a_files.clone(), 0);
        assert!(
            pump_until(&mut st, &ctx, Duration::from_secs(20), |st| {
                st.engine.is_key_active(&a_files[0], 0) && st.engine.is_ready()
            }),
            "a1.png 未完成加载"
        );

        // 刷新期间正常翻图到 a2；结果仍有效时保留 a2
        let (gen_r1, _) = st.begin_reload_directory().expect("刷新应可发起");
        st.next_file();
        assert_eq!(st.current_path(), Some(a_files[1].as_path()));
        assert!(st.dir_scan.active_refresh.is_some());
        deliver_dir_scan(
            &mut st,
            gen_r1,
            DirScanMode::RefreshDirectory {
                dir: dir_a.clone(),
            },
            a_files.clone(),
        );
        assert!(st.dir_scan.active_refresh.is_none());
        assert_eq!(st.dir_scan_pending(), 0);
        assert_eq!(st.files, a_files);
        assert_eq!(st.current_path(), Some(a_files[1].as_path()));

        // 刷新期间翻到 a3；结果里 a3 已消失，按 01 规则回落到首项 a1
        let (gen_r2, _) = st.begin_reload_directory().expect("刷新应可发起");
        st.next_file();
        assert_eq!(st.current_path(), Some(a_files[2].as_path()));
        let remaining = vec![a_files[0].clone(), a_files[1].clone()];
        deliver_dir_scan(
            &mut st,
            gen_r2,
            DirScanMode::RefreshDirectory {
                dir: dir_a.clone(),
            },
            remaining.clone(),
        );
        assert!(st.dir_scan.active_refresh.is_none());
        assert_eq!(st.dir_scan_pending(), 0);
        assert_eq!(st.files, remaining);
        assert_eq!(st.current_path(), Some(a_files[0].as_path()));
        assert!(
            pump_until(&mut st, &ctx, Duration::from_secs(20), |st| {
                st.engine.is_key_active(&a_files[0], 0) && st.engine.is_ready()
            }),
            "回落后 a1.png 未完成加载"
        );
        assert_eq!(view_path(&st), Some(a_files[0].as_path()));
    }

    #[test]
    fn dir_scan_single_file_sibling_scan_with_stale_event_only_current_generation_applies() {
        let (_ta, dir_a, a_files) = make_dir_media("seq5_a", &[("a1.png", 4, 3), ("a2.png", 3, 2)]);
        let (_tb, _dir_b, b_files) = make_dir_media("seq5_b", &[("b1.png", 5, 4), ("b2.png", 3, 3)]);
        let target = b_files[1].clone();
        let mut st = ViewerState::new(test_config());
        st.set_files(a_files.clone(), 0);
        let stale_gen = st.dir_scan.scan_gen;

        // 打开单图 B：先显示单图，再补扫同目录
        st.set_files(vec![target.clone()], 0);
        let gen_single = st.dir_scan.scan_gen;
        st.dir_scan.mark_sibling_started(&target);
        assert_eq!(st.files, vec![target.clone()]);
        assert_eq!(st.current_path(), Some(target.as_path()));

        // 同时收到旧结果：不得补全列表或结算当前补扫计数
        deliver_dir_scan(
            &mut st,
            stale_gen,
            DirScanMode::RefreshDirectory {
                dir: dir_a.clone(),
            },
            a_files.clone(),
        );
        assert_eq!(st.dir_scan.scan_gen, gen_single);
        assert_eq!(st.dir_scan_pending(), 1);
        assert_eq!(st.files, vec![target.clone()]);
        assert_eq!(st.current_path(), Some(target.as_path()));

        // 只有当前代次能补全列表，并保留单图打开的目标
        deliver_dir_scan(
            &mut st,
            gen_single,
            DirScanMode::SingleSibling {
                target: target.clone(),
            },
            b_files.clone(),
        );
        assert_eq!(st.dir_scan_pending(), 0);
        assert_eq!(st.all_files, b_files);
        assert_eq!(st.files.len(), 2);
        assert_eq!(st.current_path(), Some(target.as_path()));
        assert_eq!(st.error, None);
    }

    #[test]
    fn dir_scan_refresh_immediately_after_open_dir_or_paths_keeps_open_result() {
        let (_ta, _dir_a, a_files) = make_dir_media("imm_a", &[("a1.png", 4, 3), ("a2.png", 3, 2)]);
        let (_tb, dir_b, b_files) = make_dir_media("imm_b", &[("b1.png", 5, 4), ("b2.png", 3, 3)]);
        let b1 = b_files[0].clone();
        let ctx = egui::Context::default();
        let mut st = ViewerState::new(test_config());
        st.set_files(a_files.clone(), 0);

        // 打开目录 B 后立即按 Ctrl+R（首次 poll 前）：打开请求与代次保留，刷新等待
        st.open_target(&dir_b);
        let gen_open = st.dir_scan.scan_gen;
        assert!(st.dir_scan.open_inflight());
        assert_eq!(st.dir_scan_pending(), 1);
        st.toast = None;
        st.reload_directory();
        assert_eq!(st.dir_scan.scan_gen, gen_open);
        assert_eq!(st.dir_scan_pending(), 1);
        assert!(st.dir_scan.open_inflight());
        assert!(st.dir_scan.active_refresh.is_none());
        assert!(
            st.toast
                .as_ref()
                .is_some_and(|t| t.text.contains("正在打开列表"))
        );
        assert!(
            pump_until(&mut st, &ctx, Duration::from_secs(20), |st| {
                st.dir_scan_pending() == 0
                    && st.files == b_files
                    && st.current_path().map(norm_key) == Some(norm_key(&b1))
            }),
            "打开目录 B 被刷新取消，未进入 B"
        );
        assert!(!st.dir_scan.open_inflight());
        assert!(st.dir_scan.active_refresh.is_none());
        // 打开成功后刷新的是 B
        let (gen_refresh, dir_refresh) = st.begin_reload_directory().expect("B 打开后应可刷新");
        assert_eq!(dir_refresh, dir_b);
        assert_ne!(gen_refresh, gen_open);
        assert_eq!(st.dir_scan_pending(), 1);

        // 多文件列表同理：立即刷新不取消打开
        st.set_files(a_files.clone(), 0);
        st.open_paths(b_files.clone());
        let gen_paths = st.dir_scan.scan_gen;
        assert!(st.dir_scan.open_inflight());
        st.toast = None;
        st.reload_directory();
        assert_eq!(st.dir_scan.scan_gen, gen_paths);
        assert_eq!(st.dir_scan_pending(), 1);
        assert!(
            st.toast
                .as_ref()
                .is_some_and(|t| t.text.contains("正在打开列表"))
        );
        assert!(
            pump_until(&mut st, &ctx, Duration::from_secs(20), |st| {
                st.dir_scan_pending() == 0
                    && st.files == b_files
                    && st.current_path().map(norm_key) == Some(norm_key(&b1))
            }),
            "多文件列表被刷新取消，未进入 B"
        );
        assert!(!st.dir_scan.open_inflight());
        // 单图打开后再立即刷新：单图已先显示，刷新按 B 目录发起
        st.set_files(a_files.clone(), 0);
        st.open_target(&b1);
        assert!(!st.dir_scan.open_inflight());
        assert_eq!(st.dir_scan_pending(), 1);
        st.toast = None;
        st.reload_directory();
        assert!(st.dir_scan.active_refresh.is_some());
        assert_ne!(st.dir_scan.scan_gen, gen_paths);
        assert!(
            pump_until(&mut st, &ctx, Duration::from_secs(20), |st| {
                st.dir_scan_pending() == 0
                    && st.dir_scan.active_refresh.is_none()
                    && st.files == b_files
                    && st.current_path().map(norm_key) == Some(norm_key(&b1))
                    && st
                        .toast
                        .as_ref()
                        .is_some_and(|t| t.text.contains("列表已刷新"))
            }),
            "单图打开后的刷新未完成"
        );
    }

    #[test]
    fn dir_scan_empty_folder_and_refresh_scoping() {
        let (_t, dir_a, a_files) = make_dir_media("empty_a", &[("a1.png", 4, 3), ("a2.png", 3, 2)]);
        let (_tb, dir_b, _b_files) = make_dir_media("empty_b", &[("b1.png", 5, 4)]);
        let (_te, dir_empty, _) = make_dir_media("empty_e", &[]);
        let ctx = egui::Context::default();
        let mut st = ViewerState::new(test_config());

        // 成功但没有图片：打开空目录给准确提示，不误报失败
        st.open_target(&dir_empty);
        assert!(pump_until(&mut st, &ctx, Duration::from_secs(10), |st| {
            st.dir_scan_pending() == 0 && !st.dir_scan.open_inflight()
        }));
        assert!(!st.has_files());
        assert!(
            st.toast
                .as_ref()
                .is_some_and(|t| t.text.contains("没有支持的图片文件") && !t.is_error())
        );

        // 刷新确实为空：只移除该目录范围的项目，混合列表保留别处项目
        st.set_files(
            vec![
                a_files[0].clone(),
                a_files[1].clone(),
                dir_b.join("b1.png"),
            ],
            0,
        );
        let (gen1, dir) = st.begin_reload_directory().expect("混合列表可刷新");
        assert_eq!(dir, dir_a);
        deliver_dir_scan(
            &mut st,
            gen1,
            DirScanMode::RefreshDirectory { dir: dir_a.clone() },
            Vec::new(),
        );
        assert_eq!(st.all_files, vec![dir_b.join("b1.png")]);
        assert_eq!(st.files, vec![dir_b.join("b1.png")]);
        assert_eq!(st.current_path(), Some(dir_b.join("b1.png").as_path()));
        assert!(!st.dir_scan.active_refresh.is_some());
        assert_eq!(st.dir_scan_pending(), 0);

        // 全集为空时回首页
        st.set_files(vec![a_files[0].clone()], 0);
        let (gen2, _) = st.begin_reload_directory().expect("单目录可刷新");
        deliver_dir_scan(
            &mut st,
            gen2,
            DirScanMode::RefreshDirectory { dir: dir_a },
            Vec::new(),
        );
        assert!(st.files.is_empty());
        assert_eq!(st.current_path(), None);
        assert!(!st.has_files());
        assert_eq!(st.toast.as_ref().map(|t| t.is_error()), Some(false));
    }

    #[test]
    fn dir_scan_missing_directory_preserves_state_and_retries() {
        let (_t, dir_a, a_files) = make_dir_media("gone_a", &[("a1.png", 4, 3), ("a2.png", 3, 2)]);
        let ctx = egui::Context::default();
        let mut st = ViewerState::new(test_config());
        st.open_target(&dir_a);
        assert!(pump_until(&mut st, &ctx, Duration::from_secs(20), |st| {
            st.files.len() == 2
                && st.dir_scan_pending() == 0
                && st.engine.is_key_active(&a_files[0], 0)
                && st.engine.is_ready()
        }));
        assert_eq!(st.current_path(), Some(a_files[0].as_path()));

        // 目录被移走：刷新失败，保留上次成功列表、画面与当前项
        std::fs::remove_dir_all(&dir_a).unwrap();
        assert!(!dir_a.exists());
        st.toast = None;
        st.reload_directory();
        assert!(pump_until(&mut st, &ctx, Duration::from_secs(10), |st| {
            st.dir_scan_pending() == 0 && st.dir_scan.active_refresh.is_none()
        }));
        assert_eq!(st.files, a_files);
        assert_eq!(st.all_files, a_files);
        assert_eq!(st.current_path(), Some(a_files[0].as_path()));
        assert!(st.engine.is_key_active(&a_files[0], 0));
        assert!(
            st.toast
                .as_ref()
                .is_some_and(|t| t.is_error() && t.text.contains("刷新失败"))
        );

        // 恢复目录后从正常入口重试成功
        std::fs::create_dir_all(&dir_a).unwrap();
        for (name, w, h) in [("a1.png", 4, 3), ("a2.png", 3, 2), ("a3.png", 6, 5)] {
            image::RgbImage::from_pixel(w, h, image::Rgb([31, 186, 122]))
                .save(dir_a.join(name))
                .unwrap();
        }
        st.toast = None;
        st.reload_directory();
        assert!(pump_until(&mut st, &ctx, Duration::from_secs(10), |st| {
            st.dir_scan_pending() == 0
                && st.files.len() == 3
                && st
                    .toast
                    .as_ref()
                    .is_some_and(|t| t.text.contains("列表已刷新"))
        }));
        assert!(st.files.iter().any(|p| p.ends_with("a3.png")));
    }

    #[test]
    fn dir_scan_partial_entry_failure_keeps_old_items_and_reports_scope() {
        let (_t, dir_a, a_files) = make_dir_media("partial_a", &[("a1.png", 4, 3), ("a2.png", 3, 2)]);
        let (_tb, _dir_b, b_files) = make_dir_media("partial_b", &[("b1.png", 5, 4)]);
        let ctx = egui::Context::default();
        let mut st = ViewerState::new(test_config());
        st.set_files(a_files.clone(), 0);
        let (gen1, _) = st.begin_reload_directory().expect("刷新可发起");
        st.toast = None;
        // 个别条目读取失败：新结果只有 a1，a2 无法确认已移除 -> 保留旧 a2 并提示
        deliver_dir_scan_outcome(
            &mut st,
            gen1,
            DirScanMode::RefreshDirectory { dir: dir_a.clone() },
            DirScanOutcome::Ok {
                scan: DirScanSnapshot::from_paths(vec![a_files[0].clone()]),
                retain: vec![a_files[1].clone()],
                retain_all_old: false,
                warning: Some("条目无法读取：a2.png".into()),
            },
        );
        assert_eq!(st.all_files, a_files);
        assert_eq!(st.files, a_files);
        assert!(st.dir_scan.active_refresh.is_none());
        assert_eq!(st.dir_scan_pending(), 0);
        assert!(
            st.toast
                .as_ref()
                .is_some_and(|t| t.is_error() && t.text.contains("不完整"))
        );

        // 枚举不完整（retain_all_old）：该目录旧项全部保留
        let (gen2, _) = st.begin_reload_directory().expect("刷新可发起");
        deliver_dir_scan_outcome(
            &mut st,
            gen2,
            DirScanMode::RefreshDirectory { dir: dir_a.clone() },
            DirScanOutcome::Ok {
                scan: DirScanSnapshot::from_paths(vec![a_files[0].clone()]),
                retain: Vec::new(),
                retain_all_old: true,
                warning: Some("目录枚举不完整：I/O 错误".into()),
            },
        );
        assert_eq!(st.all_files, a_files);

        // 多路径打开部分失败：有效部分应用，失败路径报告
        st.toast = None;
        st.open_paths(vec![dir_a.join("missing-dir"), b_files[0].clone()]);
        assert!(
            pump_until(&mut st, &ctx, Duration::from_secs(10), |st| {
                st.dir_scan_pending() == 0 && !st.dir_scan.open_inflight()
            })
        );
        assert_eq!(st.files, vec![b_files[0].clone()]);
        assert!(
            st.toast
                .as_ref()
                .is_some_and(|t| t.is_error() && t.text.contains("不完整"))
        );
    }

    #[test]
    fn dir_scan_spawn_failure_releases_busy_and_can_retry() {
        let (_t, dir_a, a_files) = make_dir_media("spawn_a", &[("a1.png", 4, 3), ("a2.png", 3, 2)]);
        let ctx = egui::Context::default();
        let mut st = ViewerState::new(test_config());
        st.set_files(a_files.clone(), 0);

        // 刷新：线程创建失败走实际收尾，活动释放并可重试
        st.dir_scan.fail_spawn = true;
        st.reload_directory();
        assert!(st.dir_scan.active_refresh.is_none());
        assert_eq!(st.dir_scan_pending(), 0);
        assert!(
            st.toast
                .as_ref()
                .is_some_and(|t| t.is_error() && t.text.contains("无法创建扫描线程"))
        );
        st.dir_scan.fail_spawn = false;
        st.toast = None;
        st.reload_directory();
        assert!(st.dir_scan.active_refresh.is_some());
        assert!(pump_until(&mut st, &ctx, Duration::from_secs(10), |st| {
            st.dir_scan_pending() == 0 && st.dir_scan.active_refresh.is_none()
        }));
        assert!(
            st.toast
                .as_ref()
                .is_some_and(|t| t.text.contains("列表已刷新"))
        );

        // 打开目录：失败后释放打开忙状态，下一次可成功
        st.dir_scan.fail_spawn = true;
        st.open_target(&dir_a);
        assert!(!st.dir_scan.open_inflight());
        assert_eq!(st.dir_scan_pending(), 0);
        assert!(
            st.toast
                .as_ref()
                .is_some_and(|t| t.is_error() && t.text.contains("无法创建扫描线程"))
        );
        st.dir_scan.fail_spawn = false;
        st.open_target(&dir_a);
        assert!(st.dir_scan.open_inflight());
        assert!(pump_until(&mut st, &ctx, Duration::from_secs(10), |st| {
            st.dir_scan_pending() == 0 && !st.dir_scan.open_inflight()
        }));
        assert_eq!(st.files, a_files);
        assert_eq!(st.current_path(), Some(a_files[0].as_path()));

        // 单图补扫 spawn 失败也不留悬空计数
        st.dir_scan.fail_spawn = true;
        st.open_target(&a_files[1]);
        assert_eq!(st.dir_scan_pending(), 0);
        assert!(st.toast.as_ref().is_some_and(|t| t.is_error()));
        st.dir_scan.fail_spawn = false;
    }

    #[test]
    fn dir_scan_stale_error_does_not_disturb_new_generation() {
        let (_ta, _dir_a, a_files) = make_dir_media("err_a", &[("a1.png", 4, 3)]);
        let (_tb, _dir_b, b_files) = make_dir_media("err_b", &[("b1.png", 5, 4), ("b2.png", 3, 3)]);
        let mut st = ViewerState::new(test_config());
        st.set_files(a_files.clone(), 0);
        let stale_gen = st.dir_scan.scan_gen;
        let stale_dir = a_files[0].parent().unwrap().to_path_buf();

        // 新开 B：旧代次失败晚到不影响新任务
        let gen_b = st.dir_scan.mark_open_started();
        st.toast = None;
        deliver_dir_scan_outcome(
            &mut st,
            stale_gen,
            DirScanMode::RefreshDirectory { dir: stale_dir },
            DirScanOutcome::Err("旧代次访问失败".into()),
        );
        assert_eq!(st.dir_scan.scan_gen, gen_b);
        assert_eq!(st.dir_scan_pending(), 1);
        assert!(st.dir_scan.open_inflight());
        assert!(st.toast.is_none());
        assert_eq!(st.files, a_files);

        // 当前代次失败：释放忙状态并提示，保留旧列表
        deliver_dir_scan_outcome(
            &mut st,
            gen_b,
            DirScanMode::OpenFolder,
            DirScanOutcome::Err("无法读取文件夹".into()),
        );
        assert!(!st.dir_scan.open_inflight());
        assert_eq!(st.dir_scan_pending(), 0);
        assert_eq!(st.files, a_files);
        assert!(
            st.toast
                .as_ref()
                .is_some_and(|t| t.is_error() && t.text.contains("无法打开文件夹"))
        );

        // 旧代次成功晚到也不影响当前列表
        let gen_b2 = st.dir_scan.mark_open_started();
        deliver_dir_scan(
            &mut st,
            gen_b,
            DirScanMode::OpenFolder,
            b_files.clone(),
        );
        assert_eq!(st.dir_scan.scan_gen, gen_b2);
        assert_eq!(st.files, a_files);
        deliver_dir_scan(&mut st, gen_b2, DirScanMode::OpenFolder, b_files.clone());
        assert_eq!(st.files, b_files);
    }

    #[test]
    fn dir_scan_partial_failure_with_empty_result_keeps_warning_toast() {
        let (_ta, dir_a, a_files) = make_dir_media("warn_empty_a", &[("a1.png", 4, 3)]);
        let mut st = ViewerState::new(test_config());
        st.set_files(a_files.clone(), 0);

        // OpenFolder：0 个可用图片 + 部分失败 warning -> 显示不完整错误，不被“空目录”提示覆盖
        let g_open = st.dir_scan.mark_open_started();
        st.toast = None;
        deliver_dir_scan_outcome(
            &mut st,
            g_open,
            DirScanMode::OpenFolder,
            DirScanOutcome::Ok {
                scan: DirScanSnapshot::default(),
                retain: vec![dir_a.join("bad.png")],
                retain_all_old: false,
                warning: Some("1 个条目无法读取（如 bad.png）".into()),
            },
        );
        assert!(!st.dir_scan.open_inflight());
        assert_eq!(st.dir_scan_pending(), 0);
        assert_eq!(st.files, a_files, "打开空有效结果时不应清空旧列表");
        assert_eq!(st.current_path(), Some(a_files[0].as_path()));
        let t = st.toast.as_ref().expect("应有提示");
        assert!(t.is_error() && t.text.contains("不完整") && t.text.contains("bad.png"),
            "部分失败空结果必须保留错误范围提示: {}", t.text);

        // OpenPaths：0 个可用图片 + warning -> 同样保留错误提示
        let g_paths = st.dir_scan.mark_open_paths_started();
        st.toast = None;
        deliver_dir_scan_outcome(
            &mut st,
            g_paths,
            DirScanMode::OpenPaths,
            DirScanOutcome::Ok {
                scan: DirScanSnapshot::default(),
                retain: Vec::new(),
                retain_all_old: true,
                warning: Some("D:\\missing：目录不可读".into()),
            },
        );
        assert!(!st.dir_scan.open_inflight());
        assert_eq!(st.dir_scan_pending(), 0);
        assert_eq!(st.files, a_files);
        let t2 = st.toast.as_ref().expect("应有提示");
        assert!(t2.is_error() && t2.text.contains("目录不可读"), "OpenPaths 空有效结果须保留 warning: {}", t2.text);

        // 对照：真正空目录（无 warning）仍显示“没有支持的图片文件”且非错误样式
        let g_empty = st.dir_scan.mark_open_started();
        deliver_dir_scan_outcome(
            &mut st,
            g_empty,
            DirScanMode::OpenFolder,
            DirScanOutcome::Ok {
                scan: DirScanSnapshot::default(),
                retain: Vec::new(),
                retain_all_old: false,
                warning: None,
            },
        );
        let t3 = st.toast.as_ref().expect("空目录应有提示");
        assert!(!t3.is_error() && t3.text.contains("没有支持的图片文件"));

        // SingleSibling：用户在扫描期间改开别的多文件列表（非 still_waiting），不弹未采用结果的 warning
        st.set_files(a_files.clone(), 0);
        let g_sib = st.dir_scan.scan_gen;
        let sibling_target = dir_a.join("other.png");
        st.dir_scan.mark_sibling_started(&sibling_target);
        st.toast = None;
        deliver_dir_scan_outcome(
            &mut st,
            g_sib,
            DirScanMode::SingleSibling { target: dir_a.join("other.png") },
            DirScanOutcome::Ok {
                scan: DirScanSnapshot::default(),
                retain: Vec::new(),
                retain_all_old: false,
                warning: Some("不应展示的补扫警告".into()),
            },
        );
        assert!(st.toast.is_none(), "未采用的 SingleSibling 结果不应弹提示");
        assert_eq!(st.dir_scan_pending(), 0, "已结算当前代次计数");
        assert_eq!(st.files, a_files);
    }

    #[test]
    fn dir_scan_single_file_open_with_stale_event_real_path_keeps_opened_file() {
        let (_ta, dir_a, a_files) = make_dir_media("real_seq5_a", &[("a1.png", 4, 3)]);
        let (_tb, _dir_b, b_files) = make_dir_media("real_seq5_b", &[("b1.png", 5, 4), ("b2.png", 3, 3)]);
        let target = b_files[1].clone();
        let ctx = egui::Context::default();
        let mut st = ViewerState::new(test_config());
        st.set_files(a_files.clone(), 0);
        let stale_gen = st.dir_scan.scan_gen;

        // 走实际打开单图入口，并同时注入旧代次结果
        st.open_target(&target);
        assert_eq!(st.dir_scan_pending(), 1);
        deliver_dir_scan(
            &mut st,
            stale_gen,
            DirScanMode::RefreshDirectory { dir: dir_a },
            a_files,
        );
        assert_eq!(st.dir_scan_pending(), 1);
        assert_eq!(st.files, vec![target.clone()]);

        assert!(
            pump_until(&mut st, &ctx, Duration::from_secs(20), |st| {
                st.dir_scan_pending() == 0
                    && st.files.len() == 2
                    && st.current_path() == Some(target.as_path())
                    && st.engine.is_key_active(&target, 0)
                    && st.engine.is_ready()
            }),
            "单图打开与同目录补扫未完成"
        );
        assert_eq!(st.current_path(), Some(target.as_path()));
        assert_eq!(view_path(&st), Some(target.as_path()));
    }

}

pub mod shortcuts {
    pub const NEXT_PREV: &str = "→ / ←";
    pub const FILE_NEXT_PREV: &str = "Ctrl+→ / Ctrl+←";
    pub const PAGE_UP_DOWN: &str = "PgUp / PgDn";
    pub const ZOOM_FIT: &str = "F / Ctrl+0";
    pub const ACTUAL_SIZE: &str = "1";
    pub const FULLSCREEN: &str = "F11";
    pub const CLEAN_MODE: &str = "Shift+H";
    pub const ROT_CW_CCW: &str = "R / L";
    pub const EXPORT_JPG: &str = "Ctrl+Shift+S";
    pub const EXPORT_PNG: &str = "Ctrl+S";
    pub const UNDO: &str = "Ctrl+Z";
    pub const REFRESH: &str = "Ctrl+R";
    pub const GOTO_PAGE: &str = "G";
    pub const COPY_PATH: &str = "Ctrl+Shift+C";
}

#[cfg(test)]
pub(crate) use tests::TempDir;

#[cfg(test)]
#[path = "state_refresh_tests.rs"]
mod refresh_tests;

#[cfg(test)]
#[path = "state_perf_tests.rs"]
mod perf_tests;

fn is_paste_temp_path(p: &Path) -> bool {
    crate::platform::is_app_temp_image(p)
}

fn strip_matching_extension(stem: &str, orig_ext: Option<&str>) -> String {
    if let Some(orig_ext) = orig_ext.filter(|e| !e.is_empty())
        && let Some((before, tail)) = stem.rsplit_once('.')
        && !before.is_empty()
        && tail.eq_ignore_ascii_case(orig_ext)
    {
        return before.to_string();
    }
    stem.to_string()
}

fn job_key_matches_path(key: &JobKey, norm_path: &str) -> bool {
    match key {
        JobKey::Thumb { path, .. }
        | JobKey::Full { path, .. }
        | JobKey::FitPrefetch { path, .. } => norm_key(path) == norm_path,
    }
}

fn job_key_path_matches_set(key: &JobKey, set: &HashSet<String>) -> bool {
    match key {
        JobKey::Thumb { path, .. }
        | JobKey::Full { path, .. }
        | JobKey::FitPrefetch { path, .. } => set.contains(&norm_key(path)),
    }
}


fn cleanup_overwrite_backups(dir: &Path, active: &HashSet<String>) {
    let now = std::time::SystemTime::now();
    let mut candidates: Vec<(PathBuf, std::time::SystemTime)> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let p = entry.path();
            if !p.is_file() || !p.file_name().is_some_and(|n| n.to_string_lossy().starts_with("overwrite-")) {
                return None;
            }
            if active.contains(&norm_key(&p)) {
                return None;
            }
            let modified = entry.metadata().ok()?.modified().ok()?;
            Some((p, modified))
        })
        .collect();

    let day_secs = Duration::from_secs(24 * 3600);
    let mut retained: Vec<(PathBuf, std::time::SystemTime)> = Vec::with_capacity(candidates.len());
    for (p, mtime) in candidates.drain(..) {
        let expired = now.duration_since(mtime).is_ok_and(|age| age >= day_secs);
        if expired {
            let _ = std::fs::remove_file(&p);
        } else {
            retained.push((p, mtime));
        }
    }

    if retained.len() > 30 {
        retained.sort_by_key(|(_, t)| *t);
        let excess = retained.len() - 30;
        for (old_bak, _) in retained.into_iter().take(excess) {
            if !active.contains(&norm_key(&old_bak)) {
                let _ = std::fs::remove_file(&old_bak);
            }
        }
    }
}

fn create_overwrite_backup(path: &Path, active: &HashSet<String>) -> Result<PathBuf, String> {
    let dir = std::env::temp_dir().join("KakaView.undo");
    std::fs::create_dir_all(&dir).map_err(|e| format!("无法创建备份目录：{e}"))?;
    cleanup_overwrite_backups(&dir, active);
    let ext = path.extension().map(|e| e.to_string_lossy().to_string()).unwrap_or_else(|| "bin".into());
    static BACKUP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let seq = BACKUP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let backup = dir.join(format!("overwrite-{}-{nanos}-{seq}.{ext}", std::process::id()));
    std::fs::copy(path, &backup).map_err(|e| format!("备份原文件失败：{e}"))?;
    Ok(backup)
}


fn next_available_export_path(dir: &Path, stem: &str, ext: &str, source: &Path) -> Option<PathBuf> {
    let src_norm = normalize_path(source);
    let first = dir.join(format!("{stem}_export.{ext}"));
    if normalize_path(&first) != src_norm && !first.exists() {
        return Some(first);
    }
    for i in 1u32..=10_000 {
        let candidate = dir.join(format!("{stem}_export_{i}.{ext}"));
        if normalize_path(&candidate) != src_norm && !candidate.exists() {
            return Some(candidate);
        }
    }
    None
}

fn spawn_paste_temp_cleanup() {
    std::thread::spawn(|| {
        let dir = std::env::temp_dir().join("kakaview-paste");
        let Ok(rd) = std::fs::read_dir(dir) else {
            return;
        };
        let now = std::time::SystemTime::now();
        for entry in rd.flatten() {
            let p = entry.path();
            let is_own_paste = p
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("paste-") && n.ends_with(".png"));
            if !is_own_paste {
                continue;
            }
            if let Ok(meta) = entry.metadata()
                && let Ok(modified) = meta.modified()
                && now.duration_since(modified).is_ok_and(|age| age > Duration::from_secs(24 * 3600))
            {
                let _ = std::fs::remove_file(&p);
            }
        }
    });
}
