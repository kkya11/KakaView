//! 原像素视口引擎：流式/分页底图 + 带出血边的原像素瓦片 + PDF/AI 矢量精确密度重绘。
use std::collections::{HashMap, HashSet, VecDeque};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use eframe::egui::{
    self, Color32, Mesh, Pos2, Rect, TextureFilter, TextureHandle, TextureOptions, Ui, pos2,
};

use crate::color_mgmt;
use crate::decode::{self, FileKind};
use crate::pixel_store::{self, PixelStore, StoreReadResult};
use crate::psd_rows::PsdRowReader;
use crate::region_decoder::RegionDecoder;

pub const TILE_SIZE: u32 = 512;
const TILE_PAD: u32 = 2;
const FIT_EDGE: u32 = 2560;
const PDF_FIT_EDGE: u32 = 1800;
const MAX_QUEUED_JOBS_PER_FRAME: usize = 48;
const MAX_SCHED_QUEUE: usize = 256;
const PREFETCH_RINGS: i32 = 1;
const MAX_TILE_CACHE_BYTES: usize = 192 * 1024 * 1024;
const MAX_UPLOADS_PER_FRAME: usize = 16;
const MAX_UPLOAD_BYTES_PER_FRAME: usize = 24 * 1024 * 1024;
const RASTER_NATIVE_BUCKET: u32 = 1000;
const RASTER_NATIVE_HYSTERESIS: f32 = 0.96;

type SourceKey = (PathBuf, usize);
type FileStamp = crate::worker::FileStamp;

const ERR_CANCELLED: &str = "已取消";

fn is_cancelled_err(msg: &str) -> bool {
    msg.contains("取消") || msg.contains("cancelled")
}


#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct TileKey {
    scale_bucket: u32,
    tx: i32,
    ty: i32,
}

struct TileCacheEntry {
    texture: TextureHandle,
    img_logical_rect: [f32; 4],
    core_rect: [f32; 4],
    density: f32,
    byte_len: usize,
    last_used: u64,
}

#[derive(Debug, Clone)]
pub struct InitialFit {
    pub rgba: image::RgbaImage,
    pub fit_scale: f32,
    pub logical_width: u32,
    pub logical_height: u32,
    pub page_count: usize,
}

struct EngineSource {
    key: SourceKey,
    kind: FileKind,
    logical_width: u32,
    logical_height: u32,
    page_count: usize,
    pdf_base_scale: f32,
    is_vector: bool,
    preview_only: bool,
    fit_tex: Option<TextureHandle>,
    fit_scale: f32,
    last_tile_bucket: Option<u32>,
    tiles: HashMap<TileKey, TileCacheEntry>,
    lru: VecDeque<TileKey>,
    tile_bytes: usize,
    tick: u64,
    pending: HashSet<TileKey>,
    failures: HashMap<TileKey, u8>,
    retry_after: HashMap<TileKey, Instant>,
    store: Option<Arc<PixelStore>>,
    store_started: bool,
    file_stamp: Option<FileStamp>,
    last_stamp_check: Instant,
}

pub enum EngineEvent {
    BaseReady {
        generation: u64,
        key: SourceKey,
        color_image: egui::ColorImage,
        fit_scale: f32,
        logical_size: (u32, u32),
        page_count: usize,
        is_vector: bool,
        preview_only: bool,
        pdf_base_scale: f32,
    },
    BaseFailed {
        generation: u64,
        key: SourceKey,
        message: String,
    },
}

struct TileJob {
    key: SourceKey,
    kind: FileKind,
    id: TileKey,
    padded_logical_rect: [u32; 4],
    exact_logical_rect: [f32; 4],
    /// 核心精确逻辑矩形（矢量使用精确 texel 网格 / tile_scale）
    core_rect: [f32; 4],
    /// 0 = 视口中心可见瓦片，1 = 视口边缘可见瓦片，2 = 预读瓦片
    kind_rank: u8,
    priority_score: f32,
    submit_seq: u64,
    scale: f32,
    is_vector: bool,
    pdf_base_scale: f32,
    generation: u64,
    paged: Option<Arc<PixelStore>>,
    cancel: Arc<AtomicBool>,
}

impl Clone for TileJob {
    fn clone(&self) -> Self {
        Self {
            key: self.key.clone(),
            kind: self.kind,
            id: self.id.clone(),
            padded_logical_rect: self.padded_logical_rect,
            exact_logical_rect: self.exact_logical_rect,
            core_rect: self.core_rect,
            kind_rank: self.kind_rank,
            priority_score: self.priority_score,
            submit_seq: self.submit_seq,
            scale: self.scale,
            is_vector: self.is_vector,
            pdf_base_scale: self.pdf_base_scale,
            generation: self.generation,
            paged: self.paged.clone(),
            cancel: Arc::new(AtomicBool::new(false)),
        }
    }
}

struct TileResult {
    job_id: TileKey,
    core_rect: [f32; 4],
    img_logical_rect: [f32; 4],
    density: f32,
    color_image: Option<egui::ColorImage>,
    byte_len: usize,
    err: Option<String>,
    generation: u64,
    source_key: SourceKey,
}

struct InflightEntry {
    generation: u64,
    cancel: Arc<AtomicBool>,
    source_key: SourceKey,
}

struct SchedState {
    jobs: VecDeque<TileJob>,
    inflight: HashMap<TileKey, InflightEntry>,
}

impl SchedState {
    fn new() -> Self {
        Self {
            jobs: VecDeque::new(),
            inflight: HashMap::new(),
        }
    }

    fn next_job(&mut self) -> Option<TileJob> {
        let best_idx = self
            .jobs
            .iter()
            .enumerate()
            .min_by(|(_, a), (_, b)| job_cmp(a, b))
            .map(|(i, _)| i)?;
        let job = self.jobs.remove(best_idx)?;
        self.inflight.insert(
            job.id.clone(),
            InflightEntry {
                generation: job.generation,
                cancel: Arc::clone(&job.cancel),
                source_key: job.key.clone(),
            },
        );
        Some(job)
    }

    /// 移除不在 `wanted_now` 中的未开始任务，取消不再需要的在飞任务，并限制队列长度。
    /// 返回所有从队列移除的 TileKey（供调用方清理 `pending`）。
    fn reconcile(
        &mut self,
        wanted_now: &HashSet<TileKey>,
        generation: u64,
        max_queue: usize,
    ) -> Vec<TileKey> {
        let mut dropped = Vec::new();
        self.jobs.retain(|j| {
            if j.generation != generation || !wanted_now.contains(&j.id) {
                dropped.push(j.id.clone());
                false
            } else {
                true
            }
        });
        for (id, inf) in &self.inflight {
            if inf.generation == generation && !wanted_now.contains(id) {
                inf.cancel.store(true, Ordering::Relaxed);
            }
        }
        if self.jobs.len() > max_queue {
            let slice = self.jobs.make_contiguous();
            slice.sort_by(job_cmp);
            let start = max_queue;
            for j in self.jobs.drain(start..) {
                j.cancel.store(true, Ordering::Relaxed);
                dropped.push(j.id);
            }
        }
        dropped
    }

    fn live_keys(&self, source: &SourceKey, generation: u64) -> HashSet<TileKey> {
        let mut out = HashSet::new();
        for j in &self.jobs {
            if j.generation == generation && &j.key == source {
                out.insert(j.id.clone());
            }
        }
        for (id, inf) in &self.inflight {
            if inf.generation == generation && &inf.source_key == source {
                out.insert(id.clone());
            }
        }
        out
    }
}

fn job_cmp(a: &TileJob, b: &TileJob) -> std::cmp::Ordering {
    a.kind_rank
        .cmp(&b.kind_rank)
        .then_with(|| {
            a.priority_score
                .partial_cmp(&b.priority_score)
                .unwrap_or(std::cmp::Ordering::Equal)
        })
        .then_with(|| a.submit_seq.cmp(&b.submit_seq))
}

struct TileScheduler {
    queue: Arc<(Mutex<SchedState>, Condvar)>,
    result_rx: Mutex<mpsc::Receiver<TileResult>>,
    generation: AtomicU64,
    submit_seq: AtomicU64,
    repaint_ctx: Mutex<Option<egui::Context>>,
}

fn global_scheduler() -> &'static TileScheduler {
    static S: std::sync::OnceLock<TileScheduler> = std::sync::OnceLock::new();
    S.get_or_init(TileScheduler::new)
}

impl TileScheduler {
    fn new() -> Self {
        let (tx, rx) = mpsc::channel();
        let sched = Self {
            queue: Arc::new((Mutex::new(SchedState::new()), Condvar::new())),
            result_rx: Mutex::new(rx),
            generation: AtomicU64::new(1),
            submit_seq: AtomicU64::new(1),
            repaint_ctx: Mutex::new(None),
        };
        for idx in 0..4 {
            let q = Arc::clone(&sched.queue);
            let tx_c = tx.clone();
            let _ = thread::Builder::new()
                .name(format!("kakaview-view-tile-{idx}"))
                .spawn(move || tile_worker(&q, &tx_c));
        }
        sched
    }

    fn set_repaint_context(&self, ctx: &egui::Context) {
        if let Ok(mut slot) = self.repaint_ctx.lock() {
            *slot = Some(ctx.clone());
        }
    }

    fn request_repaint(&self) {
        crate::window_shell::wake_repaint();
        if let Ok(slot) = self.repaint_ctx.lock() {
            if let Some(ctx) = slot.as_ref() {
                ctx.request_repaint();
            }
        }
    }

    fn reset_generation(&self, generation: u64) {
        self.generation.store(generation, Ordering::Release);
        let (lock, cvar) = &*self.queue;
        let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
        for j in &st.jobs {
            j.cancel.store(true, Ordering::Relaxed);
        }
        for (_, inf) in &st.inflight {
            inf.cancel.store(true, Ordering::Relaxed);
        }
        st.jobs.clear();
        cvar.notify_all();
    }

    fn submit(&self, mut jobs: Vec<TileJob>, source: &SourceKey, generation: u64) -> Vec<TileKey> {
        if jobs.is_empty() {
            return Vec::new();
        }
        if generation != self.generation.load(Ordering::Acquire) {
            return jobs.into_iter().map(|j| j.id).collect();
        }
        for j in &mut jobs {
            j.submit_seq = self.submit_seq.fetch_add(1, Ordering::Relaxed);
            j.generation = generation;
        }
        let (lock, cvar) = &*self.queue;
        let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
        st.jobs.retain(|j| {
            if j.generation != generation || &j.key != source {
                j.cancel.store(true, Ordering::Relaxed);
                false
            } else {
                true
            }
        });
        let mut seen: HashSet<TileKey> = st.jobs.iter().map(|j| j.id.clone()).collect();
        for mut job in jobs {
            if job.generation != generation || &job.key != source {
                continue;
            }
            if seen.contains(&job.id) {
                continue;
            }
            let already_running = st
                .inflight
                .get(&job.id)
                .is_some_and(|inf| inf.generation >= generation);
            if already_running {
                continue;
            }
            seen.insert(job.id.clone());
            job.cancel = Arc::new(AtomicBool::new(false));
            st.jobs.push_back(job);
        }
        let mut dropped_only = Vec::new();
        if st.jobs.len() > MAX_SCHED_QUEUE {
            let slice = st.jobs.make_contiguous();
            slice.sort_by(job_cmp);
            for j in st.jobs.drain(MAX_SCHED_QUEUE..) {
                j.cancel.store(true, Ordering::Relaxed);
                dropped_only.push(j.id);
            }
        }
        cvar.notify_all();
        dropped_only
    }

    fn reconcile(
        &self,
        source: &SourceKey,
        generation: u64,
        wanted_now: &HashSet<TileKey>,
    ) -> Vec<TileKey> {
        let (lock, cvar) = &*self.queue;
        let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
        let mut out = st.reconcile(wanted_now, generation, MAX_SCHED_QUEUE);
        for j in &st.jobs {
            if &j.key != source {
                j.cancel.store(true, Ordering::Relaxed);
            }
        }
        for j in &st.jobs {
            if &j.key == source && !wanted_now.contains(&j.id) && !out.contains(&j.id) {
                out.push(j.id.clone());
            }
        }
        cvar.notify_all();
        out
    }

    fn live_keys(&self, source: &SourceKey, generation: u64) -> HashSet<TileKey> {
        let (lock, _) = &*self.queue;
        let st = lock.lock().unwrap_or_else(|e| e.into_inner());
        st.live_keys(source, generation)
    }

    fn drain_results(&self) -> Vec<TileResult> {
        let rx = self.result_rx.lock().unwrap_or_else(|e| e.into_inner());
        let mut out = Vec::new();
        while let Ok(r) = rx.try_recv() {
            out.push(r);
        }
        out
    }

    fn release_result(&self, id: &TileKey, generation: u64) {
        let (lock, _) = &*self.queue;
        let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
        if st
            .inflight
            .get(id)
            .is_some_and(|inf| inf.generation == generation)
        {
            st.inflight.remove(id);
        }
    }
}

type SharedPdfEntry = (PathBuf, u32, usize, Option<FileStamp>, u64, RegionDecoder);

static SHARED_PDF_DEC: std::sync::OnceLock<Mutex<Option<SharedPdfEntry>>> = std::sync::OnceLock::new();

fn shared_pdf_dec() -> &'static Mutex<Option<SharedPdfEntry>> {
    SHARED_PDF_DEC.get_or_init(|| Mutex::new(None))
}

thread_local! {
    static REGION_CACHE: std::cell::RefCell<HashMap<(PathBuf, usize, u32), (RegionDecoder, u64)>> =
        std::cell::RefCell::new(HashMap::new());
    static PSD_CACHE: std::cell::RefCell<HashMap<(PathBuf, i128, u64), (PsdRowReader, u64)>> =
        std::cell::RefCell::new(HashMap::new());

    static REQUEST_TICK: std::cell::Cell<u64> = const { std::cell::Cell::new(1) };
}

fn next_request_tick() -> u64 {
    REQUEST_TICK.with(|c| {
        let v = c.get().wrapping_add(1);
        c.set(v);
        v
    })
}

pub(crate) fn release_shared_pdf_decoder() {
    let Some(_pg) = crate::decode::lock_pdfium_try() else {
        return;
    };
    if let Ok(mut slot) = shared_pdf_dec().try_lock() {
        *slot = None;
    }
}

/// 后台线程专用：可靠等待 PDFium 锁与共享解码器槽锁，确保释放旧密码/旧文件打开的共享 PDF 实例。
pub(crate) fn release_shared_pdf_decoder_blocking() {
    let _pg = crate::decode::lock_pdfium();
    let mut slot = shared_pdf_dec().lock().unwrap_or_else(|e| e.into_inner());
    *slot = None;
}

fn worker_purge_signal() -> &'static (Mutex<(u64, Vec<PathBuf>)>, std::sync::Condvar) {
    static SIG: std::sync::OnceLock<(Mutex<(u64, Vec<PathBuf>)>, std::sync::Condvar)> =
        std::sync::OnceLock::new();
    SIG.get_or_init(|| (Mutex::new((0, Vec::new())), std::sync::Condvar::new()))
}

fn purge_thread_local_caches_for_path(path: &Path) {
    REGION_CACHE.with(|cell| cell.borrow_mut().retain(|(p, _, _), _| p != path));
    PSD_CACHE.with(|cell| cell.borrow_mut().retain(|(p, _, _), _| p != path));
}

fn apply_worker_purge_updates() {
    thread_local! {
        static LAST_EPOCH: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    }
    if let Ok(sig) = worker_purge_signal().0.lock() {
        if sig.0 != LAST_EPOCH.with(|c| c.get()) {
            LAST_EPOCH.with(|c| c.set(sig.0));
            let targets: Vec<PathBuf> = sig.1.clone();
            drop(sig);
            for t in &targets {
                purge_thread_local_caches_for_path(t);
            }
        }
    }
}

fn release_worker_caches_for_path(path: &Path) {
    if let Ok(mut sig) = worker_purge_signal().0.lock() {
        sig.0 = sig.0.wrapping_add(1);
        if !sig.1.iter().any(|p| p == path) {
            sig.1.push(path.to_path_buf());
            if sig.1.len() > 256 {
                sig.1.remove(0);
            }
        }
    }
    worker_purge_signal().1.notify_all();
    purge_thread_local_caches_for_path(path);
}

fn with_shared_pdf_decoder<T>(
    path: &Path,
    page: usize,
    pdf_base_scale: f32,
    is_cancelled: impl Fn() -> bool,
    f: impl FnOnce(&mut RegionDecoder) -> Result<T, String>,
) -> Result<T, String> {
    if is_cancelled() {
        return Err(ERR_CANCELLED.into());
    }
    let bs_key = (pdf_base_scale * 100_000.0).round().max(1.0) as u32;
    let Some(_pg) = crate::decode::lock_pdfium_cancellable(&is_cancelled) else {
        return Err(ERR_CANCELLED.into());
    };
    if is_cancelled() {
        return Err(ERR_CANCELLED.into());
    }
    let stamp = file_stamp(path);
    let pw_epoch = decode::pdf_password_epoch();
    let mut slot = shared_pdf_dec().lock().unwrap_or_else(|e| e.into_inner());
    let need_open = match slot.as_ref() {
        Some((p, bs, _, file_st, pw_ep, _)) => {
            p != path || *bs != bs_key || *file_st != stamp || *pw_ep != pw_epoch
        }
        None => true,
    };
    if need_open {
        let pw = decode::get_pdf_password(path);
        *slot = None;
        if is_cancelled() {
            return Err(ERR_CANCELLED.into());
        }
        let dec = RegionDecoder::open(path, page, pdf_base_scale, pw.as_deref())?;
        *slot = Some((path.to_path_buf(), bs_key, page, stamp, pw_epoch, dec));
    } else if let Some((_, _, cur_pg, _, _, dec)) = slot.as_mut()
        && *cur_pg != page
    {
        if let Err(e) = dec.switch_page(page) {
            // 切换页失败（例如文件被外部覆盖导致页数变化）时淘汰缓存，下次重新打开而不是永久卡死在旧 decoder 上。
            *slot = None;
            return Err(e);
        }
        *cur_pg = page;
    }
    if is_cancelled() {
        return Err(ERR_CANCELLED.into());
    }
    let entry = slot.as_mut().ok_or("PDF 解码器未初始化")?;
    f(&mut entry.5)
}

fn with_region_decoder<T>(
    path: &Path,
    page: usize,
    pdf_base_scale: f32,
    cancel: &dyn Fn() -> bool,
    f: impl FnOnce(&mut RegionDecoder) -> Result<T, String>,
) -> Result<T, String> {
    let kind = decode::detect_kind(path);
    if matches!(kind, FileKind::Pdf | FileKind::AiPdf) {
        return with_shared_pdf_decoder(path, page, pdf_base_scale, cancel, f);
    }
    if cancel() {
        return Err(ERR_CANCELLED.into());
    }

    apply_worker_purge_updates();
    let bs_key = (pdf_base_scale * 100_000.0).round().max(1.0) as u32;
    let ckey = (path.to_path_buf(), page, bs_key);
    let tick = next_request_tick();
    REGION_CACHE.with(|cell| {
        let mut map = cell.borrow_mut();
        if let Some((_dec, last)) = map.get_mut(&ckey) {
            *last = tick;
        } else {
            if map.len() >= 2 {
                if let Some(oldest_k) = map
                    .iter()
                    .min_by_key(|(_, (_, t))| *t)
                    .map(|(k, _)| k.clone())
                {
                    map.remove(&oldest_k);
                }
            }
            let pw = decode::get_pdf_password(path);
            let dec = RegionDecoder::open(path, page, pdf_base_scale, pw.as_deref())?;
            map.insert(ckey.clone(), (dec, tick));
        }
        let entry = map.get_mut(&ckey).ok_or("区域解码器缓存异常")?;
        entry.1 = tick;
        f(&mut entry.0)
    })
}

fn apply_icc_if_needed(img: &mut image::RgbaImage, icc: Option<&[u8]>, cmyk_handled: bool) {
    if cmyk_handled {
        return;
    }
    if let Some(profile) = icc {
        if !profile.is_empty() {
            color_mgmt::rgb_profile_to_srgba(img.as_mut(), profile);
        }
    }
}

fn with_psd_reader<T>(
    path: &Path,
    stamp: FileStamp,
    f: impl FnOnce(&mut PsdRowReader) -> Result<T, String>,
) -> Result<T, String> {
    PSD_CACHE.with(|cell| {
        let mut map = cell.borrow_mut();
        let tick = next_request_tick();
        let key = (path.to_path_buf(), stamp.0, stamp.1);
        if map.contains_key(&key) {
            if let Some(entry) = map.get_mut(&key) {
                entry.1 = tick;
            }
        } else {
            map.retain(|(p, m, l), _| p != path || (*m == stamp.0 && *l == stamp.1));
            if map.len() >= 2 {
                if let Some(oldest_k) = map
                    .iter()
                    .min_by_key(|(_, (_, t))| *t)
                    .map(|(k, _)| k.clone())
                {
                    map.remove(&oldest_k);
                }
            }
            let r = PsdRowReader::open(path)?;
            map.insert(key.clone(), (r, tick));
        }
        let entry = map.get_mut(&key).ok_or("PSD 行解码器缓存异常")?;
        entry.1 = tick;
        f(&mut entry.0)
    })
}

fn file_stamp(path: &Path) -> Option<FileStamp> {
    crate::worker::file_stamp(path)
}
fn decode_tile_job(
    job: &TileJob,
    cancel: &dyn Fn() -> bool,
) -> Result<(image::RgbaImage, [f32; 4], f32), String> {
    let [px, py, pw, ph] = job.padded_logical_rect;
    let path = &job.key.0;
    let page = job.key.1;

    if cancel() {
        return Err(ERR_CANCELLED.into());
    }

    if job.is_vector {
        return with_region_decoder(path, page, job.pdf_base_scale, cancel, |dec| {
            let (mut img, lr) = dec.decode_region_exact_cancellable(job.exact_logical_rect, job.scale, cancel)?;
            if cancel() {
                return Err(ERR_CANCELLED.into());
            }
            apply_icc_if_needed(
                &mut img,
                dec.icc_profile.as_deref(),
                dec.cmyk_handled_by_wic,
            );
            let d = if lr[2] > 0.0 {
                img.width() as f32 / lr[2]
            } else {
                job.scale
            };
            Ok((img, lr, d))
        });
    }

    if let Some(store) = job.paged.as_ref().filter(|s| s.is_complete() && !s.is_failed() && !s.is_cancelled()) {
        let mut raw = vec![0u8; (pw as usize) * (ph as usize) * 4];
        match store.read_region([px, py, pw, ph], &mut raw) {
            StoreReadResult::Ready => {
                store.touch();
                let mut img = image::RgbaImage::from_raw(pw, ph, raw).ok_or("原像素仓库缓冲无效")?;
                apply_icc_if_needed(&mut img, store.icc.as_deref(), false);
                let out = resize_if_needed(img, job.scale, 1.0);
                return Ok((out, [px as f32, py as f32, pw as f32, ph as f32], job.scale));
            }
            StoreReadResult::Cancelled if cancel() => return Err(ERR_CANCELLED.into()),
            StoreReadResult::Cancelled | StoreReadResult::Pending | StoreReadResult::Failed => {}
        }
    }

    if job.kind == FileKind::Psd {
        let stamp = file_stamp(path).unwrap_or((0, 0));
        return with_psd_reader(path, stamp, |reader| {
            if !reader.has_real_merged_data() {
                return Err("PSD 未保存兼容性合成图".into());
            }
            decode_psd_rows_region(reader, [px, py, pw, ph], job.scale, cancel)
        });
    }

    with_region_decoder(path, page, job.pdf_base_scale, cancel, |dec| {
        let res = dec.decode_region_cancellable([px, py, pw, ph], job.scale, cancel);
        let mut img = res?;
        if cancel() {
            return Err(ERR_CANCELLED.into());
        }
        apply_icc_if_needed(
            &mut img,
            dec.icc_profile.as_deref(),
            dec.cmyk_handled_by_wic,
        );
        let density = img.width() as f32 / pw.max(1) as f32;
        Ok((img, [px as f32, py as f32, pw as f32, ph as f32], density))
    })
}

fn decode_psd_rows_region(
    reader: &mut PsdRowReader,
    rect: [u32; 4],
    scale: f32,
    cancel: &dyn Fn() -> bool,
) -> Result<(image::RgbaImage, [f32; 4], f32), String> {
    let [lx, ly, lw, lh] = rect;
    let img = if reader.color_mode == 4 {
        reader.decode_region_cmyk_rgba_cancellable(lx, ly, lw, lh, cancel)?
    } else {
        let mut rgba = reader.decode_region_rgba_cancellable(lx, ly, lw, lh, cancel)?;
        if reader.color_mode == 3 || reader.color_mode == 9 {
            if let Some(icc) = &reader.icc_profile {
                apply_icc_if_needed(&mut rgba, Some(icc), false);
            }
        }
        rgba
    };
    if cancel() {
        return Err(ERR_CANCELLED.into());
    }
    Ok((
        resize_if_needed(img, scale, 1.0),
        [lx as f32, ly as f32, lw as f32, lh as f32],
        scale,
    ))
}

fn resize_if_needed(img: image::RgbaImage, scale: f32, base_density: f32) -> image::RgbaImage {
    if (scale - base_density).abs() < 1e-4 || base_density <= 0.0 {
        return img;
    }
    let ow = ((img.width() as f32) * (scale / base_density))
        .round()
        .max(1.0) as u32;
    let oh = ((img.height() as f32) * (scale / base_density))
        .round()
        .max(1.0) as u32;
    if ow == img.width() && oh == img.height() {
        return img;
    }
    image::imageops::resize(&img, ow, oh, image::imageops::FilterType::Triangle)
}

fn premul_byte(v: u8, a: u8) -> u8 {
    if a == 255 {
        v
    } else if a == 0 {
        0
    } else {
        ((u32::from(v) * u32::from(a) + 127) / 255) as u8
    }
}

fn color_image_from_rgba(img: image::RgbaImage) -> egui::ColorImage {
    let w = img.width() as usize;
    let h = img.height() as usize;
    let n = w.saturating_mul(h);
    let mut pixels = Vec::with_capacity(n);
    for px in img.as_raw().chunks_exact(4) {
        let a = px[3];
        if a == 255 {
            pixels.push(Color32::from_rgba_premultiplied(px[0], px[1], px[2], 255));
        } else if a == 0 {
            pixels.push(Color32::TRANSPARENT);
        } else {
            pixels.push(Color32::from_rgba_premultiplied(
                premul_byte(px[0], a),
                premul_byte(px[1], a),
                premul_byte(px[2], a),
                a,
            ));
        }
    }
    egui::ColorImage {
        size: [w, h],
        source_size: egui::vec2(w as f32, h as f32),
        pixels,
    }
}

fn make_tile_result_err(job: &TileJob, msg: String) -> TileResult {
    TileResult {
        job_id: job.id.clone(),
        core_rect: job.core_rect,
        img_logical_rect: job.exact_logical_rect,
        density: job.scale,
        color_image: None,
        byte_len: 0,
        err: Some(msg),
        generation: job.generation,
        source_key: job.key.clone(),
    }
}

fn tile_worker(queue: &(Mutex<SchedState>, Condvar), tx: &mpsc::Sender<TileResult>) {
    let mut last_seen_gen = 0u64;
    loop {
        let job = {
            let (lock, cvar) = queue;
            let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                apply_worker_purge_updates();
                if let Some(job) = st.next_job() {
                    break job;
                }
                st = match cvar.wait_timeout(st, Duration::from_millis(300)) {
                    Ok((g, _)) => g,
                    Err(p) => p.into_inner().0,
                };
            }
        };

        let cur_gen = global_scheduler().generation.load(Ordering::Acquire);
        if job.generation != last_seen_gen {
            last_seen_gen = job.generation;
            REGION_CACHE.with(|cell| {
                cell.borrow_mut().retain(|(p, _, _), _| p == &job.key.0);
            });
            PSD_CACHE.with(|cell| {
                cell.borrow_mut().retain(|(p, _, _), _| p == &job.key.0);
            });
        }

        let cancel_flag = Arc::clone(&job.cancel);
        let gen_ref: &AtomicU64 = &global_scheduler().generation;
        let cancel = || {
            cancel_flag.load(Ordering::Relaxed) || gen_ref.load(Ordering::Acquire) != job.generation
        };

        let mut res = if job.generation < cur_gen || cancel() {
            Err(ERR_CANCELLED.into())
        } else {
            catch_unwind(AssertUnwindSafe(|| decode_tile_job(&job, &cancel)))
                .unwrap_or_else(|_| Err("瓦片解码异常（panic 已捕获）".into()))
        };
        if let Err(ref e) = res {
            if e.contains("超出逻辑源尺寸") && !cancel() {
                let (lw, lh) = logical_size_of(&job.key.0, job.kind, job.pdf_base_scale, job.key.1);
                let [x, y, w, h] = job.padded_logical_rect;
                if x < lw && y < lh {
                    let cw = w.min(lw - x);
                    let ch = h.min(lh - y);
                    let mut j2 = job.clone();
                    j2.padded_logical_rect = [x, y, cw, ch];
                    j2.exact_logical_rect = [
                        x as f32,
                        y as f32,
                        cw as f32 / job.scale.max(1e-4),
                        ch as f32 / job.scale.max(1e-4),
                    ];
                    res = catch_unwind(AssertUnwindSafe(|| decode_tile_job(&j2, &cancel)))
                        .unwrap_or_else(|_| Err("瓦片解码异常（panic 已捕获）".into()));
                }
            }
        }

        if cancel() && res.is_err() {
            let r = make_tile_result_err(&job, ERR_CANCELLED.into());
            let _ = tx.send(r);
            global_scheduler().request_repaint();
            continue;
        }

        let result = match res {
            Ok((img, lr, d)) => {
                let byte_len = img.as_raw().len();
                let ci = color_image_from_rgba(img);
                TileResult {
                    job_id: job.id.clone(),
                    core_rect: job.core_rect,
                    img_logical_rect: lr,
                    density: d,
                    color_image: Some(ci),
                    byte_len,
                    err: None,
                    generation: job.generation,
                    source_key: job.key.clone(),
                }
            }
            Err(e) => make_tile_result_err(&job, e),
        };
        let _ = tx.send(result);
        global_scheduler().request_repaint();
    }
}

fn logical_size_of(path: &Path, kind: FileKind, pdf_base_scale: f32, page: usize) -> (u32, u32) {
    if kind == FileKind::Psd {
        if let Some(d) = crate::psd_preview::dimensions(path) {
            return d;
        }
    }
    if matches!(kind, FileKind::Pdf | FileKind::AiPdf) {
        // UI 线程不在此处 load_pdf_from_file：只查缓存，未命中先用 1x1 占位，
        // 后台 BaseReady 到达后立即用真实页尺寸覆盖。
        if let Some((pw, ph)) = cached_pdf_page_pts_any_stamp(path, page) {
            return (
                (pw * pdf_base_scale).round().max(1.0) as u32,
                (ph * pdf_base_scale).round().max(1.0) as u32,
            );
        }
        return (1, 1);
    }
    let probe = pixel_store::file_probe(path);
    if probe.stamp.is_some() {
        return probe.oriented_dims();
    }
    (1920, 1080)
}

struct PdfPageCacheEntry {
    stamp: Option<FileStamp>,
    value: (f32, f32, usize),
}

fn pdf_page_info_cache() -> &'static Mutex<HashMap<(PathBuf, usize), PdfPageCacheEntry>> {
    static C: std::sync::OnceLock<Mutex<HashMap<(PathBuf, usize), PdfPageCacheEntry>>> =
        std::sync::OnceLock::new();
    C.get_or_init(|| Mutex::new(HashMap::new()))
}

pub fn pdf_page_pts(path: &Path) -> Option<(f32, f32)> {
    pdf_page_pts_for_page(path, 0)
}

pub fn pdf_page_pts_for_page(path: &Path, page: usize) -> Option<(f32, f32)> {
    pdf_page_info(path, page, false, &|| false).map(|(w, h, _)| (w, h))
}

/// 在后台线程使用：锁忙时按 `is_cancelled` 可取消地短暂等待 PDFium 锁，拿到真实页尺寸而不是回退伪尺寸。
pub fn pdf_page_pts_cancellable(
    path: &Path,
    page: usize,
    is_cancelled: &dyn Fn() -> bool,
) -> Option<(f32, f32)> {
    pdf_page_info(path, page, true, is_cancelled).map(|(w, h, _)| (w, h))
}

fn cached_pdf_page_pts_any_stamp(path: &Path, page: usize) -> Option<(f32, f32)> {
    let cache = pdf_page_info_cache().lock().ok()?;
    cache.get(&(path.to_path_buf(), page)).map(|v| (v.value.0, v.value.1))
}

fn pdf_page_info(path: &Path, page: usize, wait_lock: bool, is_cancelled: &dyn Fn() -> bool) -> Option<(f32, f32, usize)> {
    let stamp = file_stamp(path);
    if let Ok(cache) = pdf_page_info_cache().lock() {
        if let Some(v) = cache.get(&(path.to_path_buf(), page)) {
            if v.stamp == stamp {
                return Some(v.value);
            }
        }
    }
    let res = (|| -> Option<(f32, f32, usize)> {
        let _guard = if wait_lock {
            crate::decode::lock_pdfium_cancellable(is_cancelled)?
        } else {
            crate::decode::lock_pdfium_try()?
        };
        if is_cancelled() {
            return None;
        }
        let pdfium = crate::decode::pdfium_instance().ok()?;
        let pw_holder = decode::get_pdf_password(path);
        let doc = pdfium.load_pdf_from_file(path, pw_holder.as_deref()).ok()?;
        let pc = (doc.pages().len() as usize).max(1);
        let p = doc.pages().get((page.min(pc - 1)) as u16).ok()?;
        Some((p.width().value, p.height().value, pc))
    })();
    if let Some(v) = res {
        if let Ok(mut cache) = pdf_page_info_cache().lock() {
            if cache.len() >= 128 && !cache.contains_key(&(path.to_path_buf(), page)) {
                if let Some(oldest) = cache.keys().next().cloned() {
                    cache.remove(&oldest);
                }
            }
            cache.insert(
                (path.to_path_buf(), page),
                PdfPageCacheEntry { stamp, value: v },
            );
        }
        return Some(v);
    }
    None
}

/// PDF 逻辑坐标基准：96 DPI（1 pt = 96/72 像素），使 UI 100%（1 逻辑像素 = 1 物理像素）恰好为 96 DPI。
fn default_pdf_base_scale(_path: &Path) -> f32 {
    96.0 / 72.0
}

/// 位图分档：>=0.96 使用原像素 1000 档（tile_scale=1.0）；小于 1 时选择 1/16 步长的降采样密度，
/// 保证纹理像素核心网格始终精确对齐。
fn raster_tile_plan(scale_phys_raw: f32, fit_scale: f32) -> (u32, f32, bool) {
    if scale_phys_raw >= RASTER_NATIVE_HYSTERESIS {
        (RASTER_NATIVE_BUCKET, 1.0, false)
    } else if scale_phys_raw <= fit_scale * 1.05 {
        (RASTER_NATIVE_BUCKET, 1.0, true)
    } else {
        let min_d = (fit_scale * 1.12).max(0.05);
        let s = scale_phys_raw.clamp(min_d.min(0.98), 0.98);
        let q = ((s * 16.0).round() / 16.0).clamp(min_d.min(0.98), 0.98);
        let bucket = (q * 1000.0).round() as u32;
        (bucket.max(1), bucket as f32 / 1000.0, false)
    }
}

/// 矢量档位：向上取整到 1/32 步长，保证 tile_scale >= scale_phys_raw（永不放大模糊）。
fn vector_tile_plan(scale_phys_raw: f32) -> (u32, f32) {
    let s = scale_phys_raw.max(0.05).min(16.0);
    let t = (s * 32.0).ceil() / 32.0;
    let t = (t * 1000.0).round() / 1000.0;
    (((t * 1000.0).round() as u32).max(1), t.max(0.001))
}

pub struct ViewEngine {
    current: Option<EngineSource>,
    pub generation: u64,
    generation_shared: Arc<AtomicU64>,
    events_tx: mpsc::Sender<EngineEvent>,
    events_rx: Mutex<mpsc::Receiver<EngineEvent>>,
    ready_uploads: VecDeque<TileResult>,
    last_poll_frame: Option<u64>,
    last_draw_geom: Option<(f32, f32, f32)>,
    error_message: Option<String>,
}

struct BaseJob {
    path: PathBuf,
    page: usize,
    kind: FileKind,
    pdf_base_scale: f32,
    key: SourceKey,
    gen_id: u64,
    ctx: egui::Context,
    generation_shared: Arc<AtomicU64>,
    events_tx: mpsc::Sender<EngineEvent>,
}

fn base_job_sender() -> &'static mpsc::Sender<BaseJob> {
    static TX: std::sync::OnceLock<mpsc::Sender<BaseJob>> = std::sync::OnceLock::new();
    TX.get_or_init(|| {
        let (tx, rx) = mpsc::channel::<BaseJob>();
        thread::Builder::new()
            .name("kakaview-base-loader".into())
            .spawn(move || {
                // 不合并丢弃队列：各 ViewEngine 拥有独立事件通道，并发测试时其他实例的底图任务也必须处理；
                // 过期任务由 worker 按 generation 立即跳过。
                loop {
                    let Ok(job) = rx.recv() else { break };
                    if job.generation_shared.load(Ordering::Acquire) != job.gen_id {
                        continue;
                    }
                    let cancelled = || job.generation_shared.load(Ordering::Acquire) != job.gen_id;
                    let built = catch_unwind(AssertUnwindSafe(|| {
                        build_background_base(
                            &job.path,
                            job.page,
                            job.kind,
                            job.pdf_base_scale,
                            &cancelled,
                        )
                    }))
                    .unwrap_or_else(|_| Err("底图解码异常（panic 已捕获）".into()));

                    if cancelled() || job.generation_shared.load(Ordering::Acquire) != job.gen_id {
                        continue;
                    }
                    match built {
                        Ok((img, _fit_scale_ignored, pc, lw, lh, is_vector, bs, preview_only)) => {
                            let fit_scale = if img.width() == lw && img.height() == lh {
                                1.0
                            } else {
                                img.width() as f32 / lw.max(1) as f32
                            };
                            let color_image = color_image_from_rgba(img);
                            let _ = job.events_tx.send(EngineEvent::BaseReady {
                                generation: job.gen_id,
                                key: job.key,
                                color_image,
                                fit_scale,
                                logical_size: (lw, lh),
                                page_count: pc,
                                is_vector,
                                preview_only,
                                pdf_base_scale: bs,
                            });
                            job.ctx.request_repaint();
                            crate::window_shell::wake_repaint();
                        }
                        Err(e) => {
                            if !cancelled() && !is_cancelled_err(&e) {
                                let _ = job.events_tx.send(EngineEvent::BaseFailed {
                                    generation: job.gen_id,
                                    key: job.key,
                                    message: e,
                                });
                                job.ctx.request_repaint();
                            crate::window_shell::wake_repaint();
                            }
                        }
                    }
                }
            })
            .ok();
        tx
    })
}

impl Default for ViewEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl ViewEngine {
    pub fn new() -> Self {
        let (events_tx, events_rx) = mpsc::channel();
        Self {
            current: None,
            generation: 1,
            generation_shared: Arc::new(AtomicU64::new(1)),
            events_tx,
            events_rx: Mutex::new(events_rx),
            ready_uploads: VecDeque::new(),
            last_poll_frame: None,
            last_draw_geom: None,
            error_message: None,
        }
    }

    pub fn open(
        &mut self,
        ctx: &egui::Context,
        path: &Path,
        page: usize,
        kind: FileKind,
        initial_fit: Option<InitialFit>,
    ) {
        let key = (path.to_path_buf(), page);
        if self.current.as_ref().is_some_and(|s| {
            s.key == key
                && initial_fit.is_none()
                && (s.file_stamp.is_none() || s.file_stamp == file_stamp(path))
        }) {
            return;
        }
        global_scheduler().set_repaint_context(ctx);
        if !matches!(kind, FileKind::Pdf | FileKind::AiPdf) {
            release_shared_pdf_decoder();
        }
        self.generation = self.generation.wrapping_add(1).max(1);
        let gen_id = self.generation;
        self.generation_shared.store(gen_id, Ordering::Release);
        global_scheduler().reset_generation(gen_id);
        self.ready_uploads.clear();
        self.error_message = None;

        let is_vector = matches!(kind, FileKind::Pdf | FileKind::AiPdf);
        let pdf_base_scale = if is_vector {
            default_pdf_base_scale(path)
        } else {
            1.0
        };
        let (lw, lh) = logical_size_of(path, kind, pdf_base_scale, page);
        let stamp = file_stamp(path);

        let mut src = EngineSource {
            key: key.clone(),
            kind,
            logical_width: lw.max(1),
            logical_height: lh.max(1),
            page_count: 0,
            pdf_base_scale,
            is_vector,
            preview_only: false,
            fit_tex: None,
            fit_scale: 0.2,
            last_tile_bucket: None,
            tiles: HashMap::new(),
            lru: VecDeque::new(),
            tile_bytes: 0,
            tick: 1,
            pending: HashSet::new(),
            failures: HashMap::new(),
            retry_after: HashMap::new(),
            store: pixel_store::lookup_complete(path, page, stamp),
            store_started: false,
            file_stamp: stamp,
            last_stamp_check: Instant::now(),
        };
        if let Some(init) = initial_fit {
            if init.logical_width > 0 && init.logical_height > 0 {
                src.logical_width = init.logical_width;
                src.logical_height = init.logical_height;
            }
            let orig_w = init.rgba.width() as usize;
            let ci = fit_color_image_to_max_side(ctx, color_image_from_rgba(init.rgba));
            let fs = if ci.size[0] != orig_w {
                ci.size[0] as f32 / src.logical_width.max(1) as f32
            } else {
                init.fit_scale
            };
            src.fit_tex = Some(load_color_tex(ctx, "eng-fit-init", ci, FIT_TEX_OPTS));
            src.fit_scale = fs.max(1e-4);
        }
        self.current = Some(src);

        self.spawn_base_loader(ctx, path, page, kind, pdf_base_scale, key, gen_id);
    }

    fn spawn_base_loader(
        &self,
        ctx: &egui::Context,
        path: &Path,
        page: usize,
        kind: FileKind,
        pdf_base_scale: f32,
        key: SourceKey,
        gen_id: u64,
    ) {
        let _ = base_job_sender().send(BaseJob {
            path: path.to_path_buf(),
            page,
            kind,
            pdf_base_scale,
            key,
            gen_id,
            ctx: ctx.clone(),
            generation_shared: self.generation_ref(),
            events_tx: self.events_tx.clone(),
        });
    }

    fn generation_ref(&self) -> Arc<AtomicU64> {
        self.generation_shared
            .store(self.generation, Ordering::Release);
        Arc::clone(&self.generation_shared)
    }

    pub fn release_path_caches(&mut self, path: &Path) {

        if let Ok(mut cache) = pdf_page_info_cache().lock() {
            cache.retain(|(p, _), _| p != path);
        }
        pixel_store::release_probe(path);
        release_worker_caches_for_path(path);

        pixel_store::release_path(path);
    }

    pub fn clear(&mut self) {
        self.generation = self.generation.wrapping_add(1).max(1);
        self.generation_shared
            .store(self.generation, Ordering::Release);
        global_scheduler().reset_generation(self.generation);
        self.current = None;
        self.ready_uploads.clear();
        self.error_message = None;
    }

    pub fn take_error(&mut self) -> Option<String> {
        self.error_message.take()
    }

    pub fn debug_draw_geom(&self) -> Option<(f32, f32, f32)> {
        self.last_draw_geom
    }

    pub fn debug_store_progress(&self) -> (u64, u64, bool) {
        self.current
            .as_ref()
            .and_then(|s| s.store.as_ref())
            .map(|st| (st.decoded_rows(), u64::from(st.height), st.is_failed()))
            .unwrap_or((0, 0, false))
    }

    pub fn debug_tile_counts(&self) -> (usize, usize) {
        self.current
            .as_ref()
            .map(|s| (s.tiles.len(), s.pending.len()))
            .unwrap_or((0, 0))
    }

    pub fn has_pending_tile_work(&self) -> bool {
        if !self.ready_uploads.is_empty() {
            return true;
        }
        self.current
            .as_ref()
            .is_some_and(|s| !s.pending.is_empty() || !s.retry_after.is_empty())
    }

    pub fn has_work_in_progress(&self) -> bool {
        if !self.ready_uploads.is_empty() {
            return true;
        }
        if let Some(src) = self.current.as_ref() {
            if !src.pending.is_empty() {
                return true;
            }
            let now = Instant::now();
            // 不删除到期项：未到期继续定时唤醒；刚到期且未提交的给 250ms 窗口让 draw_impl 提交任务，
            // 屏幕外不会被提交的到期项在窗口结束后自动停止唤醒，后续交互仍会立即重试。
            if src.retry_after.iter().any(|(k, &t)| {
                t > now
                    || (!src.pending.contains(k)
                        && now.saturating_duration_since(t) < Duration::from_millis(250))
            }) {
                return true;
            }
        }
        false
    }
    pub fn logical_size(&self) -> Option<(u32, u32)> {
        self.current
            .as_ref()
            .map(|s| (s.logical_width, s.logical_height))
    }

    pub fn current_page_count(&self) -> Option<usize> {
        self.current
            .as_ref()
            .map(|s| s.page_count)
            .filter(|&p| p > 0)
    }

    pub fn is_key_active(&self, path: &Path, page: usize) -> bool {
        self.current
            .as_ref()
            .is_some_and(|s| s.key.0 == path && s.key.1 == page)
    }

    pub fn is_key_active_for_current(&self) -> bool {
        self.current.is_some()
    }

    pub fn current_key(&self) -> Option<(&Path, usize)> {
        self.current.as_ref().map(|s| (s.key.0.as_path(), s.key.1))
    }

    pub fn fit_texture(&self) -> Option<TextureHandle> {
        self.current.as_ref().and_then(|s| s.fit_tex.clone())
    }

    pub fn is_ready_or_active(&self) -> bool {
        self.current.is_some()
    }

    pub fn is_ready(&self) -> bool {
        self.current.as_ref().is_some_and(|s| s.fit_tex.is_some())
    }

    pub fn poll(&mut self, ctx: &egui::Context) -> bool {
        global_scheduler().set_repaint_context(ctx);
        let now_frame = ctx.cumulative_frame_nr();
        let mut changed = false;
        let do_full = self.last_poll_frame != Some(now_frame);
        if do_full {
            self.last_poll_frame = Some(now_frame);
        }

        if let Ok(rx) = self.events_rx.lock() {
            while let Ok(ev) = rx.try_recv() {
                match ev {
                    EngineEvent::BaseReady {
                        generation,
                        key,
                        color_image,
                        fit_scale,
                        logical_size,
                        page_count,
                        is_vector,
                        preview_only,
                        pdf_base_scale,
                    } => {
                        if generation != self.generation {
                            continue;
                        }
                        if let Some(src) = self.current.as_mut() {
                            if src.key != key {
                                continue;
                            }
                            let lw_changed = src.logical_width != logical_size.0
                                || src.logical_height != logical_size.1;
                            src.logical_width = logical_size.0.max(1);
                            src.logical_height = logical_size.1.max(1);
                            src.page_count = page_count;
                            src.is_vector = is_vector;
                            src.preview_only = preview_only;
                            src.pdf_base_scale = pdf_base_scale;
                            let orig_w = color_image.size[0];
                            let ci = fit_color_image_to_max_side(ctx, color_image);
                            let fs = if ci.size[0] != orig_w {
                                ci.size[0] as f32 / src.logical_width.max(1) as f32
                            } else {
                                fit_scale
                            };
                            src.fit_scale = fs.max(1e-4);
                            src.fit_tex =
                                Some(load_color_tex(ctx, "eng-fit", ci, FIT_TEX_OPTS));
                            if lw_changed {
                                src.tiles.clear();
                                src.lru.clear();
                                src.tile_bytes = 0;
                                src.pending.clear();
                                src.failures.clear();
                                src.retry_after.clear();
                            }
                            self.error_message = None;
                            changed = true;
                        }
                    }
                    EngineEvent::BaseFailed {
                        generation,
                        key,
                        message,
                    } => {
                        if generation == self.generation {
                            if let Some(src) = self.current.as_mut() {
                                if src.key == key {
                                    self.error_message = Some(message);
                                    changed = true;
                                }
                            }
                        }
                    }
                }
            }
        }

        if !do_full {
            if changed {
                ctx.request_repaint();
            }
            return changed;
        }

        let cur_gen = self.generation;
        let cur_key = self.current.as_ref().map(|s| s.key.clone());
        self.ready_uploads
            .retain(|r| r.generation == cur_gen && cur_key.as_ref() == Some(&r.source_key));

        let mut reconciled_pending = false;
        for res in global_scheduler().drain_results() {
            global_scheduler().release_result(&res.job_id, res.generation);
            if res.generation != self.generation {
                continue;
            }
            let Some(src) = self.current.as_mut() else {
                continue;
            };
            if src.key != res.source_key {
                continue;
            }
            reconciled_pending = true;
            src.pending.remove(&res.job_id);
            src.retry_after.remove(&res.job_id);
            if res.color_image.is_some() {
                self.ready_uploads.push_back(res);
            } else if let Some(err) = res.err {
                if err == ERR_CANCELLED || err.starts_with(ERR_CANCELLED) {
                    continue;
                }
                let fails = src.failures.entry(res.job_id.clone()).or_insert(0);
                *fails = fails.saturating_add(1);
                let backoff_ms = if *fails >= 6 {
                    30_000
                } else {
                    let shift = (*fails).min(5) as u32;
                    60u64.saturating_mul(1u64 << shift).min(3000)
                };
                src.retry_after.insert(
                    res.job_id.clone(),
                    Instant::now() + Duration::from_millis(backoff_ms),
                );
            }
        }

        if let Some(src) = self.current.as_mut() {
            if src.store.as_ref().is_some_and(|s| s.is_cancelled() || s.is_failed()) {
                src.store = None;
                src.store_started = false;
            }
            if reconciled_pending {
                let live = global_scheduler().live_keys(&src.key, self.generation);
                let queued_upload: HashSet<TileKey> = self
                    .ready_uploads
                    .iter()
                    .map(|r| r.job_id.clone())
                    .collect();
                src.pending
                    .retain(|k| live.contains(k) || queued_upload.contains(k));
                let cutoff = Instant::now()
                    .checked_sub(Duration::from_secs(30))
                    .unwrap_or_else(Instant::now);
                src.retry_after.retain(|_, t| *t > cutoff);
                src.failures.retain(|k, _| {
                    src.retry_after.contains_key(k)
                        || src.pending.contains(k)
                        || src.tiles.contains_key(k)
                        || live.contains(k)
                });
            }

            if src.last_stamp_check.elapsed() >= Duration::from_millis(500) {
                src.last_stamp_check = Instant::now();
                let now_stamp = file_stamp(&src.key.0);
                if now_stamp.is_some() && now_stamp != src.file_stamp {
                    src.file_stamp = now_stamp;
                    let k = src.key.clone();
                    let kind = src.kind;
                    release_worker_caches_for_path(&k.0);
                    pixel_store::release_path(&k.0);
                    self.current = None;
                    self.open(ctx, &k.0, k.1, kind, None);
                    return true;
                }
            }
        }

        if self.current.is_some() && !self.ready_uploads.is_empty() {
            let mut budget_bytes = 0usize;
            let mut budget_count = 0usize;
            while let Some(res) = self.ready_uploads.pop_front() {
                if budget_count >= MAX_UPLOADS_PER_FRAME
                    || (budget_count > 0
                        && budget_bytes + res.byte_len > MAX_UPLOAD_BYTES_PER_FRAME)
                {
                    self.ready_uploads.push_front(res);
                    break;
                }
                budget_count += 1;
                budget_bytes += res.byte_len;
                let (Some(ci), Some(src)) = (res.color_image, self.current.as_mut()) else {
                    continue;
                };
                if src.key != res.source_key {
                    continue;
                }
                let tex = load_color_tex(ctx, "eng-tile", ci, FIT_TEX_OPTS);
                let bytes = (tex.size()[0] * tex.size()[1] * 4) as usize;
                insert_tile_entry(
                    src,
                    res.job_id,
                    tex,
                    res.img_logical_rect,
                    res.core_rect,
                    res.density,
                    bytes,
                );
                changed = true;
            }
        }

        if changed || !self.ready_uploads.is_empty() {
            global_scheduler().request_repaint();
        }
        changed
    }
}

pub(crate) const FIT_TEX_OPTS: TextureOptions = TextureOptions {
    magnification: TextureFilter::Linear,
    minification: TextureFilter::Linear,
    wrap_mode: eframe::egui::TextureWrapMode::ClampToEdge,
    mipmap_mode: Some(TextureFilter::Linear),
};

impl ViewEngine {
    #[allow(clippy::too_many_arguments)]
    pub fn draw(
        &mut self,
        ui: &mut Ui,
        clip: Rect,
        fallback_base_tex: &TextureHandle,
        center: Pos2,
        screen_scale: f32,
        angle_rad: f32,
        flip_h: bool,
        flip_v: bool,
        checker: bool,
    ) -> bool {
        let ctx = ui.ctx().clone();
        let result = self.draw_impl(
            ui,
            clip,
            fallback_base_tex,
            center,
            screen_scale,
            angle_rad,
            flip_h,
            flip_v,
            checker,
        );
        if self.has_work_in_progress() {
            ctx.request_repaint_after(Duration::from_millis(16));
        }
        result
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_impl(
        &mut self,
        ui: &mut Ui,
        clip: Rect,
        fallback_base_tex: &TextureHandle,
        center: Pos2,
        screen_scale: f32,
        angle_rad: f32,
        flip_h: bool,
        flip_v: bool,
        checker: bool,
    ) -> bool {
        let ppp = ui.ctx().pixels_per_point().max(0.25);
        let Some(src) = self.current.as_mut() else {
            return false;
        };
        let (lw, lh) = (src.logical_width as f32, src.logical_height as f32);
        if lw < 1.0 || lh < 1.0 {
            return false;
        }

        let axis_aligned = angle_rad.abs() < 1e-4;
        let ortho_trig = orthogonal_cos_sin(angle_rad);
        let is_orthogonal = ortho_trig.is_some();
        let scale_phys_raw = (screen_scale * ppp).max(1e-4);
        let is_near_int_scale = is_orthogonal
            && scale_phys_raw >= 0.99
            && (scale_phys_raw - scale_phys_raw.round()).abs() < 0.01;
        let snapped_scale_phys = if is_near_int_scale {
            scale_phys_raw.round().max(1.0)
        } else {
            scale_phys_raw
        };
        let scale_logical = snapped_scale_phys / ppp;

        let (sin_raw, cos_raw) = angle_rad.sin_cos();
        let (cos, sin) = ortho_trig.unwrap_or((cos_raw, sin_raw));
        let fh = if flip_h { -1.0 } else { 1.0 };
        let fv = if flip_v { -1.0 } else { 1.0 };

        let local_to_screen_raw = |lx: f32, ly: f32| -> Pos2 {
            let x = (lx - lw * 0.5) * scale_logical * fh;
            let y = (ly - lh * 0.5) * scale_logical * fv;
            pos2(center.x + x * cos - y * sin, center.y + x * sin + y * cos)
        };

        // 只有整数倍原像素瓦片模式才吸附左上角到物理像素（点对点零混色）；
        // 自由缩放/适应窗口使用精确浮点坐标，保证缩放锚点与几何映射严格线性。
        // 90/180/270 度正交旋转同样是横平竖直的整数像素网格，按同一原点做物理像素对齐。
        let snap_origin = is_orthogonal && (is_near_int_scale || src.is_vector);
        let top_left_screen = if snap_origin {
            let raw = local_to_screen_raw(0.0, 0.0);
            pos2((raw.x * ppp).round() / ppp, (raw.y * ppp).round() / ppp)
        } else {
            local_to_screen_raw(0.0, 0.0)
        };
        let raw_origin = local_to_screen_raw(0.0, 0.0);
        let origin_shift = (top_left_screen.x - raw_origin.x, top_left_screen.y - raw_origin.y);

        self.last_draw_geom = Some((top_left_screen.x * ppp, top_left_screen.y * ppp, scale_phys_raw));

        let map_pt = |lx: f32, ly: f32| -> Pos2 {
            if axis_aligned {
                pos2(
                    top_left_screen.x + lx * scale_logical * fh,
                    top_left_screen.y + ly * scale_logical * fv,
                )
            } else if snap_origin {
                let p = local_to_screen_raw(lx, ly);
                pos2(p.x + origin_shift.0, p.y + origin_shift.1)
            } else {
                local_to_screen_raw(lx, ly)
            }
        };

        // 1:1 与整数缩放（及矢量精确密度）下，把瓦片边界吸附到整数物理像素
        let map_pt_snapped = |lx: f32, ly: f32| -> Pos2 {
            if axis_aligned {
                if snap_origin {
                    pos2(
                        ((top_left_screen.x + lx * scale_logical * fh) * ppp).round() / ppp,
                        ((top_left_screen.y + ly * scale_logical * fv) * ppp).round() / ppp,
                    )
                } else {
                    local_to_screen_raw(lx, ly)
                }
            } else if snap_origin {
                let p = local_to_screen_raw(lx, ly);
                pos2(
                    ((p.x + origin_shift.0) * ppp).round() / ppp,
                    ((p.y + origin_shift.1) * ppp).round() / ppp,
                )
            } else {
                local_to_screen_raw(lx, ly)
            }
        };

        let painter = ui.painter_at(clip);
        let _ = (map_pt, checker);

        let draw_quad = |tex: &TextureHandle, lr: [f32; 4], uv: [f32; 4], snap: bool| {
            if lr[2] <= 0.0 || lr[3] <= 0.0 || uv[2] <= uv[0] || uv[3] <= uv[1] {
                return;
            }
            let f = |x: f32, y: f32| -> Pos2 {
                if snap {
                    map_pt_snapped(x, y)
                } else {
                    map_pt(x, y)
                }
            };
            let pts = [
                f(lr[0], lr[1]),
                f(lr[0] + lr[2], lr[1]),
                f(lr[0] + lr[2], lr[1] + lr[3]),
                f(lr[0], lr[1] + lr[3]),
            ];
            let uvs = [
                pos2(uv[0], uv[1]),
                pos2(uv[2], uv[1]),
                pos2(uv[2], uv[3]),
                pos2(uv[0], uv[3]),
            ];
            let mut mesh = Mesh::with_texture(tex.id());
            for i in 0..4 {
                mesh.vertices.push(eframe::egui::epaint::Vertex {
                    pos: pts[i],
                    uv: uvs[i],
                    color: Color32::WHITE,
                });
            }
            mesh.indices.extend_from_slice(&[0, 1, 2, 0, 2, 3]);
            painter.add(egui::Shape::mesh(mesh));
        };

        let screen_to_logical = |sx: f32, sy: f32| -> (f32, f32) {
            let dx = sx - center.x;
            let dy = sy - center.y;
            let rx = dx * cos + dy * sin;
            let ry = -dx * sin + dy * cos;
            (
                rx / (scale_logical * fh) + lw * 0.5,
                ry / (scale_logical * fv) + lh * 0.5,
            )
        };
        let mut min_x = f32::INFINITY;
        let mut min_y = f32::INFINITY;
        let mut max_x = f32::NEG_INFINITY;
        let mut max_y = f32::NEG_INFINITY;
        for (cx, cy) in [
            (clip.min.x, clip.min.y),
            (clip.max.x, clip.min.y),
            (clip.max.x, clip.max.y),
            (clip.min.x, clip.max.y),
        ] {
            let (sx, sy) = screen_to_logical(cx, cy);
            min_x = min_x.min(sx);
            max_x = max_x.max(sx);
            min_y = min_y.min(sy);
            max_y = max_y.max(sy);
        }
        let visible = [
            min_x.clamp(0.0, lw),
            min_y.clamp(0.0, lh),
            max_x.clamp(0.0, lw),
            max_y.clamp(0.0, lh),
        ];
        src.tick = src.tick.wrapping_add(1);

        let base_tex = src.fit_tex.as_ref().unwrap_or(fallback_base_tex).clone();
        let fit_uv_sub = |x0: f32, y0: f32, x1: f32, y1: f32| -> [f32; 4] {
            [
                (x0 / lw).clamp(0.0, 1.0),
                (y0 / lh).clamp(0.0, 1.0),
                (x1 / lw).clamp(0.0, 1.0),
                (y1 / lh).clamp(0.0, 1.0),
            ]
        };

        let (bucket, tile_scale, skip_tiles) = if src.preview_only {
            (0, 1.0, true)
        } else if src.is_vector {
            let (b, t) = vector_tile_plan(scale_phys_raw);
            (b, t, false)
        } else {
            let prev_active = src
                .last_tile_bucket
                .is_some_and(|b| b != RASTER_NATIVE_BUCKET);
            let want_tiles = if prev_active {
                scale_phys_raw > src.fit_scale * 1.0
            } else {
                scale_phys_raw > src.fit_scale * 1.05
            };
            if !want_tiles {
                src.last_tile_bucket = Some(RASTER_NATIVE_BUCKET);
                (RASTER_NATIVE_BUCKET, 1.0, true)
            } else {
                let (b, t, _) = raster_tile_plan(snapped_scale_phys, src.fit_scale);
                src.last_tile_bucket = Some(b);
                (b, t, false)
            }
        };

        if skip_tiles {
            if !src.is_vector {
                src.store = None;
                src.store_started = false;
            }
            draw_quad(&base_tex, [0.0, 0.0, lw, lh], [0.0, 0.0, 1.0, 1.0], false);
            let dropped = global_scheduler().reconcile(&src.key, self.generation, &HashSet::new());
            for id in dropped {
                src.pending.remove(&id);
            }
            return true;
        }

        if !src.is_vector {
            ensure_lazy_store(src, ui.ctx());
        }

        let total_core_px_w = (lw * tile_scale).ceil().max(1.0) as i32;
        let total_core_px_h = (lh * tile_scale).ceil().max(1.0) as i32;

        let tx_min = ((visible[0] * tile_scale).floor() as i32 / TILE_SIZE as i32).max(0);
        let ty_min = ((visible[1] * tile_scale).floor() as i32 / TILE_SIZE as i32).max(0);
        let tx_max = (((visible[2] - 0.01).max(visible[0]) * tile_scale).floor() as i32
            / TILE_SIZE as i32)
            .max(tx_min);
        let ty_max = (((visible[3] - 0.01).max(visible[1]) * tile_scale).floor() as i32
            / TILE_SIZE as i32)
            .max(ty_min);

        let cell_core = |tx: i32, ty: i32| -> Option<([f32; 4], i32, i32, i32, i32)> {
            let cx0_px = tx * TILE_SIZE as i32;
            let cy0_px = ty * TILE_SIZE as i32;
            let cx1_px = (cx0_px + TILE_SIZE as i32).min(total_core_px_w);
            let cy1_px = (cy0_px + TILE_SIZE as i32).min(total_core_px_h);
            if cx0_px >= total_core_px_w
                || cy0_px >= total_core_px_h
                || cx1_px <= cx0_px
                || cy1_px <= cy0_px
            {
                return None;
            }
            let lr = [
                cx0_px as f32 / tile_scale,
                cy0_px as f32 / tile_scale,
                (cx1_px - cx0_px) as f32 / tile_scale,
                (cy1_px - cy0_px) as f32 / tile_scale,
            ];
            Some((lr, cx0_px, cy0_px, cx1_px, cy1_px))
        };

        // 选择一个最接近当前显示倍率的旧档位作为回退底（最多一个，避免多层叠色）
        let mut best_fallback_bucket: Option<(u32, f32)> = None;
        for (k, e) in &src.tiles {
            if k.scale_bucket == bucket {
                continue;
            }
            let [ex, ey, ew, eh] = e.core_rect;
            if ex + ew <= visible[0]
                || ex >= visible[2]
                || ey + eh <= visible[1]
                || ey >= visible[3]
            {
                continue;
            }
            let dist = (e.density / scale_phys_raw.max(1e-4)).ln().abs();
            if best_fallback_bucket
                .map(|(_, bd)| dist < bd)
                .unwrap_or(true)
            {
                best_fallback_bucket = Some((k.scale_bucket, dist));
            }
        }
        let vcx = (visible[0] + visible[2]) * 0.5;
        let vcy = (visible[1] + visible[3]) * 0.5;
        let mut visible_diag = ((visible[2] - visible[0]).powi(2)
            + (visible[3] - visible[1]).powi(2))
        .sqrt()
        .max(1.0);
        visible_diag *= 0.5;

        let mut jobs = Vec::new();
        let mut wanted_now: HashSet<TileKey> = HashSet::new();
        let now = Instant::now();

        let build_job_for_cell =
            |src: &EngineSource, tx: i32, ty: i32, lr: [f32; 4]| -> Option<TileJob> {
                let key = TileKey {
                    scale_bucket: bucket,
                    tx,
                    ty,
                };
                make_tile_job(src, key, lr, tile_scale, self.generation)
            };

        // 第一遍：标记命中的当前档位瓦片并提交请求（短借用，避免与回退引用冲突）
        let mut drawn_set: HashSet<TileKey> = HashSet::new();
        for ty in ty_min..=ty_max {
            for tx in tx_min..=tx_max {
                let Some((lr, _, _, _, _)) = cell_core(tx, ty) else {
                    continue;
                };
                let x0 = lr[0];
                let y0 = lr[1];
                let key = TileKey {
                    scale_bucket: bucket,
                    tx,
                    ty,
                };
                let mut hit = false;
                if let Some(entry) = src.tiles.get_mut(&key) {
                    let cr = entry.core_rect;
                    if (cr[0] - x0).abs() * tile_scale < 0.05
                        && (cr[1] - y0).abs() * tile_scale < 0.05
                    {
                        entry.last_used = src.tick;
                        hit = true;
                    }
                }
                if hit {
                    touch_lru_key(src, &key);
                    drawn_set.insert(key.clone());
                    wanted_now.insert(key);
                    continue;
                }

                wanted_now.insert(key.clone());
                let tile_ok = src.tiles.get(&key).is_some_and(|e| {
                    if src.is_vector {
                        e.density >= scale_phys_raw * 0.97
                    } else {
                        true
                    }
                });
                let retry_ready = src.retry_after.get(&key).map(|t| now >= *t).unwrap_or(true);
                if !tile_ok && !src.pending.contains(&key) && retry_ready {
                    if let Some(mut job) = build_job_for_cell(src, tx, ty, lr) {
                        let cx = x0 + lr[2] * 0.5;
                        let cy = y0 + lr[3] * 0.5;
                        job.priority_score = ((cx - vcx).powi(2) + (cy - vcy).powi(2)).sqrt();
                        job.kind_rank = if job.priority_score <= visible_diag {
                            0
                        } else {
                            1
                        };
                        jobs.push(job);
                    }
                }
            }
        }

        let mut fb_tiles_vec: Vec<(&TileKey, &TileCacheEntry)> = Vec::new();
        if let Some((fb_bucket, _)) = best_fallback_bucket {
            for (k, e) in &src.tiles {
                if k.scale_bucket == fb_bucket {
                    fb_tiles_vec.push((k, e));
                }
            }
            fb_tiles_vec.sort_by(|(_, a), (_, b)| {
                a.core_rect[1]
                    .partial_cmp(&b.core_rect[1])
                    .unwrap_or(std::cmp::Ordering::Equal)
                    .then_with(|| {
                        a.core_rect[0]
                            .partial_cmp(&b.core_rect[0])
                            .unwrap_or(std::cmp::Ordering::Equal)
                    })
            });
        }

        // 第二遍：绘制当前瓦片或回退/fit_tex 的不相交切分
        let mut touched_fb_keys: Vec<TileKey> = Vec::new();
        for ty in ty_min..=ty_max {
            for tx in tx_min..=tx_max {
                let Some((lr, _, _, _, _)) = cell_core(tx, ty) else {
                    continue;
                };
                let x0 = lr[0];
                let y0 = lr[1];
                let x1 = lr[0] + lr[2];
                let y1 = lr[1] + lr[3];
                let key = TileKey {
                    scale_bucket: bucket,
                    tx,
                    ty,
                };
                if drawn_set.contains(&key) {
                    if let Some(entry) = src.tiles.get(&key) {
                        draw_quad(&entry.texture, lr, core_uv(entry, x0, y0, x1, y1), snap_origin);
                    }
                } else {
                    let cell = [x0, y0, x1, y1];
                    let mut cuts = Vec::new();
                    for (_, fb) in &fb_tiles_vec {
                        let [ex, ey, ew, eh] = fb.core_rect;
                        if ex + ew > x0 && ex < x1 && ey + eh > y0 && ey < y1 {
                            cuts.push([
                                ex.max(x0),
                                ey.max(y0),
                                (ex + ew).min(x1),
                                (ey + eh).min(y1),
                            ]);
                        }
                    }
                    for (fbk, fb) in &fb_tiles_vec {
                        let [ex, ey, ew, eh] = fb.core_rect;
                        if ex + ew > x0 && ex < x1 && ey + eh > y0 && ey < y1 {
                            let vx0 = ex.max(x0);
                            let vy0 = ey.max(y0);
                            let vx1 = (ex + ew).min(x1);
                            let vy1 = (ey + eh).min(y1);
                            if vx1 > vx0 && vy1 > vy0 {
                                draw_quad(
                                    &fb.texture,
                                    [vx0, vy0, vx1 - vx0, vy1 - vy0],
                                    core_uv(fb, vx0, vy0, vx1, vy1),
                                    snap_origin,
                                );
                            }
                            touched_fb_keys.push((*fbk).clone());
                        }
                    }
                    for ur in subtract_rects(cell, &cuts) {
                        let (ux0, uy0, ux1, uy1) = (ur[0], ur[1], ur[2], ur[3]);
                        draw_quad(
                            &base_tex,
                            [ux0, uy0, ux1 - ux0, uy1 - uy0],
                            fit_uv_sub(ux0, uy0, ux1, uy1),
                            axis_aligned,
                        );
                    }
                }
            }
        }

        // 预读环
        let outer_min_x = (tx_min - PREFETCH_RINGS).max(0);
        let outer_min_y = (ty_min - PREFETCH_RINGS).max(0);
        for ty in outer_min_y..=(ty_max + PREFETCH_RINGS) {
            for tx in outer_min_x..=(tx_max + PREFETCH_RINGS) {
                if tx >= tx_min && tx <= tx_max && ty >= ty_min && ty <= ty_max {
                    continue;
                }
                let Some((lr, _, _, _, _)) = cell_core(tx, ty) else {
                    continue;
                };
                let key = TileKey {
                    scale_bucket: bucket,
                    tx,
                    ty,
                };
                wanted_now.insert(key.clone());
                if src.tiles.contains_key(&key) || src.pending.contains(&key) {
                    continue;
                }
                if !src.retry_after.get(&key).map(|t| now >= *t).unwrap_or(true) {
                    continue;
                }
                if jobs.len() < MAX_QUEUED_JOBS_PER_FRAME * 2 {
                    if let Some(mut job) = build_job_for_cell(src, tx, ty, lr) {
                        let cx = lr[0] + lr[2] * 0.5;
                        let cy = lr[1] + lr[3] * 0.5;
                        job.kind_rank = 2;
                        job.priority_score = ((cx - vcx).powi(2) + (cy - vcy).powi(2)).sqrt();
                        jobs.push(job);
                    }
                }
            }
        }

        for k in touched_fb_keys {
            if let Some(m) = src.tiles.get_mut(&k) {
                m.last_used = src.tick;
            }
            touch_lru_key(src, &k);
        }

        let dropped = global_scheduler().reconcile(&src.key, self.generation, &wanted_now);
        for id in dropped {
            src.pending.remove(&id);
        }

        jobs.sort_by(|a, b| {
            a.kind_rank.cmp(&b.kind_rank).then_with(|| {
                a.priority_score
                    .partial_cmp(&b.priority_score)
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
        });
        if jobs.len() > MAX_QUEUED_JOBS_PER_FRAME {
            jobs.truncate(MAX_QUEUED_JOBS_PER_FRAME);
        }

        for j in &jobs {
            src.pending.insert(j.id.clone());
            src.retry_after.remove(&j.id);
        }
        for id in global_scheduler().submit(jobs, &src.key, self.generation) {
            src.pending.remove(&id);
        }

        true
    }
}

/// 从 `cell = [x0, y0, x1, y1]` 中减去所有 `cuts` 矩形，返回互不重叠的剩余子矩形集合。
fn subtract_rects(cell: [f32; 4], cuts: &[[f32; 4]]) -> Vec<[f32; 4]> {
    let mut parts = vec![cell];
    for c in cuts {
        let mut next = Vec::new();
        for p in parts {
            let [px0, py0, px1, py1] = p;
            let ix0 = px0.max(c[0]);
            let iy0 = py0.max(c[1]);
            let ix1 = px1.min(c[2]);
            let iy1 = py1.min(c[3]);
            if ix1 <= ix0 || iy1 <= iy0 {
                next.push(p);
                continue;
            }
            if py0 < iy0 {
                next.push([px0, py0, px1, iy0]);
            }
            if iy1 < py1 {
                next.push([px0, iy1, px1, py1]);
            }
            if px0 < ix0 {
                next.push([px0, iy0, ix0, iy1]);
            }
            if ix1 < px1 {
                next.push([ix1, iy0, px1, iy1]);
            }
        }
        parts = next;
        if parts.is_empty() {
            break;
        }
    }
    parts
        .into_iter()
        .filter(|r| r[2] - r[0] > 1e-4 && r[3] - r[1] > 1e-4)
        .collect()
}

fn touch_lru_key(src: &mut EngineSource, key: &TileKey) {
    if let Some(pos) = src.lru.iter().position(|k| k == key) {
        if let Some(existing) = src.lru.remove(pos) {
            src.lru.push_back(existing);
        }
    } else if src.tiles.contains_key(key) {
        src.lru.push_back(key.clone());
    }
}

fn insert_tile_entry(
    src: &mut EngineSource,
    key: TileKey,
    texture: TextureHandle,
    img_logical_rect: [f32; 4],
    core_rect: [f32; 4],
    density: f32,
    byte_len: usize,
) {
    let prev = src
        .tiles
        .insert(
            key.clone(),
            TileCacheEntry {
                texture,
                img_logical_rect,
                core_rect,
                density,
                byte_len,
                last_used: src.tick,
            },
        )
        .map(|old| old.byte_len)
        .unwrap_or(0);
    src.tile_bytes = src.tile_bytes.saturating_sub(prev).saturating_add(byte_len);
    src.failures.remove(&key);
    src.retry_after.remove(&key);
    touch_lru_key(src, &key);
    prune_lru(src);
}

fn ensure_lazy_store(src: &mut EngineSource, ctx: &egui::Context) {
    if let Some(s) = src.store.as_ref() {
        if s.is_cancelled() || s.is_failed() {
            src.store = None;
            src.store_started = false;
        } else if src.store_started || s.is_complete() {
            return;
        }
    } else if src.store_started {
        return;
    }
    if src.logical_width == 0 || src.logical_height == 0 {
        return;
    }
    let probe = pixel_store::file_probe(&src.key.0);
    if !probe.supports_store_ext || probe.is_cmyk {
        return;
    }
    src.store_started = true;
    let ctx_bg = ctx.clone();
    let on_wake = Arc::new(move || {
        crate::window_shell::wake_repaint();
        ctx_bg.request_repaint();
    });
    src.store = pixel_store::get_or_start_with_probe(
        &src.key.0,
        src.key.1,
        src.kind,
        src.logical_width,
        src.logical_height,
        on_wake,
        probe,
    );
}
fn make_tile_job(
    src: &EngineSource,
    key: TileKey,
    core: [f32; 4],
    tile_scale: f32,
    generation: u64,
) -> Option<TileJob> {
    let lw = src.logical_width as f32;
    let lh = src.logical_height as f32;
    if core[2] <= 0.0 || core[3] <= 0.0 || tile_scale <= 0.0 {
        return None;
    }
    if src.is_vector {
        // core 由精确整数纹理像素 / tile_scale 得出，因此 px0 = (core[0]*tile_scale).round() 精确回到整数纹理像素
        let pad_px = 2.0f32;
        let core_px_x0 = (core[0] * tile_scale).round();
        let core_px_y0 = (core[1] * tile_scale).round();
        let core_px_x1 = ((core[0] + core[2]) * tile_scale).round();
        let core_px_y1 = ((core[1] + core[3]) * tile_scale).round();
        let px0 = (core_px_x0 - pad_px).max(0.0);
        let py0 = (core_px_y0 - pad_px).max(0.0);
        let max_tex_w = (lw * tile_scale).ceil();
        let max_tex_h = (lh * tile_scale).ceil();
        let px1 = (core_px_x1 + pad_px).min(max_tex_w).max(px0 + 1.0);
        let py1 = (core_px_y1 + pad_px).min(max_tex_h).max(py0 + 1.0);
        let exact_lr = [
            px0 / tile_scale,
            py0 / tile_scale,
            (px1 - px0) / tile_scale,
            (py1 - py0) / tile_scale,
        ];
        return Some(TileJob {
            key: src.key.clone(),
            kind: src.kind,
            id: key,
            padded_logical_rect: [
                px0.max(0.0) as u32,
                py0.max(0.0) as u32,
                (px1 - px0).max(1.0) as u32,
                (py1 - py0).max(1.0) as u32,
            ],
            exact_logical_rect: exact_lr,
            core_rect: core,
            kind_rank: 0,
            priority_score: 0.0,
            submit_seq: 0,
            scale: tile_scale,
            is_vector: true,
            pdf_base_scale: src.pdf_base_scale,
            generation,
            paged: src.store.clone(),
            cancel: Arc::new(AtomicBool::new(false)),
        });
    }

    // 位图：core 逻辑边界按精确纹理网格（core_px / tile_scale）换算源像素出血矩形
    let core_x0_l = ((core[0] * tile_scale).round() / tile_scale).max(0.0);
    let core_y0_l = ((core[1] * tile_scale).round() / tile_scale).max(0.0);
    let core_x1_l = (((core[0] + core[2]) * tile_scale).round() / tile_scale).min(lw);
    let core_y1_l = (((core[1] + core[3]) * tile_scale).round() / tile_scale).min(lh);

    // 以 1/tile_scale 为粒度向外扩 2 个纹理像素出血边，保证 resize 后 UV 对齐整数纹理像素
    let step = 1.0 / tile_scale;
    let pad_l = (TILE_PAD as f32) * step;
    let x0_l = (core_x0_l - pad_l).max(0.0);
    let y0_l = (core_y0_l - pad_l).max(0.0);
    let x1_l = (core_x1_l + pad_l).min(lw);
    let y1_l = (core_y1_l + pad_l).min(lh);

    // 使用整数源像素裁剪区（decode_region 输入是整数 u32 逻辑像素），再按实际输出纹理尺寸对齐 UV
    let px0 = x0_l.floor() as u32;
    let py0 = y0_l.floor() as u32;
    let px1 = x1_l.ceil().min(lw) as u32;
    let py1 = y1_l.ceil().min(lh) as u32;
    let pw = px1.saturating_sub(px0).max(1);
    let ph = py1.saturating_sub(py0).max(1);

    // 期望输出尺寸对应的精确逻辑宽度，避免密度轻微偏差导致相邻瓦片核心错位
    let out_w_tex = (pw as f32 * tile_scale).round().max(1.0);
    let out_h_tex = (ph as f32 * tile_scale).round().max(1.0);
    let lr = [
        px0 as f32,
        py0 as f32,
        out_w_tex / tile_scale,
        out_h_tex / tile_scale,
    ];
    Some(TileJob {
        key: src.key.clone(),
        kind: src.kind,
        id: key,
        padded_logical_rect: [px0, py0, pw, ph],
        exact_logical_rect: lr,
        core_rect: core,
        kind_rank: 0,
        priority_score: 0.0,
        submit_seq: 0,
        scale: tile_scale,
        is_vector: false,
        pdf_base_scale: src.pdf_base_scale,
        generation,
        paged: src.store.as_ref().filter(|s| s.is_complete()).map(Arc::clone),
        cancel: Arc::new(AtomicBool::new(false)),
    })
}

/// 角度接近 90 度的整数倍（误差 < 1e-4 个四分之一圈，约 0.0057 度）时返回精确的 (cos, sin)。
fn orthogonal_cos_sin(angle_rad: f32) -> Option<(f32, f32)> {
    let q = angle_rad / std::f32::consts::FRAC_PI_2;
    if (q - q.round()).abs() >= 1e-4 {
        return None;
    }
    Some(match (q.round() as i32).rem_euclid(4) {
        0 => (1.0, 0.0),
        1 => (0.0, 1.0),
        2 => (-1.0, 0.0),
        _ => (0.0, -1.0),
    })
}

fn core_uv(e: &TileCacheEntry, x0: f32, y0: f32, x1: f32, y1: f32) -> [f32; 4] {
    let [ix, iy, iw, ih] = e.img_logical_rect;
    let iw = iw.max(1e-6);
    let ih = ih.max(1e-6);
    let u0 = (x0 - ix) / iw;
    let u1 = (x1 - ix) / iw;
    let v0 = (y0 - iy) / ih;
    let v1 = (y1 - iy) / ih;
    [
        u0.clamp(0.0, 1.0),
        v0.clamp(0.0, 1.0),
        u1.clamp(0.0, 1.0),
        v1.clamp(0.0, 1.0),
    ]
}

fn prune_lru(src: &mut EngineSource) {
    if src.tile_bytes <= MAX_TILE_CACHE_BYTES {
        return;
    }
    src.lru.retain(|k| src.tiles.contains_key(k));
    let mut ordered: Vec<(u64, TileKey)> = src
        .tiles
        .iter()
        .map(|(k, e)| (e.last_used, k.clone()))
        .collect();
    ordered.sort_by_key(|(t, _)| *t);
    let mut bytes = src.tile_bytes;
    let mut keep = VecDeque::with_capacity(ordered.len());
    for (lu, k) in ordered {
        if bytes > MAX_TILE_CACHE_BYTES && lu < src.tick {
            if let Some(e) = src.tiles.remove(&k) {
                bytes = bytes.saturating_sub(e.byte_len);
            }
        } else {
            keep.push_back(k);
        }
    }
    src.tile_bytes = bytes;
    src.lru = keep;
}

/// 超出 GPU `max_texture_side` 的纹理会让 egui_glow 在帧末上传时直接 assert panic，这里先等比缩小。
pub(crate) fn fit_color_image_to_max_side(
    ctx: &egui::Context,
    ci: egui::ColorImage,
) -> egui::ColorImage {
    let max_side = ctx.input(|i| i.max_texture_side).max(1);
    let [w, h] = ci.size;
    if w <= max_side && h <= max_side {
        return ci;
    }
    let mut raw = Vec::with_capacity(w * h * 4);
    for p in &ci.pixels {
        raw.extend_from_slice(&p.to_array());
    }
    let Some(img) = image::RgbaImage::from_raw(w as u32, h as u32, raw) else {
        return ci;
    };
    let edge = u32::try_from(max_side).unwrap_or(u32::MAX);
    let scale = (edge as f64 / w as f64).min(edge as f64 / h as f64);
    let tw = ((w as f64 * scale).round() as u32).clamp(1, edge);
    let th = ((h as f64 * scale).round() as u32).clamp(1, edge);
    let small = image::imageops::thumbnail(&img, tw, th);
    egui::ColorImage::from_rgba_unmultiplied(
        [small.width() as usize, small.height() as usize],
        small.as_raw(),
    )
}

fn load_color_tex(
    ctx: &egui::Context,
    prefix: &str,
    ci: egui::ColorImage,
    opts: TextureOptions,
) -> TextureHandle {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let ci = fit_color_image_to_max_side(ctx, ci);
    ctx.load_texture(format!("{prefix}-{n}"), ci, opts)
}

fn apply_psd_icc(path: &Path, img: &mut image::RgbaImage) {
    let icc = PsdRowReader::open(path)
        .ok()
        .and_then(|r| r.icc_profile)
        .or_else(|| crate::color_mgmt::path_icc_profile(path));
    if let Some(profile) = icc.as_deref()
        && profile.get(16..20) == Some(b"RGB ")
        && !color_mgmt::is_srgb_profile(profile)
    {
        if !color_mgmt::rgb_profile_to_srgba(img.as_mut(), profile) {
            crate::icc::convert_icc_in_place(path, img);
        }
    }
}

fn psd_embedded_base(path: &Path, is_cancelled: &dyn Fn() -> bool) -> Result<(image::RgbaImage, f32, usize, u32, u32, bool, f32, bool), String> {
    if is_cancelled() {
        return Err(ERR_CANCELLED.into());
    }
    if let Some(d) = crate::psd_preview::embedded_preview(path) {
        let mut img = Arc::unwrap_or_clone(d.rgba);
        apply_psd_icc(path, &mut img);
        let (lw, lh) = crate::psd_preview::dimensions(path).unwrap_or((img.width(), img.height()));
        let lw = lw.max(1);
        let lh = lh.max(1);
        let fs = (img.width() as f32 / lw as f32).min(1.0);
        return Ok((img, fs, 1, lw, lh, false, 1.0, true));
    }
    let d = crate::psd_preview::decode_composite(path, Some(FIT_EDGE))
        .map_err(|_| "PSD 无可用预览（未保存合并图）".to_string())?;
    if is_cancelled() {
        return Err(ERR_CANCELLED.into());
    }
    let mut img = Arc::unwrap_or_clone(d.rgba);
    apply_psd_icc(path, &mut img);
    let (lw, lh) = crate::psd_preview::dimensions(path).unwrap_or((img.width(), img.height()));
    let fs = if img.width() == lw.max(1) && img.height() == lh.max(1) {
        1.0
    } else {
        img.width() as f32 / lw.max(1) as f32
    };
    Ok((img, fs, 1, lw.max(1), lh.max(1), false, 1.0, false))
}

fn build_background_base(
    path: &Path,
    page: usize,
    kind: FileKind,
    pdf_base_scale: f32,
    is_cancelled: &dyn Fn() -> bool,
) -> Result<(image::RgbaImage, f32, usize, u32, u32, bool, f32, bool), String> {
    let is_vector = matches!(kind, FileKind::Pdf | FileKind::AiPdf);
    if kind == FileKind::Psd {
        if let Ok(mut reader) = PsdRowReader::open(path) {
            let (lw, lh) = (reader.width.max(1), reader.height.max(1));
            if is_cancelled() {
                return Err(ERR_CANCELLED.into());
            }
            if reader.has_real_merged_data() {
                let wanted = || !is_cancelled();
                if let Ok(mut fit_img) =
                    reader.decode_fit_rgba(FIT_EDGE.min(lw.max(lh)).max(512), wanted)
                {
                    if reader.color_mode == 3 || reader.color_mode == 9 {
                        if let Some(icc) = &reader.icc_profile {
                            apply_icc_if_needed(&mut fit_img, Some(icc), false);
                        }
                    }
                    if is_cancelled() {
                        return Err(ERR_CANCELLED.into());
                    }
                    let fs = if fit_img.width() == lw && fit_img.height() == lh {
                        1.0
                    } else {
                        fit_img.width() as f32 / lw as f32
                    };
                    return Ok((fit_img, fs, 1, lw, lh, false, 1.0, false));
                }
            }
        }
        return psd_embedded_base(path, is_cancelled);
    }

    if is_cancelled() {
        return Err(ERR_CANCELLED.into());
    }
    if is_vector {
        return with_shared_pdf_decoder(path, page, pdf_base_scale, is_cancelled, |dec| {
            if is_cancelled() {
                return Err(ERR_CANCELLED.into());
            }
            let (lw, lh) = dec.logical_size();
            let (img, _) = dec.decode_fit_pdf_cancellable(PDF_FIT_EDGE, is_cancelled)?;
            if is_cancelled() {
                return Err(ERR_CANCELLED.into());
            }
            let fit_scale = if img.width() == lw && img.height() == lh {
                1.0
            } else {
                img.width() as f32 / lw.max(1) as f32
            };
            Ok((
                img,
                fit_scale,
                dec.page_count(),
                lw,
                lh,
                true,
                pdf_base_scale,
                false,
            ))
        });
    }

    let pw_holder = decode::get_pdf_password(path);
    let mut dec = RegionDecoder::open(path, page, pdf_base_scale, pw_holder.as_deref())?;
    let (lw, lh) = dec.logical_size();
    let long = lw.max(lh).max(1);
    let fit_edge = FIT_EDGE.min(long);
    let (mut img, _) = dec.decode_fit_cancellable(fit_edge, is_cancelled)?;
    if is_cancelled() {
        return Err(ERR_CANCELLED.into());
    }
    apply_icc_if_needed(
        &mut img,
        dec.icc_profile.as_deref(),
        dec.cmyk_handled_by_wic,
    );
    let fit_scale = if img.width() == lw && img.height() == lh {
        1.0
    } else {
        img.width() as f32 / lw.max(1) as f32
    };
    Ok((
        img,
        fit_scale,
        dec.page_count(),
        lw,
        lh,
        is_vector,
        pdf_base_scale,
        false,
    ))
}
/// 邻图预读专用：直接复用正式底图的 `build_background_base` 解码函数，
/// 保证预读首帧与正式底图的解码器、逻辑尺寸基准、边长上限、ICC 与 `fit_scale` 完全一致。
pub(crate) fn decode_initial_fit_prefetch(
    path: &Path,
    page: usize,
    is_cancelled: &dyn Fn() -> bool,
) -> Result<InitialFit, String> {
    let kind = decode::detect_kind(path);
    let pdf_base_scale = default_pdf_base_scale(path);
    let (rgba, fit_scale, page_count, lw, lh, _, _, _) =
        build_background_base(path, page, kind, pdf_base_scale, is_cancelled)?;
    if is_cancelled() {
        return Err(ERR_CANCELLED.into());
    }
    Ok(InitialFit {
        rgba,
        fit_scale,
        logical_width: lw.max(1),
        logical_height: lh.max(1),
        page_count: page_count.max(1),
    })
}

pub fn read_lightweight_meta_cancellable(
    path: &Path,
    page: usize,
    kind: FileKind,
    is_cancelled: &dyn Fn() -> bool,
) -> Result<(crate::decode::FileMeta, usize), String> {
    use crate::decode::FileMeta;
    if is_cancelled() {
        return Err(ERR_CANCELLED.into());
    }
    if kind == FileKind::Psd {
        if let Ok(meta) = crate::psd_rows::read_psd_meta(path) {
            return Ok((meta, 1));
        }
        if let Some((w, h)) = crate::psd_preview::dimensions(path) {
            return Ok((
                FileMeta {
                    width: w,
                    height: h,
                    page_count: 1,
                    ..Default::default()
                },
                1,
            ));
        }
        return Err("PSD 文件头读取失败".into());
    }
    if matches!(kind, FileKind::Pdf | FileKind::AiPdf) {
        let bs = default_pdf_base_scale(path);
        let res = with_shared_pdf_decoder(path, page, bs, is_cancelled, |dec| {
            let (lw, lh) = dec.logical_size();
            let pc = dec.page_count().max(1);
            let pw_pt = (lw as f32 / bs).round();
            let ph_pt = (lh as f32 / bs).round();
            Ok((
                FileMeta {
                    width: lw,
                    height: lh,
                    page_count: pc,
                    color_mode: "矢量 PDF".into(),
                    bit_depth: "矢量".into(),
                    extra: format!(
                        "第 {} / {} 页 · {:.0} × {:.0} pt",
                        page + 1,
                        pc,
                        pw_pt,
                        ph_pt
                    ),
                    ..Default::default()
                },
                pc,
            ))
        });
        return match res {
            Ok(v) => Ok(v),
            Err(e) if is_cancelled() || e.contains("取消") => Err(ERR_CANCELLED.into()),
            Err(e) if decode::is_pdf_password_required_err(&e) => Err(e),
            Err(_) => {
                if let Some((pw, ph)) = pdf_page_pts_cancellable(path, page, is_cancelled) {
                    let lw = (pw * bs).round().max(1.0) as u32;
                    let lh = (ph * bs).round().max(1.0) as u32;
                    return Ok((
                        FileMeta {
                            width: lw,
                            height: lh,
                            page_count: 1,
                            color_mode: "矢量 PDF".into(),
                            bit_depth: "矢量".into(),
                            ..Default::default()
                        },
                        1,
                    ));
                }
                Err("PDF 元信息读取失败".into())
            }
        };
    }
    if kind == FileKind::Tiff {
        if let Ok(dec) = RegionDecoder::open(path, page, 1.0, None) {
            let (lw, lh) = dec.logical_size();
            let pc = dec.page_count().max(1);
            return Ok((
                FileMeta {
                    width: lw,
                    height: lh,
                    page_count: pc,
                    color_mode: "RGB 颜色".into(),
                    bit_depth: "8 位/通道".into(),
                    ..Default::default()
                },
                pc,
            ));
        }
    }
    if kind == FileKind::Raster {
        let probe = pixel_store::file_probe(path);
        if probe.stamp.is_some() {
            let (w, h) = probe.oriented_dims();
            return Ok((
                FileMeta {
                    width: w,
                    height: h,
                    page_count: 1,
                    color_mode: probe.color_mode.clone(),
                    bit_depth: probe.bit_depth.clone(),
                    icc_present: probe.icc.is_some(),
                    channels: 3,
                    ..Default::default()
                },
                1,
            ));
        }
    }
    Err("轻量元信息读取不支持该格式".into())
}


#[cfg(test)]
mod tests {
    use super::*;

    struct TestDirGuard(std::path::PathBuf);
    impl Drop for TestDirGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn raster_lazy_store_starts_only_when_tiles_needed() {
        let dir = std::env::temp_dir().join(format!(
            "kv_lazy_draw_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let _guard = TestDirGuard(dir.clone());
        let path = dir.join("draw_lazy.png");
        image::RgbaImage::from_pixel(400, 300, image::Rgba([10, 20, 30, 255]))
            .save(&path)
            .unwrap();
        crate::pixel_store::release_path(&path);
        let ctx = egui::Context::default();
        let mut engine = ViewEngine::new();
        engine.open(&ctx, &path, 0, FileKind::Raster, None);
        assert!(crate::pixel_store::lookup(&path, 0).is_none());
        let fb = dummy_tex(&ctx);
        let rect = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 600.0));
        let _ = ctx.run_ui(Default::default(), |ui| {
            ui.set_clip_rect(rect);
            engine.draw(ui, rect, &fb, rect.center(), 0.2, 0.0, false, false, false);
        });
        assert!(
            crate::pixel_store::lookup(&path, 0).is_none(),
            "fit-scale draw must not create PixelStore"
        );
        let _ = ctx.run_ui(Default::default(), |ui| {
            ui.set_clip_rect(rect);
            engine.draw(ui, rect, &fb, rect.center(), 1.0, 0.0, false, false, false);
        });
        let store = crate::pixel_store::lookup(&path, 0)
            .expect("1:1 draw must lazily start PixelStore");
        assert_eq!((store.width, store.height), (400, 300));
        if let Some(src) = engine.current.as_mut() {
            src.pending.clear();
            src.retry_after.clear();
        }
        assert!(
            !engine.has_work_in_progress(),
            "background store fill alone must not drive 16ms repaint loop"
        );
        drop(store);
        crate::pixel_store::release_path(&path);
        std::fs::remove_file(&path).ok();
    }

    fn dummy_tex(ctx: &egui::Context) -> TextureHandle {
        ctx.load_texture(
            "test-dummy",
            egui::ColorImage::new([1, 1], vec![Color32::WHITE]),
            TextureOptions::LINEAR,
        )
    }

    #[test]
    fn load_color_tex_clamps_to_gpu_max_texture_side() {
        let ctx = egui::Context::default();
        let _ = ctx.run_ui(
            egui::RawInput {
                max_texture_side: Some(1024),
                ..Default::default()
            },
            |_| {},
        );
        let ci = egui::ColorImage::new([3000, 1500], vec![Color32::WHITE; 3000 * 1500]);
        let tex = load_color_tex(&ctx, "test-max-side", ci, TextureOptions::LINEAR);
        assert_eq!(tex.size(), [1024, 512]);

        let big = egui::ColorImage::new([1200, 2400], vec![Color32::WHITE; 1200 * 2400]);
        let tex2 = crate::state::upload_color_image(&ctx, big, "test-upload-max-side");
        assert_eq!(tex2.size(), [512, 1024]);
    }

    #[test]
    fn prefetch_initial_fit_matches_background_base_fit_scale() {
        let dir = std::env::temp_dir().join(format!(
            "kv-prefetch-fit-match-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("grad.png");
        let img = image::RgbaImage::from_fn(1200, 1800, |x, y| {
            image::Rgba([(x % 256) as u8, (y % 256) as u8, ((x + y) % 256) as u8, 255])
        });
        img.save(&path).unwrap();

        let init = decode_initial_fit_prefetch(&path, 0, &|| false).expect("prefetch fit");
        let (bg_img, bg_scale, _pc, bg_lw, bg_lh, _vec, _bs, _po) =
            build_background_base(&path, 0, FileKind::Raster, 1.0, &|| false).expect("background base");

        assert_eq!((init.logical_width, init.logical_height), (bg_lw, bg_lh));
        assert!((init.fit_scale - bg_scale).abs() < 1e-5, "预取 fit_scale 必须与正式底图一致");
        assert_eq!(init.rgba.dimensions(), bg_img.dimensions(), "预取像素尺寸必须与正式底图一致");

        // Engine open with this initial_fit must carry identical logical size and fit_scale
        // so engine.draw uses the same fit plan from frame 1.
        let ctx = egui::Context::default();
        let mut engine = ViewEngine::new();
        engine.open(&ctx, &path, 0, FileKind::Raster, Some(init.clone()));
        assert!(engine.is_ready());
        assert_eq!(engine.logical_size(), Some((bg_lw, bg_lh)));
        assert!((engine.current.as_ref().unwrap().fit_scale - bg_scale).abs() < 1e-5, "engine_fs={} bg_scale={} init_fs={} ci_w={} bg_w={} lw={}", engine.current.as_ref().unwrap().fit_scale, bg_scale, init.fit_scale, engine.current.as_ref().unwrap().fit_tex.as_ref().unwrap().size()[0], bg_img.width(), bg_lw);

        let _ = std::fs::remove_dir_all(&dir);
    }

    fn make_job(bucket: u32, tx: i32, ty: i32, rank: u8, prio: f32, generation: u64) -> TileJob {
        let id = TileKey {
            scale_bucket: bucket,
            tx,
            ty,
        };
        TileJob {
            key: (PathBuf::from("a.png"), 0),
            kind: FileKind::Raster,
            id,
            padded_logical_rect: [0, 0, 512, 512],
            exact_logical_rect: [0.0, 0.0, 512.0, 512.0],
            core_rect: [0.0, 0.0, 512.0, 512.0],
            kind_rank: rank,
            priority_score: prio,
            submit_seq: 0,
            scale: 1.0,
            is_vector: false,
            pdf_base_scale: 1.0,
            generation,
            paged: None,
            cancel: Arc::new(AtomicBool::new(false)),
        }
    }

    #[test]
    fn scheduler_picks_priority_order_and_reconciles_without_leaking() {
        let mut st = SchedState::new();
        let mut j_far = make_job(1000, 5, 5, 2, 10000.0, 1);
        j_far.submit_seq = 1;
        let mut j_edge = make_job(1000, 3, 0, 1, 5000.0, 1);
        j_edge.submit_seq = 2;
        let mut j_center = make_job(1000, 1, 1, 0, 9000.0, 1);
        j_center.submit_seq = 3;
        st.jobs.push_back(j_far);
        st.jobs.push_back(j_edge);
        st.jobs.push_back(j_center);

        let first = st.next_job().expect("job");
        assert_eq!((first.kind_rank, first.id.tx), (0, 1));

        let mut wanted = HashSet::new();
        wanted.insert(first.id.clone());
        let dropped = st.reconcile(&wanted, 1, 256);
        // edge (rank 1) and prefetch (rank 2) are not wanted -> dropped and cancelled inflight
        assert_eq!(dropped.len(), 2);
        assert_eq!(st.jobs.len(), 0);
        assert!(
            st.inflight[&first.id].cancel.load(Ordering::Relaxed) || wanted.contains(&first.id)
        );

        let mut wanted2 = HashSet::new();
        wanted2.insert(first.id.clone());
        let _ = st.reconcile(&wanted2, 1, 256);
        assert!(st.inflight[&first.id].cancel.load(Ordering::Relaxed) == false);
    }

    #[test]
    fn scheduler_queue_cap_drops_lowest_priority_and_live_keys_match() {
        let mut st = SchedState::new();
        for i in 0..300 {
            let rank = if i < 20 { 0 } else { 2 };
            st.jobs.push_back(make_job(1000, i, 0, rank, i as f32, 1));
        }
        let wanted: HashSet<TileKey> = st.jobs.iter().map(|j| j.id.clone()).collect();
        let dropped = st.reconcile(&wanted, 1, MAX_SCHED_QUEUE);
        assert_eq!(st.jobs.len(), MAX_SCHED_QUEUE);
        assert_eq!(dropped.len(), 300 - MAX_SCHED_QUEUE);
        for id in &dropped {
            assert!(!st.jobs.iter().any(|j| &j.id == id));
        }
        assert_eq!(
            st.jobs.iter().filter(|j| j.kind_rank == 0).count(),
            20,
            "all rank-0 jobs must survive cap"
        );
        // 清理已提交后在飞的键，模拟完成或 panic 后释放 inflight
        while let Some(j) = st.next_job() {
            st.inflight.remove(&j.id);
        }
        assert!(
            st.live_keys(&(PathBuf::from("a.png"), 0), 1)
                .is_empty()
        );
    }

    #[test]
    fn vector_bucket_never_upscales_and_raster_uses_native_at_one() {
        for s in [0.1f32, 0.33, 0.5, 0.7, 1.0, 1.26, 2.0, 3.7, 8.3] {
            let (b, t) = vector_tile_plan(s);
            assert!(t >= s - 1e-4, "vector tile_scale {t} < scale {s}");
            assert!((t - b as f32 / 1000.0).abs() < 1e-4);
        }
        assert_eq!(raster_tile_plan(0.96, 0.5), (1000, 1.0, false));
        assert_eq!(raster_tile_plan(1.0, 0.5), (1000, 1.0, false));
        let (_, t, skip) = raster_tile_plan(0.75, 0.2);
        assert!(!skip);
        assert!((t - 0.75).abs() < 0.2);
    }

    #[test]
    fn core_uv_is_exact_for_integer_texel_edges() {
        let ctx = egui::Context::default();
        let tex = dummy_tex(&ctx);
        for ts in [1.0f32, 1.5f32, 2.0] {
            // 模拟 decode_region_exact 的整数像素网格输出
            let cx0 = 512i32;
            let cy0 = 0i32;
            let out_w = 512i32;
            let pad_px = 2i32;
            let px0 = cx0 - pad_px;
            let lr = [
                px0 as f32 / ts,
                cy0 as f32 / ts,
                (out_w + 2 * pad_px) as f32 / ts,
                (512 + 2 * pad_px) as f32 / ts,
            ];
            let e = TileCacheEntry {
                texture: tex.clone(),
                img_logical_rect: lr,
                core_rect: [cx0 as f32 / ts, 0.0, out_w as f32 / ts, 512.0 / ts],
                density: ts,
                byte_len: 4,
                last_used: 1,
            };
            let x0 = cx0 as f32 / ts;
            let x1 = (cx0 + out_w) as f32 / ts;
            let uv = core_uv(&e, x0, 0.0, x1, 512.0 / ts);
            assert!(
                (uv[0] * lr[2] * ts - pad_px as f32).abs() < 1e-3,
                "u0 edge mismatch: {uv:?}"
            );
            assert!(
                (uv[2] * lr[2] * ts - (out_w + pad_px) as f32).abs() < 1e-3,
                "u1 edge mismatch: {uv:?}"
            );
        }
    }

    #[test]
    fn subtract_rects_partition_is_exact_and_disjoint() {
        let cell = [0.0, 0.0, 100.0, 100.0];
        let cuts = [[10.0, 20.0, 60.0, 80.0], [40.0, 50.0, 90.0, 120.0]];
        let parts = subtract_rects(cell, &cuts);
        let area: f32 = parts.iter().map(|p| (p[2] - p[0]) * (p[3] - p[1])).sum();
        let mut covered = 0.0f32;
        for y in 0..100 {
            for x in 0..100 {
                let fx = x as f32 + 0.5;
                let fy = y as f32 + 0.5;
                let in_cut = cuts
                    .iter()
                    .any(|c| fx >= c[0] && fx < c[2] && fy >= c[1] && fy < c[3]);
                if !in_cut {
                    covered += 1.0;
                }
            }
        }
        assert!((area - covered).abs() < 1e-2, "area {area} != {covered}");
        for i in 0..parts.len() {
            for j in (i + 1)..parts.len() {
                let a = parts[i];
                let b = parts[j];
                let overlap_w = (a[2].min(b[2]) - a[0].max(b[0])).max(0.0);
                let overlap_h = (a[3].min(b[3]) - a[1].max(b[1])).max(0.0);
                assert_eq!(overlap_w * overlap_h, 0.0, "parts overlap: {a:?} {b:?}");
            }
        }
    }

    #[test]
    fn prune_lru_only_evicts_over_budget_and_protects_visible() {
        let ctx = egui::Context::default();
        let make_src = |key: &str| EngineSource {
            key: (PathBuf::from(key), 0),
            kind: FileKind::Raster,
            logical_width: 4096,
            logical_height: 4096,
            page_count: 1,
            pdf_base_scale: 1.0,
            is_vector: false,
            preview_only: false,
            fit_tex: None,
            fit_scale: 1.0,
            last_tile_bucket: None,
            tiles: HashMap::new(),
            lru: VecDeque::new(),
            tile_bytes: 0,
            tick: 1,
            pending: HashSet::new(),
            failures: HashMap::new(),
            retry_after: HashMap::new(),
            store: None,
            store_started: false,
            file_stamp: None,
            last_stamp_check: Instant::now(),
        };
        let tex = load_color_tex(
            &ctx,
            "lru-test",
            egui::ColorImage::from_rgba_unmultiplied([4, 4], &vec![255u8; 64]),
            TextureOptions::LINEAR,
        );
        let mut src = make_src("lru.png");
        let big = MAX_TILE_CACHE_BYTES / 3;
        for i in 0..3 {
            let k = TileKey { scale_bucket: 1000, tx: i, ty: 0 };
            insert_tile_entry(&mut src, k, tex.clone(), [0.0, 0.0, 4.0, 4.0], [0.0, 0.0, 4.0, 4.0], 1.0, big);
            src.tick += 1;
        }
        assert_eq!(src.tiles.len(), 3);
        let visible_key = TileKey { scale_bucket: 1000, tx: 2, ty: 0 };
        src.tiles.get_mut(&visible_key).unwrap().last_used = 100;
        let k = TileKey { scale_bucket: 1000, tx: 3, ty: 0 };
        insert_tile_entry(&mut src, k, tex.clone(), [0.0, 0.0, 4.0, 4.0], [0.0, 0.0, 4.0, 4.0], 1.0, big);
        assert_eq!(src.tiles.len(), 3, "oldest non-visible evicted to fit budget");
        assert!(src.tiles.contains_key(&visible_key));

        let mut fresh = make_src("lru-fresh.png");
        for i in 0..3 {
            let k = TileKey { scale_bucket: 1000, tx: i, ty: 1 };
            insert_tile_entry(&mut fresh, k, tex.clone(), [0.0, 0.0, 4.0, 4.0], [0.0, 0.0, 4.0, 4.0], 1.0, 1024);
        }
        prune_lru(&mut fresh);
        assert_eq!(fresh.tiles.len(), 3);
        assert_eq!(fresh.tile_bytes, 3 * 1024);
    }


    #[test]
    fn premultiplied_conversion_matches_expected_bytes() {
        let img =
            image::RgbaImage::from_raw(2, 1, vec![200, 100, 50, 255, 200, 100, 50, 0]).unwrap();
        let ci = color_image_from_rgba(img);
        assert_eq!(
            ci.pixels[0],
            Color32::from_rgba_premultiplied(200, 100, 50, 255)
        );
        assert_eq!(ci.pixels[1], Color32::TRANSPARENT);
    }

    #[test]
    fn orthogonal_cos_sin_snaps_quarter_turns_exactly() {
        for (deg, expected) in [
            (0.0f32, (1.0, 0.0)),
            (90.0, (0.0, 1.0)),
            (180.0, (-1.0, 0.0)),
            (270.0, (0.0, -1.0)),
            (-90.0, (0.0, -1.0)),
            (-180.0, (-1.0, 0.0)),
            (360.0, (1.0, 0.0)),
            (450.0, (0.0, 1.0)),
            (-450.0, (0.0, -1.0)),
        ] {
            let got = orthogonal_cos_sin(deg.to_radians()).unwrap();
            assert_eq!(got, expected, "deg={deg}");
        }
        assert!(orthogonal_cos_sin(37.0f32.to_radians()).is_none());
        assert!(orthogonal_cos_sin(45.0f32.to_radians()).is_none());
    }

    #[test]
    fn rotated_integer_scale_maps_integer_source_coords_to_integer_phys_px() {
        let ppp = 1.5f32;
        let lw = 2400.0f32;
        let lh = 1800.0f32;
        let scale_phys = 1.0f32;
        let scale_logical = scale_phys / ppp;
        for (angle_deg, cos, sin) in [
            (90.0f32, 0.0f32, 1.0f32),
            (180.0, -1.0, 0.0),
            (270.0, 0.0, -1.0),
            (0.0, 1.0, 0.0),
        ] {
            for (cx, cy) in [(640.33f32, 380.71f32), (513.17, 402.09), (777.5, 299.2)] {
                for (fh, fv) in [(1.0f32, 1.0f32), (-1.0, 1.0), (1.0, -1.0), (-1.0, -1.0)] {
                    let local = |lx: f32, ly: f32| -> (f32, f32) {
                        let x = (lx - lw * 0.5) * scale_logical * fh;
                        let y = (ly - lh * 0.5) * scale_logical * fv;
                        (cx + x * cos - y * sin, cy + x * sin + y * cos)
                    };
                    let (r0x, r0y) = local(0.0, 0.0);
                    let tsx = (r0x * ppp).round() / ppp;
                    let tsy = (r0y * ppp).round() / ppp;
                    let shx = tsx - r0x;
                    let shy = tsy - r0y;
                    let map = |lx: f32, ly: f32| -> (f32, f32) {
                        let (px, py) = local(lx, ly);
                        (
                            ((px + shx) * ppp).round() / ppp,
                            ((py + shy) * ppp).round() / ppp,
                        )
                    };
                    for &(lx, ly) in &[(0.0, 0.0), (123.0, 456.0), (2399.0, 1799.0), (512.0, 512.0)] {
                        let (mx, my) = map(lx, ly);
                        let ipx = mx * ppp;
                        let ipy = my * ppp;
                        assert!(
                            (ipx - ipx.round()).abs() < 1e-3 && (ipy - ipy.round()).abs() < 1e-3,
                            "angle={angle_deg} non-integer phys: ({ipx}, {ipy})"
                        );
                    }
                }
            }
        }
    }
}
