//! 多线程解码池：当前主图优先（最多 1 个 Full 并发），后台最多 3 个缩略图并发。
use std::collections::{HashMap, HashSet, VecDeque};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, OnceLock, mpsc};
use std::thread;
use std::time::Instant;

use eframe::egui;

use crate::decode::{self, DecodedImage};

const MAX_FULL_RUNNING: usize = 1;
const MAX_BG_RUNNING: usize = 3;
const CACHE_WRITE_QUEUE_CAP: usize = 2;
const CACHE_WRITE_WORKERS: usize = 2;
const THUMB_CACHE_WRITE_QUEUE_CAP: usize = 32;
const PANIC_ERROR: &str = "解码器内部异常，已跳过该文件";

type RenderCacheTask = (
    PathBuf,
    usize,
    Arc<image::RgbaImage>,
    decode::FileMeta,
    decode::FileKind,
    FileStamp,
);

struct RenderCacheWriter {
    sender: mpsc::SyncSender<RenderCacheTask>,
}

fn render_cache_writer() -> &'static RenderCacheWriter {
    static WRITER: OnceLock<RenderCacheWriter> = OnceLock::new();
    WRITER.get_or_init(|| {
        let (tx, rx) = mpsc::sync_channel::<RenderCacheTask>(CACHE_WRITE_QUEUE_CAP);
        let rx = Arc::new(Mutex::new(rx));
        for index in 0..CACHE_WRITE_WORKERS {
            let rx_ref = Arc::clone(&rx);
            if let Err(err) = thread::Builder::new()
                .name(format!("kakaview-render-cache-{index}"))
                .spawn(move || {
                    loop {
                        let task = { rx_ref.lock().unwrap().recv() };
                        let Ok((path, page, rgba, meta, kind, stamp)) = task else {
                            break;
                        };
                        if file_stamp(&path) != Some(stamp) {
                            continue;
                        }
                        let item = DecodedImage {
                            rgba,
                            meta,
                            kind,
                            layers: Vec::new(),
                            gif_frames: Vec::new(),
                        };
                        let _ = catch_unwind(AssertUnwindSafe(|| {
                            crate::render_cache::store_for_stamp(&path, page, 3200, &item, stamp);
                        }));
                    }
                })
            {
                eprintln!("无法启动渲染缓存写盘线程: {err}");
            }
        }
        RenderCacheWriter { sender: tx }
    })
}

fn enqueue_render_cache_store(
    path: &Path,
    page: usize,
    decoded: &DecodedImage,
    stamp: Option<FileStamp>,
) {
    if let Some(st) = stamp {
        let _ = render_cache_writer().sender.try_send((
            path.to_path_buf(),
            page,
            Arc::clone(&decoded.rgba),
            decoded.meta.clone(),
            decoded.kind,
            st,
        ));
    }
}

type ThumbCacheTask = (
    PathBuf,
    usize,
    Arc<image::RgbaImage>,
    (u32, u32),
    FileStamp,
);

struct ThumbCacheWriter {
    sender: mpsc::SyncSender<ThumbCacheTask>,
}

fn thumb_cache_writer() -> &'static ThumbCacheWriter {
    static WRITER: OnceLock<ThumbCacheWriter> = OnceLock::new();
    WRITER.get_or_init(|| {
        let (tx, rx) = mpsc::sync_channel::<ThumbCacheTask>(THUMB_CACHE_WRITE_QUEUE_CAP);
        let rx = Arc::new(Mutex::new(rx));
        if let Err(err) = thread::Builder::new()
            .name("kakaview-thumb-cache".into())
            .spawn(move || loop {
                let task = { rx.lock().unwrap().recv() };
                let Ok((path, page, rgba, source_dimensions, stamp)) = task else {
                    break;
                };
                let _ = catch_unwind(AssertUnwindSafe(|| {
                    crate::thumb_cache::store_for_stamp(
                        &path,
                        page,
                        decode::THUMB_EDGE,
                        &rgba,
                        source_dimensions,
                        stamp,
                    );
                }));
            })
        {
            eprintln!("无法启动缩略图缓存写盘线程: {err}");
        }
        ThumbCacheWriter { sender: tx }
    })
}

fn enqueue_thumb_cache_store(
    path: &Path,
    page: usize,
    rgba: &Arc<image::RgbaImage>,
    source_dimensions: (u32, u32),
    stamp: Option<FileStamp>,
) {
    let Some(st) = stamp else { return };
    if source_dimensions.0 == 0 || source_dimensions.1 == 0 {
        return;
    }
    let small = if rgba.width().max(rgba.height()) > decode::THUMB_EDGE {
        Arc::new(image::imageops::thumbnail(
            rgba.as_ref(),
            decode::THUMB_EDGE,
            decode::THUMB_EDGE,
        ))
    } else {
        Arc::clone(rgba)
    };
    let _ = thumb_cache_writer()
        .sender
        .try_send((path.to_path_buf(), page, small, source_dimensions, st));
}

fn is_full_render_cacheable(path: &Path, layer: Option<usize>, pub_layers: Option<&[usize]>) -> bool {
    if layer.is_some() || pub_layers.is_some_and(|indices| !indices.is_empty()) {
        return false;
    }
    let kind = decode::detect_kind(path);
    let pdf_like = matches!(kind, decode::FileKind::Pdf | decode::FileKind::AiPdf);
    if pdf_like {
        if decode::get_pdf_password(path).is_some() {
            return false;
        }
        return true;
    }
    kind == decode::FileKind::Raster
        && std::fs::metadata(path).map(|m| m.len()).unwrap_or(0) >= 4 * 1024 * 1024
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum JobKey {
    Full {
        path: PathBuf,
        page: usize,
        layer: Option<usize>,
        pub_layers: Option<Vec<usize>>,
    },
    Thumb {
        path: PathBuf,
        page: usize,
    },
    LayerThumb {
        path: PathBuf,
        layer: usize,
    },
}

impl JobKey {
    fn is_full(&self) -> bool {
        matches!(self, Self::Full { .. })
    }

    fn normalized(mut self) -> Self {
        if let Self::Full { pub_layers, .. } = &mut self
            && pub_layers.as_ref().is_some_and(|indices| indices.is_empty())
        {
            *pub_layers = None;
        }
        self
    }
}

/// 文件版本属性 `(mtime_ns, len)`。mtime 统一转为相对于 UNIX_EPOCH 的有符号偏移（支持 1970 年前时间），
/// 纳秒时间戳超出 i64 时饱和截断；只有元数据不可读时才返回 `None`（属性未知）。
pub type FileStamp = (i128, u64);

pub fn stamp_from_metadata(md: &std::fs::Metadata) -> Option<FileStamp> {
    let mtime = md.modified().ok()?;
    let ns: i128 = match mtime.duration_since(std::time::UNIX_EPOCH) {
        Ok(d) => i128::try_from(d.as_nanos()).unwrap_or(i128::MAX),
        Err(e) => -i128::try_from(e.duration().as_nanos()).unwrap_or(i128::MAX),
    };
    Some((ns, md.len()))
}

pub fn file_stamp(path: &Path) -> Option<FileStamp> {
    #[cfg(test)]
    crate::state::record_ui_disk_io_for_test();
    let md = std::fs::metadata(path).ok()?;
    stamp_from_metadata(&md)
}

pub struct JobOutput {
    pub key: JobKey,
    pub result: Result<DecodedImage, String>,
    pub provisional: bool,
    /// Prepared off the UI thread so large RGBA buffers do not block egui's frame.
    pub color_image: Option<egui::ColorImage>,
    pub drag_preview: Option<Arc<image::RgbaImage>>,
    pub prefetch: bool,
    /// 解码任务开始时观察到的源文件属性，用于识别文件被替换后才完成的旧解码结果。
    pub source_stamp: Option<FileStamp>,
}

struct Job {
    key: JobKey,
    priority: u8, // 0 = 当前图/当前页，1 = 邻图预取，2-3 = 缩略图
    stamp: u64,
    prefetch: bool,
}

pub struct DecodePool {
    queue: Arc<(Mutex<PoolState>, Condvar)>,
    results_rx: mpsc::Receiver<(u64, JobOutput)>,
    #[cfg(test)]
    test_result_tx: mpsc::Sender<(u64, JobOutput)>,
    #[cfg(test)]
    test_results_rx: mpsc::Receiver<(u64, JobOutput)>,
    stamp_counter: u64,
}

#[derive(Default)]
struct PoolState {
    jobs: VecDeque<Job>,
    // 取消后同一张图可能马上重新入队，用序号隔离旧结果。
    // 已出队的 Thumb 即使被清出队列也保留 stamp，跑完后仍能写缓存并投递。
    pending: HashMap<JobKey, u64>,
    cancelled_stamps: HashSet<u64>,
    full_running: usize,
    bg_running: usize,
    prefetch_running: usize,
    repaint_ctx: Option<egui::Context>,
    stop: bool,
}

impl PoolState {
    fn insert_job(&mut self, job: Job) {
        let pos = self
            .jobs
            .iter()
            .position(|queued| queued.priority > job.priority)
            .unwrap_or(self.jobs.len());
        self.jobs.insert(pos, job);
    }

    fn next_job(&mut self) -> Option<Job> {
        if self.full_running < MAX_FULL_RUNNING {
            let index = self
                .jobs
                .iter()
                .enumerate()
                .filter(|(_, job)| job.key.is_full())
                .min_by_key(|(pos, job)| (job.priority, u8::from(job.prefetch), *pos))
                .map(|(pos, _)| pos);
            if let Some(index) = index {
                self.full_running += 1;
                let job = self.jobs.remove(index).unwrap();
                if job.prefetch {
                    self.prefetch_running += 1;
                }
                return Some(job);
            }
        }
        if self.bg_running >= MAX_BG_RUNNING {
            return None;
        }
        let index = self
            .jobs
            .iter()
            .enumerate()
            .filter(|(_, job)| !job.key.is_full())
            .min_by_key(|(pos, job)| (job.priority, u8::from(job.prefetch), *pos))
            .map(|(pos, _)| pos)?;
        self.bg_running += 1;
        self.jobs.remove(index)
    }

    fn retain_jobs(&mut self, keep: impl Fn(&JobKey) -> bool) {
        self.jobs.retain(|job| {
            if keep(&job.key) {
                return true;
            }
            // 尚未出队的任务不会有 worker 收尾，直接清掉 pending 避免卡住后续 submit。
            if self.pending.get(&job.key) == Some(&job.stamp) {
                self.pending.remove(&job.key);
            }
            false
        });
        // 在飞 Full 移除 pending 允许立即重新 submit，同时记录 stamp 取消旧任务；
        // Thumb 保留 pending 继续跑完写缓存。
        let cancelled_full_keys: Vec<JobKey> = self
            .pending
            .keys()
            .filter(|key| key.is_full() && !keep(key))
            .cloned()
            .collect();
        for key in cancelled_full_keys {
            if let Some(stamp) = self.pending.remove(&key) {
                self.cancelled_stamps.insert(stamp);
            }
        }
    }

    fn prune_queued_thumbs(&mut self, keep: impl Fn(&Path, usize) -> bool) {
        self.jobs.retain(|job| {
            let JobKey::Thumb { path, page } = &job.key else {
                return true;
            };
            if keep(path, *page) {
                return true;
            }
            if self.pending.get(&job.key) == Some(&job.stamp) {
                self.pending.remove(&job.key);
            }
            false
        });
    }

    fn cancel_path_jobs(&mut self, path: &Path) {
        let norm = crate::state::norm_key(path);
        let victims: Vec<JobKey> = self
            .pending
            .keys()
            .filter(|k| match k {
                JobKey::Full { path: p, .. }
                | JobKey::Thumb { path: p, .. }
                | JobKey::LayerThumb { path: p, .. } => crate::state::norm_key(p) == norm,
            })
            .cloned()
            .collect();
        for key in victims {
            if let Some(stamp) = self.pending.remove(&key) {
                self.cancelled_stamps.insert(stamp);
            }
        }
        let pending = &self.pending;
        self.jobs.retain(|job| pending.get(&job.key) == Some(&job.stamp));
    }

    fn is_wanted(&self, key: &JobKey, stamp: u64) -> bool {
        // pending 中的当前 stamp 是唯一权威：只有它仍登记在 pending 里才说明任务未被取代。
        // cancelled_stamps 只作兜底过滤，避免残留取消标记误杀后来重新成为当前任务的工作。
        !self.stop && self.pending.get(key) == Some(&stamp)
    }

    fn has_prefetch(&self) -> bool {
        self.prefetch_running > 0 || self.jobs.iter().any(|job| job.prefetch)
    }

    fn finish_job(&mut self, job: &Job) -> bool {
        if job.key.is_full() {
            self.full_running = self.full_running.saturating_sub(1);
            if job.prefetch {
                self.prefetch_running = self.prefetch_running.saturating_sub(1);
            }
        } else {
            self.bg_running = self.bg_running.saturating_sub(1);
        }
        self.cancelled_stamps.remove(&job.stamp);
        self.pending.get(&job.key) == Some(&job.stamp)
    }
}

fn run_catching_panic(
    f: impl FnOnce() -> Result<DecodedImage, String>,
) -> Result<DecodedImage, String> {
    catch_unwind(AssertUnwindSafe(f)).unwrap_or_else(|_| Err(PANIC_ERROR.to_string()))
}

#[cfg(test)]
fn is_cancelled_err(err: &str) -> bool {
    err.contains("已取消")
}

impl DecodePool {
    pub fn new(worker_count: usize) -> Self {
        let (tx, rx) = mpsc::channel();
        #[cfg(test)]
        let (test_tx, test_rx) = mpsc::channel();
        let queue = Arc::new((Mutex::new(PoolState::default()), Condvar::new()));
        for _ in 0..worker_count.max(1) {
            let queue_ref = Arc::clone(&queue);
            let tx_ref = tx.clone();
            thread::Builder::new()
                .name("yc-decoder".into())
                .spawn(move || decode_loop(&queue_ref, &tx_ref))
                .expect("无法启动图像解码线程");
        }
        Self {
            queue,
            results_rx: rx,
            #[cfg(test)]
            test_result_tx: test_tx,
            #[cfg(test)]
            test_results_rx: test_rx,
            stamp_counter: 0,
        }
    }

    pub fn cancel_path(&self, path: &Path) {
        let mut state = self.queue.0.lock().unwrap_or_else(|err| err.into_inner());
        state.cancel_path_jobs(path);
        drop(state);
        self.queue.1.notify_all();
    }

    pub fn set_repaint_context(&self, ctx: egui::Context) {
        self.queue.0.lock().unwrap().repaint_ctx = Some(ctx.clone());
        // 绑定前可能已有首张解码结果。
        ctx.request_repaint();
    }

    pub fn is_inflight(&self, key: &JobKey) -> bool {
        self.queue
            .0
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .pending
            .contains_key(key)
    }

    pub fn has_pending_full(
        &self,
        path: &Path,
        page: usize,
        layer: Option<usize>,
        pub_layers: Option<&[usize]>,
    ) -> bool {
        let pub_layers = pub_layers
            .filter(|indices| !indices.is_empty())
            .map(<[usize]>::to_vec);
        let key = JobKey::Full {
            path: path.to_path_buf(),
            page,
            layer,
            pub_layers,
        };
        self.is_inflight(&key)
    }

    pub fn submit(&mut self, key: JobKey, priority: u8) {
        self.submit_inner(key, priority, false);
    }

    pub fn submit_prefetch(&mut self, key: JobKey) {
        let (lock, _) = &*self.queue;
        if lock.lock().unwrap().has_prefetch() {
            return;
        }
        self.submit_inner(key, 1, true);
    }

    fn submit_inner(&mut self, key: JobKey, priority: u8, prefetch: bool) {
        let key = key.normalized();
        let (lock, cvar) = &*self.queue;
        let mut state = lock
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        let priority = if key.is_full() { priority } else { priority.max(1) };
        if let Some(&existing_stamp) = state.pending.get(&key) {
            // 缩略图滚到可见区域时，将尚未开始的预读提升到队首一侧。
            if let Some(pos) = state
                .jobs
                .iter()
                .position(|job| job.key == key && priority < job.priority)
            {
                let mut job = state.jobs.remove(pos).unwrap();
                job.priority = priority;
                job.prefetch = false;
                state.insert_job(job);
                cvar.notify_one();
            } else if key.is_full()
                && !prefetch
                && priority == 0
                && state.cancelled_stamps.remove(&existing_stamp)
            {
                // 用户显式请求当前图（非预取）时，若旧的取消标记还残留，立即清除并唤醒 worker。
                cvar.notify_all();
            }
            return;
        }
        self.stamp_counter += 1;
        let stamp = self.stamp_counter;
        state.pending.insert(key.clone(), stamp);
        state.insert_job(Job {
            key,
            priority,
            stamp,
            prefetch,
        });
        cvar.notify_one();
    }

    pub fn drain(&mut self) -> Vec<JobOutput> {
        let mut out = Vec::new();
        let mut state = self.queue.0.lock().unwrap();
        while let Ok((stamp, result)) = self.results_rx.try_recv() {
            if state.pending.get(&result.key) == Some(&stamp) {
                if !result.provisional {
                    state.pending.remove(&result.key);
                }
                out.push(result);
            }
        }
        #[cfg(test)]
        while let Ok((stamp, result)) = self.test_results_rx.try_recv() {
            if state.pending.get(&result.key) == Some(&stamp) {
                if !result.provisional {
                    state.pending.remove(&result.key);
                }
                out.push(result);
            }
        }
        out
    }

    pub fn retain_current_full(&self, current: Option<&JobKey>) {
        self.queue
            .0
            .lock()
            .unwrap()
            .retain_jobs(|key| !key.is_full() || Some(key) == current);
    }

    /// 只清理尚未出队的过期文件缩略图任务；在飞 Thumb 保留 pending 继续跑完。
    pub fn prune_queued_thumbs(&self, keep: impl Fn(&Path, usize) -> bool) {
        self.queue
            .0
            .lock()
            .unwrap()
            .prune_queued_thumbs(keep);
    }

    /// 测试专用：向解码池结果队列投递一个已完成结果（走真实 `drain()` 与 stamp 过滤）。
    #[cfg(test)]
    pub fn deliver_finished_for_test(
        &mut self,
        key: JobKey,
        source_stamp: Option<FileStamp>,
        result: Result<DecodedImage, String>,
    ) {
        self.stamp_counter += 1;
        let stamp = self.stamp_counter;
        let mut state = self.queue.0.lock().unwrap_or_else(|err| err.into_inner());
        state.pending.insert(key.clone(), stamp);
        drop(state);
        let tx = self.test_result_tx.clone();
        tx.send((
            stamp,
            JobOutput {
                key,
                result,
                provisional: false,
                color_image: None,
                drag_preview: None,
                prefetch: false,
                source_stamp,
            },
        ))
        .unwrap();
    }

    pub fn clear_low_queue(&self) {
        self.queue.0.lock().unwrap().retain_jobs(JobKey::is_full);
    }
}

impl Drop for DecodePool {
    fn drop(&mut self) {
        let (lock, cvar) = &*self.queue;
        lock.lock().unwrap().stop = true;
        cvar.notify_all();
    }
}

fn job_path(key: &JobKey) -> &Path {
    match key {
        JobKey::Full { path, .. }
        | JobKey::Thumb { path, .. }
        | JobKey::LayerThumb { path, .. } => path.as_path(),
    }
}

fn decode_loop(queue: &(Mutex<PoolState>, Condvar), tx: &mpsc::Sender<(u64, JobOutput)>) {
    let (lock, cvar) = queue;
    loop {
        let job = {
            let mut state = lock.lock().unwrap();
            loop {
                if state.stop {
                    return;
                }
                if let Some(job) = state.next_job() {
                    break job;
                }
                state = match cvar.wait(state) {
                    Ok(guard) => guard,
                    Err(poisoned) => poisoned.into_inner(),
                };
            }
        };
        let job_source_stamp = file_stamp(job_path(&job.key));
        let is_wanted = || {
            let state = lock.lock().unwrap_or_else(|err| err.into_inner());
            state.is_wanted(&job.key, job.stamp)
        };
        let mut send_preview = |decoded: DecodedImage| {
            if !is_wanted() {
                return false;
            }
            if job.prefetch {
                return true;
            }
            if tx
                .send((
                    job.stamp,
                    JobOutput {
                        key: job.key.clone(),
                        result: Ok(decoded),
                        provisional: true,
                        color_image: None,
                        drag_preview: None,
                        prefetch: job.prefetch,
                        source_stamp: None,
                    },
                ))
                .is_err()
            {
                return false;
            }
            if let Some(ctx) = lock
                .lock()
                .unwrap_or_else(|err| err.into_inner())
                .repaint_ctx
                .clone()
            {
                ctx.request_repaint();
            }
            true
        };
        let mut fresh_full_render = false;
        let decoded = run_catching_panic(|| {
            run_job(
                &job.key,
                &is_wanted,
                &mut send_preview,
                &mut fresh_full_render,
                job.prefetch,
                job_source_stamp,
            )
        });
        let finish_outcome = {
            let mut state = lock.lock().unwrap_or_else(|err| err.into_inner());
            let still_pending = state.finish_job(&job);
            cvar.notify_all();
            if state.stop {
                return;
            }
            if !still_pending {
                None
            } else {
                // pending 与 stamp 一致时一律投递（含「已取消」错误），由 drain() 移除 pending 并交给 UI；
                // 不再静默吞掉取消结果，避免 UI 端 loading 永远无人复位。
                // pending 已被移除或已被新 stamp 取代时（!still_pending）才丢弃旧结果。
                Some(())
            }
        };
        let mut send_failed = false;
        if finish_outcome.is_some() {
            let mut result = decoded;
            if fresh_full_render
                && let JobKey::Full { path, page, .. } = &job.key
                && let Ok(d) = &result
                && matches!(
                    d.kind,
                    decode::FileKind::Raster | decode::FileKind::Pdf | decode::FileKind::AiPdf
                )
            {
                enqueue_render_cache_store(path, *page, d, job_source_stamp);
            }
            let color_image = result.as_ref().ok().map(|decoded| {
                let size = [decoded.rgba.width() as usize, decoded.rgba.height() as usize];
                egui::ColorImage::from_rgba_unmultiplied(size, decoded.rgba.as_raw())
            });
            let drag_preview = if job.key.is_full() && !job.prefetch {
                result
                    .as_ref()
                    .ok()
                    .filter(|decoded| decoded.gif_frames.len() <= 1)
                    .map(|decoded| Arc::new(crate::state::make_drag_preview(&decoded.rgba)))
            } else {
                None
            };
            if !job.prefetch
                && let Ok(decoded) = &mut result
                && decoded.gif_frames.len() <= 1
            {
                decoded.rgba = Arc::new(image::RgbaImage::new(1, 1));
            }
            if tx
                .send((
                    job.stamp,
                    JobOutput {
                        key: job.key.clone(),
                        result,
                        provisional: false,
                        color_image,
                        drag_preview,
                        prefetch: job.prefetch,
                        source_stamp: job_source_stamp,
                    },
                ))
                .is_err()
            {
                send_failed = true;
            }
        }
        if send_failed {
            return;
        }
        if finish_outcome.is_some() {
            let repaint = lock
                .lock()
                .unwrap_or_else(|err| err.into_inner())
                .repaint_ctx
                .clone();
            if let Some(ctx) = repaint {
                ctx.request_repaint();
            }
        }
    }
}

pub(crate) fn decode_wic_thumb(path: &Path, page: usize) -> Result<DecodedImage, String> {
    let kind = decode::detect_kind(path);
    let bs = if matches!(kind, decode::FileKind::Pdf | decode::FileKind::AiPdf) {
        crate::view_engine::pdf_page_pts(path)
            .map(|(w, h)| 2200.0f32 / w.max(h).max(1.0))
            .unwrap_or(1.0)
    } else {
        1.0
    };
    let make = |dec: &mut crate::region_decoder::RegionDecoder| -> Result<DecodedImage, String> {
        let (mut img, _) = dec.decode_fit(decode::THUMB_EDGE)?;
        if !dec.cmyk_handled_by_wic && let Some(icc) = &dec.icc_profile {
            crate::color_mgmt::rgb_profile_to_srgba(&mut img, icc);
        }
        let (lw, lh) = dec.logical_size();
        let meta = decode::FileMeta {
            width: lw,
            height: lh,
            page_count: dec.page_count().max(1),
            ..Default::default()
        };
        Ok(DecodedImage {
            rgba: Arc::new(img),
            meta,
            kind,
            layers: Vec::new(),
            gif_frames: Vec::new(),
        })
    };
    let pw_holder = decode::get_pdf_password(path);
    let mut dec = crate::region_decoder::RegionDecoder::open(path, page, None, bs, pw_holder.as_deref())?;
    make(&mut dec)
}

fn apply_thumb_icc(path: &Path, decoded: &mut DecodedImage) {
    if let Some(icc) = crate::color_mgmt::path_icc_profile(path)
        && let Some(rgba) = Arc::get_mut(&mut decoded.rgba)
    {
        crate::color_mgmt::rgb_profile_to_srgba(rgba, &icc);
    }
}

fn decode_wic_png_full_cancellable(
    path: &Path,
    is_wanted: &dyn Fn() -> bool,
) -> Option<Result<DecodedImage, String>> {
    let mut decoded = crate::fast_preview::png_full_cancellable(path, is_wanted)?;
    if decoded.meta.icc_present && let Some(rgba) = Arc::get_mut(&mut decoded.rgba) {
        crate::icc::convert_icc_in_place(path, rgba);
    }
    Some(Ok(decoded))
}

fn run_job(
    key: &JobKey,
    is_wanted: impl Fn() -> bool,
    mut send_preview: impl FnMut(DecodedImage) -> bool,
    fresh_full_render: &mut bool,
    prefetch: bool,
    source_stamp: Option<FileStamp>,
) -> Result<DecodedImage, String> {
    match key {
        JobKey::Thumb { path, page } => {
            if let Some(cached) = source_stamp.and_then(|st| {
                crate::thumb_cache::load_with_dimensions_for_stamp(path, *page, decode::THUMB_EDGE, st)
            }) {
                let meta = crate::decode::FileMeta {
                    width: cached.source_width,
                    height: cached.source_height,
                    page_count: 1,
                    ..Default::default()
                };
                return Ok(DecodedImage {
                    rgba: Arc::new(cached.image),
                    meta,
                    kind: crate::decode::detect_kind(path),
                    layers: Vec::new(),
                    gif_frames: Vec::new(),
                });
            }
            let kind = decode::detect_kind(path);
            let res = if kind == crate::decode::FileKind::Psd {
                if let Some(mut preview) = crate::psd_preview::embedded_preview(path) {
                    if preview.rgba.width().max(preview.rgba.height()) > decode::THUMB_EDGE {
                        preview.rgba = Arc::new(image::imageops::thumbnail(
                            preview.rgba.as_ref(),
                            decode::THUMB_EDGE,
                            decode::THUMB_EDGE,
                        ));
                    }
                    preview.meta.page_count = 1;
                    Ok(preview)
                } else if let Ok(mut r) = crate::psd_rows::PsdRowReader::open(path) {
                    r.decode_fit_rgba(decode::THUMB_EDGE, &is_wanted)
                        .map(|mut rgba| {
                            if r.color_mode == 3 {
                                if let Some(icc) = &r.icc_profile {
                                    crate::color_mgmt::rgb_profile_to_srgba(rgba.as_mut(), icc);
                                }
                            }
                            let (w, h) = (r.width, r.height);
                            DecodedImage {
                                rgba: Arc::new(rgba),
                                meta: crate::decode::FileMeta {
                                    width: w,
                                    height: h,
                                    page_count: 1,
                                    ..Default::default()
                                },
                                kind: crate::decode::FileKind::Psd,
                                layers: Vec::new(),
                                gif_frames: Vec::new(),
                            }
                        })
                        .or_else(|_| decode::decode_any_cancellable(path, *page, false, None, &is_wanted))
                } else {
                    decode::decode_any_cancellable(path, *page, false, None, &is_wanted)
                }
            } else if kind == crate::decode::FileKind::Raster {
                match crate::fast_preview::jpeg_thumbnail(path)
                    .or_else(|| crate::fast_preview::png_thumbnail(path))
                {
                    Some(d) => Ok(d),
                    None => decode_wic_thumb(path, *page).or_else(|_| {
                        decode::decode_any_cancellable(path, *page, false, None, &is_wanted).map(
                            |mut d| {
                                apply_thumb_icc(path, &mut d);
                                d
                            },
                        )
                    }),
                }
            } else if matches!(kind, crate::decode::FileKind::Pdf | crate::decode::FileKind::AiPdf | crate::decode::FileKind::Tiff) {
                decode_wic_thumb(path, *page)
                    .or_else(|_| decode::decode_any_cancellable(path, *page, false, None, &is_wanted))
            } else {
                decode::decode_any_cancellable(path, *page, false, None, &is_wanted)
            };
            if let Ok(d) = &res {
                enqueue_thumb_cache_store(path, *page, &d.rgba, (d.meta.width, d.meta.height), source_stamp);
            }
            res
        }
        JobKey::Full {
            path,
            page,
            layer,
            pub_layers,
        } => {
            if !is_wanted() {
                return Err("已取消当前图片的解码".into());
            }
            let full_started = Instant::now();
            let started_metadata = std::fs::metadata(path).ok().and_then(|md| {
                let mtime = md.modified().ok()?;
                Some((md.len(), mtime))
            });
            let kind = decode::detect_kind(path);
            let source_size = std::fs::metadata(path)
                .map(|metadata| metadata.len())
                .unwrap_or(0);
            let pdf_like = matches!(
                kind,
                crate::decode::FileKind::Pdf | crate::decode::FileKind::AiPdf
            );
            let is_webp_raster = kind == decode::FileKind::Raster
                && path.extension().is_some_and(|e| e.eq_ignore_ascii_case("webp"));
            let cacheable = is_full_render_cacheable(path, *layer, pub_layers.as_deref())
                && !is_webp_raster;
            if cacheable
                && source_stamp.is_some()
                && file_stamp(path) == source_stamp
                && let Some(st) = source_stamp
                && let Some(cached) = crate::render_cache::load_for_stamp(path, *page, 3200, kind, st)
            {
                crate::perf::mark("full-cache-hit", path, full_started);
                return Ok(cached);
            }
            if !is_wanted() {
                return Err("已取消当前图片的解码".into());
            }
            let res = if let Some(indices) = pub_layers.as_ref().filter(|indices| !indices.is_empty())
                && layer.is_none()
            {
                decode::decode_psd_layers_composite_bounded(path, indices, Some(3200), &is_wanted)
            } else if pdf_like && source_size >= 32 * 1024 * 1024 {
                decode::decode_pdf_progressive(
                    path,
                    *page,
                    kind,
                    |preview| send_preview(preview),
                    &is_wanted,
                )
            } else {
                if !prefetch && layer.is_none() && is_wanted() {
                    let preview = match kind {
                        crate::decode::FileKind::Psd => crate::psd_preview::embedded_preview(path),
                        crate::decode::FileKind::Raster => crate::fast_preview::jpeg_preview(path)
                            .or_else(|| crate::fast_preview::png_preview(path)),
                        _ => None,
                    };
                    if let Some(preview) = preview
                        && !send_preview(preview)
                    {
                        return Err("已取消当前图片的解码".into());
                    }
                }
                if !is_wanted() {
                    return Err("已取消当前图片的解码".into());
                }
                match kind {
                    crate::decode::FileKind::AiEps | crate::decode::FileKind::Eps => {
                        decode::render_ai_eps_cancellable(path, true, &|| !is_wanted())
                    }
                    _ if layer.is_none()
                        && matches!(kind, crate::decode::FileKind::Raster)
                        && matches!(
                            path.extension().and_then(|s| s.to_str()),
                            Some(ext) if ext.eq_ignore_ascii_case("png")
                        ) =>
                    {
                        match decode_wic_png_full_cancellable(path, &is_wanted) {
                            Some(res) => res,
                            None if !is_wanted() => Err("已取消当前图片的解码".into()),
                            None => {
                                decode::decode_any_cancellable(path, *page, true, *layer, &is_wanted)
                            }
                        }
                    }
                    _ => decode::decode_any_cancellable(path, *page, true, *layer, &is_wanted),
                }
            };
            if res.is_ok() && !is_wanted() {
                return Err("已取消当前图片的解码".into());
            }
            crate::perf::mark("full-decode", path, full_started);
            // 文件正在写入时短暂重试，稳定但损坏的文件只解码一次。
            let recent_write = started_metadata.is_some_and(|(_, modified)| {
                modified
                    .elapsed()
                    .is_ok_and(|age| age < std::time::Duration::from_secs(2))
            });
            let mut res = res;
            if res.is_err() && recent_write && is_wanted() {
                thread::sleep(std::time::Duration::from_millis(120));
                if !is_wanted() {
                    return Err("已取消当前图片的解码".into());
                }
                res = decode::decode_any_cancellable(path, *page, true, *layer, &is_wanted);
            }
            if res.is_ok()
                && cacheable
                && pub_layers.as_ref().is_none_or(|indices| indices.is_empty())
            {
                *fresh_full_render = true;
            }
            res
        }
        JobKey::LayerThumb { path, layer } => {
            let cache_page = crate::thumb_cache::layer_cache_page(*layer);
            if let Some(cached) = source_stamp.and_then(|st| {
                crate::thumb_cache::load_with_dimensions_for_stamp(path, cache_page, decode::THUMB_EDGE, st)
            }) {
                return Ok(DecodedImage {
                    rgba: Arc::new(cached.image),
                    meta: crate::decode::FileMeta {
                        width: cached.source_width,
                        height: cached.source_height,
                        page_count: 1,
                        ..Default::default()
                    },
                    kind: crate::decode::FileKind::Psd,
                    layers: Vec::new(),
                    gif_frames: Vec::new(),
                });
            }
            let rgba = decode::decode_psd_layer_thumb_cancellable(path, *layer, &is_wanted)?;
            let dimensions = (rgba.width(), rgba.height());
            let rgba = Arc::new(rgba);
            enqueue_thumb_cache_store(path, cache_page, &rgba, dimensions, source_stamp);
            Ok(DecodedImage {
                rgba,
                meta: crate::decode::FileMeta::default(),
                kind: crate::decode::FileKind::Psd,
                layers: Vec::new(),
                gif_frames: Vec::new(),
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn full_job(path: &str, stamp: u64) -> Job {
        Job {
            key: JobKey::Full {
                path: PathBuf::from(path),
                page: 0,
                layer: None, pub_layers: None,
            },
            priority: 0,
            stamp,
            prefetch: false,
        }
    }

    fn thumb_job(path: &str, priority: u8, stamp: u64) -> Job {
        Job {
            key: JobKey::Thumb {
                path: PathBuf::from(path),
                page: 0,
            },
            priority,
            stamp,
            prefetch: false,
        }
    }

    #[test]
    fn insert_job_orders_by_priority_and_dispatches_one_full_three_background() {
        let mut state = PoolState::default();
        for job in [
            thumb_job("low", 3, 1),
            full_job("current", 2),
            thumb_job("high", 1, 3),
            thumb_job("mid", 2, 4),
            thumb_job("bg3", 2, 5),
            thumb_job("bg4", 2, 6),
            full_job("next", 7),
        ] {
            state.pending.insert(job.key.clone(), job.stamp);
            state.insert_job(job);
        }

        let first = state.next_job().unwrap();
        assert_eq!(first.key, full_job("current", 2).key);
        assert_eq!(state.full_running, 1);

        let second = state.next_job().unwrap();
        assert_eq!(second.priority, 1);
        assert_eq!(state.bg_running, 1);
        let third = state.next_job().unwrap();
        assert_eq!(third.priority, 2);
        let fourth = state.next_job().unwrap();
        assert_eq!(fourth.stamp, 5);
        assert_eq!(state.bg_running, 3);
        assert!(state.next_job().is_none());

        assert!(state.finish_job(&second));
        assert_eq!(state.bg_running, 2);
        assert_eq!(state.full_running, 1);
        let fifth = state.next_job().unwrap();
        assert_eq!(fifth.stamp, 6);
        assert!(state.next_job().is_none());

        assert!(state.finish_job(&first));
        assert_eq!(state.full_running, 0);
        assert_eq!(state.bg_running, 3);
        let next_full = state.next_job().unwrap();
        assert_eq!(next_full.stamp, 7);
        assert_eq!(state.full_running, 1);
        assert!(state.finish_job(&third));
        assert_eq!(state.bg_running, 2);
        assert!(state.finish_job(&fourth));
        assert!(state.finish_job(&fifth));
        assert_eq!(state.bg_running, 0);
    }

    #[test]
    fn retain_jobs_keeps_inflight_thumbs_and_cancels_inflight_fulls() {
        let mut state = PoolState::default();
        let a = full_job("a.png", 1);
        let b = full_job("b.png", 2);
        let queued_thumb = thumb_job("queued-t.png", 1, 3);
        for job in [&a, &b, &queued_thumb] {
            state.pending.insert(job.key.clone(), job.stamp);
            state.jobs.push_back(Job {
                key: job.key.clone(),
                priority: job.priority,
                stamp: job.stamp,
                prefetch: job.prefetch,
            });
        }

        let running_thumb = thumb_job("running.png", 1, 4);
        let running_full = full_job("running-full.png", 5);
        for job in [&running_thumb, &running_full] {
            state.pending.insert(job.key.clone(), job.stamp);
        }
        state.full_running = 1;
        state.bg_running = 1;

        state.retain_jobs(|key| {
            key != &b.key && key != &queued_thumb.key && key != &running_full.key
        });
        assert_eq!(state.jobs.len(), 1);
        assert_eq!(state.jobs[0].key, a.key);
        assert!(state.pending.contains_key(&a.key));
        assert!(!state.pending.contains_key(&b.key));
        assert!(!state.pending.contains_key(&queued_thumb.key));
        assert!(state.pending.contains_key(&running_thumb.key), "在飞 Thumb 应保留 pending");
        assert!(state.is_wanted(&running_thumb.key, 4), "普通 Thumb 不应被取消");
        assert!(!state.is_wanted(&running_full.key, 5), "被取消的在飞 Full 应立即停止");
        assert!(!state.finish_job(&running_full), "被取消的 Full 不投递旧结果");
        assert!(!state.pending.contains_key(&running_full.key));
        assert_eq!(state.full_running, 0);
        assert!(state.finish_job(&running_thumb));
        assert_eq!(state.bg_running, 0);
    }

    #[test]
    fn prune_queued_thumbs_drops_stale_queued_but_keeps_running_and_current() {
        let mut state = PoolState::default();
        let stale = thumb_job("stale.png", 1, 1);
        let current = thumb_job("current.png", 1, 2);
        let layer_thumb = Job {
            key: JobKey::LayerThumb {
                path: PathBuf::from("a.psd"),
                layer: 0,
            },
            priority: 2,
            stamp: 3,
            prefetch: false,
        };
        for job in [&stale, &current, &layer_thumb] {
            state.pending.insert(job.key.clone(), job.stamp);
            state.jobs.push_back(Job {
                key: job.key.clone(),
                priority: job.priority,
                stamp: job.stamp,
                prefetch: job.prefetch,
            });
        }
        let running_thumb = thumb_job("running.png", 3, 4);
        state.pending.insert(running_thumb.key.clone(), running_thumb.stamp);
        state.bg_running = 1;

        state.prune_queued_thumbs(|path, _| path == Path::new("current.png"));

        assert_eq!(state.jobs.len(), 2);
        assert!(!state.pending.contains_key(&stale.key));
        assert!(state.pending.contains_key(&current.key));
        assert!(state.pending.contains_key(&layer_thumb.key));
        assert!(state.is_wanted(&running_thumb.key, 4));
        assert!(state.finish_job(&running_thumb));
        assert_eq!(state.bg_running, 0);
    }

    #[test]
    fn finish_job_resets_counts_and_rejects_stale_stamp() {
        let mut state = PoolState::default();
        let old = full_job("a.png", 10);
        state.pending.insert(old.key.clone(), 11);
        state.full_running = 1;

        assert!(!state.finish_job(&old));
        assert_eq!(state.full_running, 0);
        assert_eq!(state.pending.get(&old.key), Some(&11));

        let current = full_job("a.png", 11);
        assert!(state.finish_job(&current));
        assert_eq!(state.pending.get(&old.key), Some(&11));
    }

    #[test]
    fn non_prefetch_full_jumps_ahead_of_queued_prefetch_full() {
        let mut state = PoolState::default();
        let mut prefetch_full = full_job("prefetch.png", 1);
        prefetch_full.priority = 1;
        prefetch_full.prefetch = true;
        let current_full = full_job("current.png", 2);
        for job in [prefetch_full, current_full] {
            state.pending.insert(job.key.clone(), job.stamp);
            state.insert_job(job);
        }
        let picked = state.next_job().unwrap();
        assert_eq!(picked.key, full_job("current.png", 2).key);
        assert_eq!(state.full_running, 1);
    }

    #[test]
    fn cancelled_errors_and_panics_are_classified_without_real_decoding() {
        assert!(is_cancelled_err("已取消当前页的渲染"));
        assert!(is_cancelled_err("已取消当前图片的解码"));
        assert!(!is_cancelled_err("文件损坏"));

        let panicked = run_catching_panic(|| -> Result<DecodedImage, String> {
            panic!("decoder exploded");
        });
        assert_eq!(panicked.err(), Some(PANIC_ERROR.to_string()));

        let ok_after_panic = run_catching_panic(|| Err("普通解码失败".to_string()));
        assert_eq!(ok_after_panic.err(), Some("普通解码失败".to_string()));
    }

    #[test]
    fn residual_cancelled_stamp_does_not_drop_still_pending_current_full() {
        let mut state = PoolState::default();
        let job = full_job("a.eps", 21);
        state.pending.insert(job.key.clone(), job.stamp);
        state.cancelled_stamps.insert(job.stamp);
        state.full_running = 1;

        assert!(state.is_wanted(&job.key, job.stamp));
        assert!(state.finish_job(&job));
        assert!(!state.cancelled_stamps.contains(&job.stamp));
        assert_eq!(state.pending.get(&job.key), Some(&job.stamp));
    }

    #[test]
    fn finishing_old_job_never_removes_newer_pending_stamp() {
        let mut state = PoolState::default();
        let old = full_job("a.ai", 30);
        let new = full_job("a.ai", 31);
        state.pending.insert(new.key.clone(), new.stamp);
        state.cancelled_stamps.insert(old.stamp);
        state.full_running = 2;

        assert!(!state.finish_job(&old));
        assert_eq!(state.pending.get(&new.key), Some(&new.stamp));
        assert!(state.is_wanted(&new.key, new.stamp));
        assert!(state.finish_job(&new));
        assert_eq!(state.full_running, 0);
    }

    #[test]
    fn empty_pub_layers_normalizes_to_none_for_dedup() {
        let job = Job {
            key: JobKey::Full {
                path: PathBuf::from("p.psd"),
                page: 0,
                layer: None,
                pub_layers: Some(Vec::new()),
            },
            priority: 0,
            stamp: 1,
            prefetch: false,
        };
        assert_eq!(
            job.key.normalized(),
            full_job("p.psd", 1).key
        );
    }
}
