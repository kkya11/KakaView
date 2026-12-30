//! PNG 单遍扫描行流式解码 + 进程内共享行缓存（只缓存行像素在内存中，不落临时文件、不锁文件删除）。
//!
//! 接口约定（供 `view_engine` 与 `region_decoder` 调用）：
//! - 所有坐标均为 **原始未旋转** 像素坐标；调用方仅在 EXIF orientation <= 1 时使用。
//! - 返回的 `RgbaImage` 尺寸严格等于请求的 `w x h`（调用方保证 rect 不越界）。

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::BufReader;
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock, Weak};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use image::RgbaImage;
use png::{BitDepth, ColorType, Transformations};

const SHARE_ALL: u32 = 0x7;
const MAX_CACHE_BYTES: usize = 128 * 1024 * 1024;
const MAX_PER_FILE_BYTES: usize = 96 * 1024 * 1024;
const MAX_SUPPORT_CACHE: usize = 256;
const CHECK_EVERY_ROWS: u32 = 32;
const MAX_REGION_BYTES: u64 = 512 * 1024 * 1024;

const MAX_SESSIONS: usize = 3;

struct SessionSlot {
    session: Arc<StreamSession>,
    last_used: Instant,
}

static REGISTRY: OnceLock<Mutex<HashMap<PathBuf, SessionSlot>>> = OnceLock::new();
static SUPPORT_CACHE: OnceLock<Mutex<HashMap<PathBuf, ((u64, u64), bool)>>> = OnceLock::new();
static CACHED_BYTES: AtomicUsize = AtomicUsize::new(0);
static NEXT_REQ_ID: AtomicU64 = AtomicU64::new(1);

fn registry() -> &'static Mutex<HashMap<PathBuf, SessionSlot>> {
    REGISTRY.get_or_init(|| Mutex::new(HashMap::new()))
}

fn support_cache() -> &'static Mutex<HashMap<PathBuf, ((u64, u64), bool)>> {
    SUPPORT_CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn add_cached_bytes(delta: usize) {
    CACHED_BYTES.fetch_add(delta, Ordering::Relaxed);
}

fn sub_cached_bytes(delta: usize) {
    let _ = CACHED_BYTES.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |cur| {
        Some(cur.saturating_sub(delta))
    });
}

fn norm_key(path: &Path) -> PathBuf {
    match fs::canonicalize(path) {
        Ok(p) => {
            let s = p.to_string_lossy();
            let stripped = s.strip_prefix(r"\\?\").unwrap_or(&s);
            PathBuf::from(stripped.to_lowercase())
        }
        Err(_) => PathBuf::from(path.to_string_lossy().to_lowercase()),
    }
}

fn file_fingerprint(path: &Path) -> Option<(u64, u64)> {
    let meta = fs::metadata(path).ok()?;
    let mtime = meta
        .modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_nanos() as u64;
    Some((meta.len(), mtime))
}

fn open_shared(path: &Path) -> std::io::Result<File> {
    OpenOptions::new().read(true).share_mode(SHARE_ALL).open(path)
}

struct PngStreamReader {
    reader: png::Reader<BufReader<File>>,
    raw_buf: Vec<u8>,
    rgba_scratch: Vec<u8>,
    color_type: ColorType,
    width: u32,
    height: u32,
}

impl PngStreamReader {
    fn open(path: &Path) -> Result<Self, String> {
        let file = open_shared(path).map_err(|e| format!("无法打开 PNG：{e}"))?;
        let buf = BufReader::with_capacity(256 * 1024, file);
        let mut decoder = png::Decoder::new(buf);
        decoder.set_transformations(Transformations::EXPAND | Transformations::STRIP_16);
        decoder.set_ignore_text_chunk(true);
        let reader = decoder
            .read_info()
            .map_err(|e| format!("读取 PNG 头失败：{e}"))?;
        let info = reader.info();
        if info.interlaced {
            return Err("不支持隔行 PNG 流式解码".into());
        }
        let width = info.width;
        let height = info.height;
        if width == 0 || height == 0 {
            return Err("PNG 尺寸为零".into());
        }
        let (ct, depth) = reader.output_color_type();
        if depth != BitDepth::Eight {
            return Err(format!("PNG 转换后位深非 8-bit：{depth:?}"));
        }
        let channels = match ct {
            ColorType::Grayscale => 1usize,
            ColorType::GrayscaleAlpha => 2,
            ColorType::Rgb => 3,
            ColorType::Rgba => 4,
            ColorType::Indexed => return Err("Indexed PNG 转换后仍为索引色".into()),
        };
        let raw_len = (width as usize)
            .checked_mul(channels)
            .ok_or_else(|| "PNG 行字节溢出".to_string())?;
        Ok(Self {
            reader,
            raw_buf: vec![0u8; raw_len],
            rgba_scratch: Vec::with_capacity((width as usize) * 4),
            color_type: ct,
            width,
            height,
        })
    }

    fn next_rgba_row(&mut self) -> Result<Option<&[u8]>, String> {
        match self.reader.read_row(&mut self.raw_buf) {
            Ok(Some(_)) => {}
            Ok(None) => return Ok(None),
            Err(e) => return Err(format!("PNG 行解码失败：{e}")),
        }
        let w = self.width as usize;
        let src = &self.raw_buf[..];
        self.rgba_scratch.resize(w * 4, 255);
        let dst = &mut self.rgba_scratch;
        match self.color_type {
            ColorType::Rgba => dst.copy_from_slice(src),
            ColorType::Rgb => {
                for (s, d) in src.chunks_exact(3).zip(dst.chunks_exact_mut(4)) {
                    d[0] = s[0];
                    d[1] = s[1];
                    d[2] = s[2];
                    d[3] = 255;
                }
            }
            ColorType::Grayscale => {
                for (&g, d) in src.iter().zip(dst.chunks_exact_mut(4)) {
                    d[0] = g;
                    d[1] = g;
                    d[2] = g;
                    d[3] = 255;
                }
            }
            ColorType::GrayscaleAlpha => {
                for (s, d) in src.chunks_exact(2).zip(dst.chunks_exact_mut(4)) {
                    d[0] = s[0];
                    d[1] = s[0];
                    d[2] = s[0];
                    d[3] = s[1];
                }
            }
            ColorType::Indexed => return Err("不支持的索引行".into()),
        }
        Ok(Some(&self.rgba_scratch[..]))
    }

    fn skip_to(&mut self, target_y: u32, should_abort: &dyn Fn() -> bool) -> bool {
        let mut y = 0u32;
        while y < target_y {
            let batch_end = (y + CHECK_EVERY_ROWS).min(target_y);
            while y < batch_end {
                match self.reader.read_row(&mut self.raw_buf) {
                    Ok(Some(_)) => y += 1,
                    _ => return false,
                }
            }
            if should_abort() {
                return false;
            }
        }
        true
    }
}

struct SessionState {
    rows: HashMap<u32, Arc<[u8]>>,
    bytes: usize,
    focus_y: u32,
    hint_bottom: u32,
    requests: HashMap<u64, (u32, u32)>,
    threads_started: bool,
    handles: Vec<JoinHandle<()>>,
}

struct Core {
    path: PathBuf,
    width: u32,
    height: u32,
    row_bytes: usize,
    stop: AtomicBool,
    mutex: Mutex<SessionState>,
    cv: Condvar,
}

struct StreamSession {
    fingerprint: (u64, u64),
    core: Arc<Core>,
}

impl Drop for StreamSession {
    fn drop(&mut self) {
        shutdown_core(&self.core);
    }
}

fn shutdown_core(core: &Arc<Core>) {
    core.stop.store(true, Ordering::Relaxed);
    core.cv.notify_all();
    let (bytes, handles) = {
        let mut st = core.mutex.lock().unwrap_or_else(|e| e.into_inner());
        let b = st.bytes;
        st.bytes = 0;
        st.rows.clear();
        (b, std::mem::take(&mut st.handles))
    };
    sub_cached_bytes(bytes);
    let cur_id = thread::current().id();
    for h in handles {
        if h.thread().id() != cur_id {
            let _ = h.join();
        }
    }
}

fn all_rows_cached_locked(st: &SessionState, y0: u32, y1: u32) -> bool {
    (y0..y1).all(|y| st.rows.contains_key(&y))
}

fn insert_row_locked(st: &mut SessionState, y: u32, row: Arc<[u8]>) {
    if let std::collections::hash_map::Entry::Vacant(v) = st.rows.entry(y) {
        st.bytes += row.len();
        add_cached_bytes(row.len());
        v.insert(row);
    }
}

fn evict_rows(core: &Core, st: &mut SessionState, force_global: bool) {
    let budget_rows = (MAX_PER_FILE_BYTES / core.row_bytes.max(1)).clamp(64, 4096);
    let over_file = st.bytes > MAX_PER_FILE_BYTES || st.rows.len() > budget_rows;
    let over_global = CACHED_BYTES.load(Ordering::Relaxed) > MAX_CACHE_BYTES;
    if !over_file && !(over_global && force_global) {
        return;
    }

    let target_bytes = (MAX_PER_FILE_BYTES * 3) / 4;
    let target_rows = (budget_rows * 3) / 4;
    let keep_min = st.focus_y.saturating_sub((budget_rows / 5) as u32);
    let keep_max = st
        .focus_y
        .saturating_add(((budget_rows * 4) / 5) as u32);
    let focus = st.focus_y;

    let mut candidates: Vec<(u64, u32)> = Vec::with_capacity(st.rows.len());
    for &y in st.rows.keys() {
        let mut in_req = false;
        for &(ry0, ry1) in st.requests.values() {
            if y >= ry0 && y < ry1 {
                in_req = true;
                break;
            }
        }
        if in_req {
            continue;
        }
        let outside = y < keep_min || y >= keep_max;
        let dist = y.abs_diff(focus) as u64;
        candidates.push(((if outside { 1u64 << 60 } else { 0 }) + dist, y));
    }
    candidates.sort_unstable_by_key(|c| std::cmp::Reverse(c.0));

    for (_, y) in candidates {
        let global_still_over = CACHED_BYTES.load(Ordering::Relaxed) > MAX_CACHE_BYTES * 9 / 10;
        let done = st.bytes <= target_bytes
            && st.rows.len() <= target_rows
            && (!force_global || !global_still_over);
        if done {
            break;
        }
        if let Some(row) = st.rows.remove(&y) {
            st.bytes -= row.len();
            sub_cached_bytes(row.len());
        }
    }
}

impl Core {
    fn enforce_global_budget(&self) {
        if CACHED_BYTES.load(Ordering::Relaxed) <= MAX_CACHE_BYTES {
            return;
        }
        let mut st = self.mutex.lock().unwrap_or_else(|e| e.into_inner());
        evict_rows(self, &mut st, true);
    }
}

// Single sequential pump + claim-based contiguous span decoding (no multi-reader row races).
// Expects functions/types: Core, SessionState, PngStreamReader, StreamSession, Weak, Arc, Mutex, Duration, Instant, CHECK_EVERY_ROWS, evict_rows, all_rows_cached_locked, insert_row_locked, shutdown helpers unchanged.

fn compute_forward_goal(core: &Core, st: &SessionState) -> u32 {
    let goal = if st.requests.is_empty() {
        st.hint_bottom.max(st.focus_y.saturating_add(1024))
    } else {
        let mut g = st.hint_bottom.min(st.focus_y.saturating_add(4096));
        for &(_, y1) in st.requests.values() {
            g = g.max(y1);
        }
        g
    };
    goal.min(core.height)
}

fn start_threads_locked(session: &Arc<StreamSession>) {
    let core = &session.core;
    {
        let mut st = core.mutex.lock().unwrap_or_else(|e| e.into_inner());
        if st.threads_started || core.stop.load(Ordering::Relaxed) {
            return;
        }
        st.threads_started = true;
    }

    let pump_weak = Arc::downgrade(session);
    if let Ok(h) = thread::Builder::new()
        .name("png-stream-pump".into())
        .spawn(move || pump_loop_entry(pump_weak))
    {
        let mut st = core.mutex.lock().unwrap_or_else(|e| e.into_inner());
        st.handles.retain(|h| !h.is_finished());
        st.handles.push(h);
    }
}

/// Pick the next contiguous claim span to decode on our single sequential reader.
/// `cursor_y` is where the currently open reader is positioned (rows 0..cursor_y already read).
fn next_claim_span(st: &SessionState, cursor_y: u32, core: &Core) -> Option<(u32, u32)> {
    // Gather unsatisfied request ranges (only rows still missing from cache).
    let mut wants: Vec<(u32, u32)> = Vec::new();
    for &(ry0, ry1) in st.requests.values() {
        let s = ry0.min(core.height);
        let e = ry1.min(core.height);
        if s < e && !all_rows_cached_locked(st, s, e) {
            wants.push((s, e));
        }
    }
    if !wants.is_empty() {
        // Prefer forward spans relative to reader cursor to avoid reopen storms; only go back when no forward wants.
        let pick = wants
            .iter()
            .min_by_key(|&&(s, _)| {
                let backward = s < cursor_y;
                let dist = if s >= cursor_y {
                    u64::from(s - cursor_y)
                } else {
                    u64::from(cursor_y - s)
                };
                (if backward { 1u8 } else { 0u8 }, dist, u64::from(s))
            })
            .copied()?;

        let mut s0 = pick.0;
        let mut e0 = pick.1;
        // Merge overlapping or near-adjacent requests near this anchor to fill cache in one sequential pass.
        for _ in 0..16 {
            let mut changed = false;
            for &(rs, re) in &wants {
                if rs <= e0.saturating_add(96) && re >= s0.saturating_sub(32) {
                    let ns = s0.min(rs);
                    let ne = e0.max(re);
                    if (ne - ns) <= 1536 && (ns != s0 || ne != e0) {
                        s0 = ns;
                        e0 = ne;
                        changed = true;
                    }
                }
            }
            if !changed {
                break;
            }
        }
        s0 = s0.min(core.height);
        e0 = e0.min(core.height);
        if s0 < e0 {
            return Some((s0, e0));
        }
    }

    // No pending requests: forward prefetch toward goal (from reader cursor or hint position).
    let base = cursor_y;
    let goal = compute_forward_goal(core, st).min(base.saturating_add(2048)).min(core.height);
    if base < goal {
        return Some((base, goal));
    }
    None
}

fn pump_loop_entry(weak: Weak<StreamSession>) {
    let mut reader: Option<PngStreamReader> = None;
    let mut cursor_y: u32 = 0; // next row that `reader` will yield from its internal stream

    'outer: loop {
        let Some(session) = weak.upgrade() else {
            break;
        };
        if session.core.stop.load(Ordering::Relaxed) {
            break;
        }
        let core = &session.core;

        let (claim_s, claim_e) = {
            let mut st = core.mutex.lock().unwrap_or_else(|e| e.into_inner());
            let mut last_active = Instant::now();
            loop {
                if core.stop.load(Ordering::Relaxed) {
                    break 'outer;
                }
                if let Some(span) = next_claim_span(&st, cursor_y, core) {
                    break span;
                }
                if last_active.elapsed() > Duration::from_secs(3) && st.requests.is_empty() {
                    st.threads_started = false;
                    return;
                }
                let (guard, _) = core
                    .cv
                    .wait_timeout(st, Duration::from_millis(120))
                    .unwrap_or_else(|e| e.into_inner());
                st = guard;
                if !st.requests.is_empty() {
                    last_active = Instant::now();
                }
            }
        };

        if claim_s >= claim_e {
            continue;
        }

        // Ensure reader positioned at `claim_s` (reopen & skip forward from row 0 only if claim_s < cursor_y or reader gone)
        let need_reopen = reader.is_none() || claim_s < cursor_y;
        if need_reopen {
            match PngStreamReader::open(&core.path) {
                Ok(mut r) => {
                    // Skip rows 0..claim_s. Do NOT insert skipped rows (they weren't requested); 
                    // check stop every CHECK_EVERY_ROWS inside skip_to (already built in).
                    let ok = r.skip_to(claim_s, &|| core.stop.load(Ordering::Relaxed));
                    if !ok {
                        if core.stop.load(Ordering::Relaxed) {
                            break 'outer;
                        }
                        // Corrupt file or EOF — back off and avoid hot loop
                        thread::sleep(Duration::from_millis(50));
                        continue;
                    }
                    cursor_y = claim_s;
                    reader = Some(r);
                }
                Err(_) => {
                    core.stop.store(true, Ordering::Relaxed);
                    core.cv.notify_all();
                    break 'outer;
                }
            }
        }

        // Decode contiguous rows [cursor_y .. claim_e) into cache. NEVER abort mid-span because of "already cached"
        // (we are the ONLY decoder thread!). Only stop early on global stop or if all remaining rows in [cur..claim_e)
        // are already cached AND no request wants them anymore.
        while cursor_y < claim_e {
            if core.stop.load(Ordering::Relaxed) {
                break 'outer;
            }
            // Batch 32 rows per lock acquisition
            let batch_end = (cursor_y + CHECK_EVERY_ROWS).min(claim_e);
            let mut batch: Vec<(u32, Arc<[u8]>)> = Vec::with_capacity((batch_end - cursor_y) as usize);
            let mut hit_eof = false;
            let mut hit_err = false;
            if let Some(r) = reader.as_mut() {
                while cursor_y < batch_end {
                    match r.next_rgba_row() {
                        Ok(Some(row)) => {
                            batch.push((cursor_y, Arc::from(row)));
                            cursor_y += 1;
                        }
                        Ok(None) => {
                            if cursor_y < core.height {
                                hit_err = true;
                            }
                            hit_eof = true;
                            break;
                        }
                        Err(_) => {
                            hit_err = true;
                            break;
                        }
                    }
                }
            } else {
                hit_err = true;
            }

            {
                let mut st = core.mutex.lock().unwrap_or_else(|e| e.into_inner());
                for (y, row) in batch {
                    insert_row_locked(&mut st, y, row);
                }
                if cursor_y % 128 == 0 {
                    evict_rows(core, &mut st, false);
                }
                core.cv.notify_all();
            }
            core.enforce_global_budget();

            if hit_eof || hit_err {
                reader = None;
                cursor_y = if hit_eof { core.height } else { cursor_y };
                if hit_err {
                    thread::sleep(Duration::from_millis(30));
                    // Mark a failed reader so next iteration reopens at cursor_y
                    reader = None;
                }
                break;
            }
        }
        core.enforce_global_budget();
    }

    // On pump exit, reset threads_started so a later demand can respawn cleanly
    if let Some(session) = weak.upgrade() {
        let mut st = session.core.mutex.lock().unwrap_or_else(|e| e.into_inner());
        if !session.core.stop.load(Ordering::Relaxed) {
            st.threads_started = false;
        }
    }
}

fn get_session(path: &Path, create: bool) -> Option<Arc<StreamSession>> {
    let key = norm_key(path);
    let fingerprint = file_fingerprint(path)?;

    {
        let mut reg = registry().lock().unwrap_or_else(|e| e.into_inner());
        let mut stale = false;
        if let Some(slot) = reg.get_mut(&key) {
            if slot.session.fingerprint == fingerprint
                && !slot.session.core.stop.load(Ordering::Relaxed)
            {
                slot.last_used = Instant::now();
                return Some(Arc::clone(&slot.session));
            }
            stale = true;
        }
        if stale {
            if let Some(slot) = reg.remove(&key) {
                shutdown_core(&slot.session.core);
            }
        }
    }
    if !create {
        return None;
    }

    let probe = PngStreamReader::open(path).ok()?;
    let (width, height) = (probe.width, probe.height);
    drop(probe);

    let session = Arc::new(StreamSession {
        fingerprint,
        core: Arc::new(Core {
            path: path.to_path_buf(),
            width,
            height,
            row_bytes: (width as usize) * 4,
            stop: AtomicBool::new(false),
            mutex: Mutex::new(SessionState {
                rows: HashMap::new(),
                bytes: 0,
                focus_y: 0,
                hint_bottom: 0,
                requests: HashMap::new(),
                threads_started: false,
                handles: Vec::new(),
            }),
            cv: Condvar::new(),
        }),
    });

    let mut victims = Vec::new();
    {
        let mut reg = registry().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(existing) = reg.get_mut(&key) {
            if existing.session.fingerprint == fingerprint
                && !existing.session.core.stop.load(Ordering::Relaxed)
            {
                existing.last_used = Instant::now();
                return Some(Arc::clone(&existing.session));
            }
        }
        if let Some(old) = reg.remove(&key) {
            victims.push(old.session);
        }
        while reg.len() >= MAX_SESSIONS {
            let oldest_key = reg
                .iter()
                .min_by_key(|(_, s)| s.last_used)
                .map(|(k, _)| k.clone());
            match oldest_key {
                Some(ok) => {
                    if let Some(slot) = reg.remove(&ok) {
                        victims.push(slot.session);
                    }
                }
                None => break,
            }
        }
        reg.insert(
            key,
            SessionSlot {
                session: Arc::clone(&session),
                last_used: Instant::now(),
            },
        );
    }
    for v in victims {
        shutdown_core(&v.core);
    }
    Some(session)
}

/// 是否为可走流式行缓存的 PNG（非 Adam7 隔行；内部缓存判定结果，调用开销极小）。
pub fn supports_streaming(path: &Path) -> bool {
    let cache_key = PathBuf::from(path.to_string_lossy().to_lowercase());
    let fp = file_fingerprint(path);
    if let Some(fp) = fp {
        let cache = support_cache().lock().unwrap_or_else(|e| e.into_inner());
        if let Some((cached_fp, ok)) = cache.get(&cache_key) {
            if *cached_fp == fp {
                return *ok;
            }
        }
    }

    let result = (|| {
        let file = open_shared(path).ok()?;
        let buf = BufReader::with_capacity(64 * 1024, file);
        let mut decoder = png::Decoder::new(buf);
        decoder.set_transformations(Transformations::EXPAND | Transformations::STRIP_16);
        decoder.set_ignore_text_chunk(true);
        let reader = decoder.read_info().ok()?;
        let info = reader.info();
        Some(info.width > 0 && info.height > 0 && !info.interlaced)
    })()
    .unwrap_or(false);

    if let Some(fp) = fp {
        let mut cache = support_cache().lock().unwrap_or_else(|e| e.into_inner());
        if cache.len() >= MAX_SUPPORT_CACHE {
            cache.clear();
        }
        cache.insert(cache_key, (fp, result));
    }
    result
}

fn build_region(
    x: u32,
    w: u32,
    h: u32,
    row_arcs: &[Arc<[u8]>],
) -> Option<RgbaImage> {
    let out_bytes = (w as usize).checked_mul(h as usize)?.checked_mul(4)?;
    let mut out = Vec::new();
    out.try_reserve_exact(out_bytes).ok()?;
    out.resize(out_bytes, 0);
    let src_off = (x as usize) * 4;
    let copy_bytes = (w as usize) * 4;
    for (row_idx, row) in row_arcs.iter().enumerate() {
        if row.len() < src_off + copy_bytes {
            return None;
        }
        let dst_off = row_idx * copy_bytes;
        out[dst_off..dst_off + copy_bytes].copy_from_slice(&row[src_off..src_off + copy_bytes]);
    }
    RgbaImage::from_raw(w, h, out)
}

struct RequestGuard {
    core: Arc<Core>,
    req_id: u64,
}

impl Drop for RequestGuard {
    fn drop(&mut self) {
        let mut st = self.core.mutex.lock().unwrap_or_else(|e| e.into_inner());
        st.requests.remove(&self.req_id);
        self.core.cv.notify_all();
    }
}

/// 读取原始坐标矩形 `rect = [x, y, w, h]`（8-bit RGBA 输出）。
/// - 命中共享行缓存立即返回 `Some`。
/// - 未命中时唤醒该文件的共享后台流式泵优先推进到覆盖 `rect` 的行，并在 `timeout_ms` 内等待。
/// - 超时、`cancel()` 为 true 或解码失败时返回 `None`（调用方自行回退 WIC 等路径）。
pub fn read_region(
    path: &Path,
    rect: [u32; 4],
    cancel: &dyn Fn() -> bool,
    timeout_ms: u64,
) -> Option<RgbaImage> {
    if cancel() {
        return None;
    }
    let [rx, ry, rw, rh] = rect;
    if rw == 0 || rh == 0 || (rw as u64) * (rh as u64) * 4 > MAX_REGION_BYTES {
        return None;
    }

    let session = get_session(path, true)?;
    let core = &session.core;
    if rx >= core.width || ry >= core.height {
        return None;
    }
    let x1 = rx.saturating_add(rw).min(core.width);
    let y1 = ry.saturating_add(rh).min(core.height);
    let w = x1 - rx;
    let h = y1 - ry;
    if w == 0 || h == 0 {
        return None;
    }

    let req_id = NEXT_REQ_ID.fetch_add(1, Ordering::Relaxed);
    {
        let mut st = core.mutex.lock().unwrap_or_else(|e| e.into_inner());
        st.requests.insert(req_id, (ry, y1));
    }
    let _guard = RequestGuard {
        core: Arc::clone(core),
        req_id,
    };

    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    loop {
        if cancel() || core.stop.load(Ordering::Relaxed) {
            return None;
        }
        {
            let mut st = core.mutex.lock().unwrap_or_else(|e| e.into_inner());
            if all_rows_cached_locked(&st, ry, y1) {
                let row_arcs: Vec<Arc<[u8]>> = (ry..y1)
                    .map(|y| st.rows.get(&y).map(Arc::clone))
                    .collect::<Option<Vec<_>>>()?;
                drop(st);
                return build_region(rx, w, h, &row_arcs);
            }

            st.focus_y = ry;
            st.hint_bottom = st.hint_bottom.max(y1);
            drop(st);
            start_threads_locked(&session);
            core.cv.notify_all();
        }

        let now = Instant::now();
        if now >= deadline {
            return None;
        }
        let remaining = deadline.saturating_duration_since(now);
        let slice = remaining.min(Duration::from_millis(20));
        let st = core.mutex.lock().unwrap_or_else(|e| e.into_inner());
        let (st_after, _) = core
            .cv
            .wait_timeout(st, slice)
            .unwrap_or_else(|e| e.into_inner());
        drop(st_after);
    }
}

/// 单遍顺序解码 PNG 并以 64 行一批回调给调用方（供分页像素仓库直接写入映射内存，全程零整图分配）。
pub fn stream_png_bands(
    path: &Path,
    mut on_band: impl FnMut(u32, &[u8]) -> bool,
    cancel: &dyn Fn() -> bool,
) -> Result<(u32, u32), String> {
    let mut reader = PngStreamReader::open(path)?;
    let (w, h) = (reader.width, reader.height);
    let row_bytes = (w as usize) * 4;
    let mut band = Vec::with_capacity(row_bytes * 64);
    let mut y = 0u32;
    while y < h {
        if cancel() {
            return Err("已取消".into());
        }
        band.clear();
        let end = (y + 64).min(h);
        while y < end {
            let row = reader.next_rgba_row()?;
            match row {
                Some(r) => {
                    band.extend_from_slice(r);
                    y += 1;
                }
                None => return Err(format!("PNG 数据提前结束于第 {y} 行")),
            }
        }
        if !on_band(y - ((band.len() / row_bytes.max(1)) as u32), &band) {
            return Err("已取消".into());
        }
    }
    Ok((w, h))
}

/// 告知后台流式泵当前视口中心 `(cx, cy)` 与视口尺寸，用于优先预读视口附近行并在平移方向提前推进。
pub fn hint_viewport(path: &Path, cx: u32, cy: u32, view_w: u32, view_h: u32) {
    let Some(session) = get_session(path, false) else {
        return;
    };
    let core = &session.core;
    {
        let mut st = core.mutex.lock().unwrap_or_else(|e| e.into_inner());
        st.focus_y = cy;
        st.hint_bottom = cy
            .saturating_add(view_h)
            .saturating_add(view_h / 2)
            .min(core.height);
        let _ = (cx, view_w);
    }
    start_threads_locked(&session);
    core.cv.notify_all();
}

fn clamp_fit_dims(src_w: u32, src_h: u32, max_edge: u32, target_w: u32, target_h: u32) -> (u32, u32) {
    let _ = (src_w, src_h);
    let mut tw = target_w.max(1);
    let mut th = target_h.max(1);
    if max_edge > 0 {
        let longest = tw.max(th);
        if longest > max_edge {
            let scale = max_edge as f64 / longest as f64;
            tw = ((tw as f64 * scale).round() as u32).max(1);
            th = ((th as f64 * scale).round() as u32).max(1);
        }
    }
    (tw, th)
}

struct HSpans {
    offsets: Vec<(u32, u32)>,
    weights: Vec<(u32, f32)>,
}

fn build_horizontal_spans(src_w: u32, out_w: u32) -> HSpans {
    let scale_x = src_w as f64 / out_w as f64;
    let mut offsets = Vec::with_capacity(out_w as usize);
    let mut weights: Vec<(u32, f32)> = Vec::new();
    for ox in 0..out_w {
        let start = ox as f64 * scale_x;
        let end = (ox + 1) as f64 * scale_x;
        let sx0 = start.floor() as u32;
        let sx1 = (end.ceil() as u32).min(src_w);
        let idx_start = weights.len() as u32;
        for sx in sx0..sx1 {
            let s = (sx as f64).max(start);
            let e = ((sx + 1) as f64).min(end);
            if e > s {
                weights.push((sx, ((e - s) / scale_x) as f32));
            }
        }
        if weights.len() == idx_start as usize {
            let sx = (start.floor() as u32).min(src_w - 1);
            weights.push((sx, 1.0));
        }
        offsets.push((idx_start, (weights.len() as u32) - idx_start));
    }
    HSpans { offsets, weights }
}

/// 流式生成底图：边按行解码边下采样，不保留全尺寸 RGBA 帧。
/// 成功返回 `(img, fit_scale)`，其中 `fit_scale = img.width() as f32 / 原始宽度 as f32`（纹理像素 / 源像素）。
/// `target_w x target_h` 为期望输出尺寸（最大边不超过 `max_edge`，保持原始宽高比由调用方算好传入）。
pub fn decode_stream_fit_with_rows(
    path: &Path,
    max_edge: u32,
    target_w: u32,
    target_h: u32,
    mut on_row: Option<&mut dyn FnMut(u32, &[u8])>,
    cancel: &dyn Fn() -> bool,
) -> Result<(RgbaImage, f32), String> {
    if cancel() {
        return Err("已取消".into());
    }
    let mut reader = PngStreamReader::open(path)?;
    let src_w = reader.width;
    let src_h = reader.height;
    let (out_w, out_h) = clamp_fit_dims(src_w, src_h, max_edge, target_w, target_h);
    let scale_y = src_h as f64 / out_h as f64;

    let hspans = build_horizontal_spans(src_w, out_w);
    let out_bytes = (out_w as usize)
        .checked_mul(out_h as usize)
        .and_then(|v| v.checked_mul(4))
        .ok_or_else(|| "输出尺寸溢出".to_string())?;
    let mut out_buf = vec![0u8; out_bytes];

    let mut next_read_sy: u32 = 0;
    let mut pending: Option<(u32, Vec<f32>)> = None;
    let mut row_sum: Vec<f32> = vec![0.0; (out_w as usize) * 4];
    let mut hr_buf: Vec<f32> = vec![0.0; (out_w as usize) * 4];

    for oy in 0..out_h {
        if oy % 16 == 0 && cancel() {
            return Err("已取消".into());
        }
        let y_start = oy as f64 * scale_y;
        let y_end = (oy + 1) as f64 * scale_y;
        row_sum.fill(0.0);
        let mut wsum = 0.0f64;

        loop {
            let sy = pending.as_ref().map(|p| p.0).unwrap_or(next_read_sy);
            if sy >= src_h {
                break;
            }
            let s = (sy as f64).max(y_start);
            let e = ((sy + 1) as f64).min(y_end);
            if e <= s {
                break;
            }

            if let Some((_, r)) = pending.take() {
                hr_buf = r;
            } else {
                if reader.next_rgba_row()?.is_none() {
                    break;
                }
                next_read_sy += 1;
                let rgba_row = reader.rgba_scratch.as_slice();
                if let Some(cb) = on_row.as_deref_mut() {
                    cb(sy, rgba_row);
                }
                hr_buf.fill(0.0);
                for (ox, &(idx, len)) in hspans.offsets.iter().enumerate() {
                    let mut acc = [0.0f32; 4];
                    for k in 0..len {
                        let (sx, wgt) = hspans.weights[(idx + k) as usize];
                        let base = (sx as usize) * 4;
                        let a = rgba_row[base + 3] as f32 * (1.0 / 255.0);
                        acc[0] += rgba_row[base] as f32 * a * wgt;
                        acc[1] += rgba_row[base + 1] as f32 * a * wgt;
                        acc[2] += rgba_row[base + 2] as f32 * a * wgt;
                        acc[3] += rgba_row[base + 3] as f32 * wgt;
                    }
                    hr_buf[ox * 4..ox * 4 + 4].copy_from_slice(&acc);
                }
            }

            let ov_f = (e - s) as f32;
            for (acc, &v) in row_sum.iter_mut().zip(hr_buf.iter()) {
                *acc += v * ov_f;
            }
            wsum += e - s;

            if (sy as f64) + 1.0 > y_end + 1e-9 {
                let mut next_hr = vec![0.0f32; (out_w as usize) * 4];
                std::mem::swap(&mut next_hr, &mut hr_buf);
                pending = Some((sy, next_hr));
                break;
            }
            if (next_read_sy as f64) >= y_end {
                break;
            }
        }

        let inv_w = if wsum > 0.0 { (1.0 / wsum) as f32 } else { 0.0 };
        let dst_off = (oy as usize) * (out_w as usize) * 4;
        for ox in 0..out_w as usize {
            let base = ox * 4;
            let a = (row_sum[base + 3] * inv_w).clamp(0.0, 255.0);
            let (r, g, b) = if a > 0.5 {
                let scale = 255.0 / a;
                (
                    row_sum[base] * inv_w * scale,
                    row_sum[base + 1] * inv_w * scale,
                    row_sum[base + 2] * inv_w * scale,
                )
            } else {
                (0.0, 0.0, 0.0)
            };
            out_buf[dst_off + base] = (r + 0.5).clamp(0.0, 255.0) as u8;
            out_buf[dst_off + base + 1] = (g + 0.5).clamp(0.0, 255.0) as u8;
            out_buf[dst_off + base + 2] = (b + 0.5).clamp(0.0, 255.0) as u8;
            out_buf[dst_off + base + 3] = (a + 0.5) as u8;
        }
    }

    if let Some(cb) = on_row.as_deref_mut() {
        while next_read_sy < src_h {
            if cancel() {
                return Err("已取消".into());
            }
            if reader.next_rgba_row()?.is_none() {
                break;
            }
            cb(next_read_sy, &reader.rgba_scratch);
            next_read_sy += 1;
        }
    }

    if cancel() {
        return Err("已取消".into());
    }
    let img = RgbaImage::from_raw(out_w, out_h, out_buf)
        .ok_or_else(|| "构造输出图像失败".to_string())?;
    let fit_scale = out_w as f32 / src_w as f32;
    Ok((img, fit_scale))
}

pub fn decode_stream_fit(
    path: &Path,
    max_edge: u32,
    target_w: u32,
    target_h: u32,
    cancel: &dyn Fn() -> bool,
) -> Result<(RgbaImage, f32), String> {
    decode_stream_fit_with_rows(path, max_edge, target_w, target_h, None, cancel)
}

/// 释放某个文件路径的流式缓存与后台泵引用（删除/重命名/原地保存前调用）。
pub fn release_path(path: &Path) {
    let key = norm_key(path);
    let session = {
        let mut reg = registry().lock().unwrap_or_else(|e| e.into_inner());
        reg.remove(&key).map(|s| s.session)
    };
    if let Some(s) = session {
        shutdown_core(&s.core);
    }
}

/// 当前流式行缓存占用的估算字节数。
pub fn cached_bytes() -> usize {
    CACHED_BYTES.load(Ordering::Relaxed)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pattern_pixel(x: u32, y: u32, rgba: bool) -> [u8; 4] {
        let r = ((x.wrapping_mul(7)).wrapping_add(y.wrapping_mul(13))) % 251;
        let g = (y.wrapping_mul(3)) % 256;
        let b = x % 256;
        let a = if rgba {
            ((x.wrapping_add(y.wrapping_mul(5))) % 200 + 56) as u8
        } else {
            255
        };
        [r as u8, g as u8, b as u8, a]
    }

    fn write_test_png(path: &Path, w: u32, h: u32, ct: ColorType) {
        let ch = match ct {
            ColorType::Rgb => 3,
            ColorType::Rgba => 4,
            ColorType::Grayscale => 1,
            ColorType::GrayscaleAlpha => 2,
            _ => unreachable!(),
        };
        let mut raw = Vec::with_capacity((w * h) as usize * ch);
        for y in 0..h {
            for x in 0..w {
                let p = pattern_pixel(x, y, ct == ColorType::Rgba);
                match ct {
                    ColorType::Rgb => raw.extend_from_slice(&p[..3]),
                    ColorType::Rgba => raw.extend_from_slice(&p),
                    ColorType::Grayscale => raw.push(p[1]),
                    ColorType::GrayscaleAlpha => raw.extend_from_slice(&[p[1], p[3]]),
                    _ => {}
                }
            }
        }
        let file = File::create(path).unwrap();
        let mut enc = png::Encoder::new(file, w, h);
        enc.set_color(ct);
        enc.set_depth(BitDepth::Eight);
        let mut writer = enc.write_header().unwrap();
        writer.write_image_data(&raw).unwrap();
    }

    fn expected_region(x: u32, y: u32, w: u32, h: u32, rgba: bool) -> Vec<u8> {
        let mut v = Vec::with_capacity((w * h * 4) as usize);
        for yy in y..y + h {
            for xx in x..x + w {
                v.extend_from_slice(&pattern_pixel(xx, yy, rgba));
            }
        }
        v
    }

    fn read_until_ready(path: &Path, rect: [u32; 4], deadline_ms: u64) -> RgbaImage {
        let start = Instant::now();
        loop {
            let remain = deadline_ms.saturating_sub(start.elapsed().as_millis() as u64);
            assert!(remain > 0, "read_region timed out for rect {rect:?}");
            if let Some(img) = read_region(path, rect, &|| false, remain.min(500)) {
                return img;
            }
        }
    }

    fn crc32_hash(data: &[u8]) -> u32 {
        let mut crc = 0xffff_ffffu32;
        for &b in data {
            crc ^= b as u32;
            for _ in 0..8 {
                crc = if crc & 1 != 0 { (crc >> 1) ^ 0xedb8_8320 } else { crc >> 1 };
            }
        }
        !crc
    }

    #[test]
    fn supports_rgb_rgba_gray_and_rejects_interlaced() {
        let dir = std::env::temp_dir().join(format!("kv_png_sup_{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let rgb = dir.join("rgb.png");
        let rgba = dir.join("rgba.png");
        let gray = dir.join("gray.png");
        write_test_png(&rgb, 64, 40, ColorType::Rgb);
        write_test_png(&rgba, 50, 33, ColorType::Rgba);
        write_test_png(&gray, 50, 33, ColorType::Grayscale);

        assert!(supports_streaming(&rgb));
        assert!(supports_streaming(&rgba));
        assert!(supports_streaming(&gray));

        let inter = dir.join("inter.png");
        fs::copy(&rgb, &inter).unwrap();
        {
            use std::io::{Read, Seek, SeekFrom, Write};
            let mut f = OpenOptions::new().read(true).write(true).open(&inter).unwrap();
            f.seek(SeekFrom::Start(12)).unwrap();
            let mut ihdr_body = [0u8; 17];
            f.read_exact(&mut ihdr_body).unwrap();
            ihdr_body[16] = 1;
            let crc_val = crc32_hash(&ihdr_body);
            f.seek(SeekFrom::Start(12)).unwrap();
            f.write_all(&ihdr_body).unwrap();
            f.seek(SeekFrom::Start(29)).unwrap();
            f.write_all(&crc_val.to_be_bytes()).unwrap();
        }
        assert!(!supports_streaming(&inter), "IHDR interlace=1 must be rejected");

        for (p, fw, fh) in [(&rgb, 64, 40), (&rgba, 50, 33), (&gray, 50, 33)] {
            let full = image::open(p).unwrap().to_rgba8();
            let got = read_until_ready(p, [1, 2, fw - 2, fh - 4], 4000);
            let exp = image::imageops::crop_imm(&full, 1, 2, fw - 2, fh - 4).to_image();
            assert_eq!(got.as_raw(), exp.as_raw());
        }

        release_path(&rgb);
        release_path(&rgba);
        release_path(&gray);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn fit_solid_and_gradient_accuracy() {
        let dir = std::env::temp_dir().join(format!("kv_png_fit_{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let solid_path = dir.join("solid.png");
        {
            let file = File::create(&solid_path).unwrap();
            let mut enc = png::Encoder::new(file, 200, 150);
            enc.set_color(ColorType::Rgb);
            enc.set_depth(BitDepth::Eight);
            let mut w = enc.write_header().unwrap();
            let mut data = Vec::new();
            for _ in 0..(200 * 150) {
                data.extend_from_slice(&[120, 180, 60]);
            }
            w.write_image_data(&data).unwrap();
        }
        let (img, scale) = decode_stream_fit(&solid_path, 100, 80, 60, &|| false).unwrap();
        assert_eq!((img.width(), img.height()), (80, 60));
        assert!((scale - (80.0f32 / 200.0)).abs() < 1e-6);
        for px in img.pixels() {
            assert_eq!(px.0, [120, 180, 60, 255]);
        }

        let grad_path = dir.join("grad.png");
        {
            let file = File::create(&grad_path).unwrap();
            let mut enc = png::Encoder::new(file, 200, 200);
            enc.set_color(ColorType::Rgb);
            enc.set_depth(BitDepth::Eight);
            let mut w = enc.write_header().unwrap();
            let mut data = Vec::new();
            for y in 0..200 {
                for _ in 0..200 {
                    data.extend_from_slice(&[(y as f32 * 1.27) as u8, 50, 200]);
                }
            }
            w.write_image_data(&data).unwrap();
        }
        let (gimg, _) = decode_stream_fit(&grad_path, 64, 64, 64, &|| false).unwrap();
        assert_eq!((gimg.width(), gimg.height()), (64, 64));
        for oy in 0..64u32 {
            let expected = (((oy as f64 + 0.5) * 200.0 / 64.0 - 0.5) * 1.27) as i32;
            let got = gimg.get_pixel(10, oy).0[0] as i32;
            assert!((got - expected).abs() <= 2, "oy={oy} got={got} exp={expected}");
        }

        let (clamped, _) = decode_stream_fit(&grad_path, 50, 120, 80, &|| false).unwrap();
        assert!(clamped.width() <= 50 && clamped.height() <= 50);
        assert_eq!(clamped.width().max(clamped.height()), 50);

        assert!(decode_stream_fit(&grad_path, 50, 50, 50, &|| true).is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_region_exact_random_jumps_and_release() {
        let dir = std::env::temp_dir().join(format!("kv_png_rr_{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let rgba_path = dir.join("rgba.png");
        let rgb_path = dir.join("rgb.png");
        write_test_png(&rgba_path, 640, 900, ColorType::Rgba);
        write_test_png(&rgb_path, 500, 1200, ColorType::Rgb);

        for (path, w, h, is_rgba) in [(&rgba_path, 640, 900, true), (&rgb_path, 500, 1200, false)] {
            assert!(supports_streaming(path));
            let rects = [
                [0, 0, w, 64],
                [0, h - 60, w, 60],
                [17, 333, w - 34, 120],
                [100, 10, 1, (h - 10).min(800)],
                [0, 450, w, 1],
                [w - 33, h - 33, 33, 33],
            ];
            for r in rects {
                let img = read_until_ready(path, r, 4000);
                assert_eq!((img.width(), img.height()), (r[2], r[3]));
                let exp = expected_region(r[0], r[1], r[2], r[3], is_rgba);
                assert_eq!(img.as_raw(), &exp, "mismatch for {r:?}");
            }

            for &r in &[[30, h - 150, 400, 100], [12, 5, 300, 120], [50, h / 2, 250, 80], [5, 20, 64, 200]] {
                let img = read_until_ready(path, r, 4000);
                let exp = expected_region(r[0], r[1], r[2], r[3], is_rgba);
                assert_eq!(img.as_raw(), &exp, "jump mismatch for {r:?}");
            }

            let t0 = Instant::now();
            assert!(read_region(path, [0, 0, 10, 10], &|| true, 5000).is_none());
            assert!(t0.elapsed() < Duration::from_millis(200));

            let sess = get_session(path, false).unwrap();
            let sess_bytes = sess.core.mutex.lock().unwrap().bytes;
            assert!(sess_bytes > 0);
            release_path(path);
            let after = sess.core.mutex.lock().unwrap();
            assert_eq!(after.bytes, 0);
            assert!(after.rows.is_empty());
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn delete_while_cached_works_without_release() {
        let dir = std::env::temp_dir().join(format!("kv_png_del_{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let p = dir.join("del.png");
        write_test_png(&p, 300, 400, ColorType::Rgb);
        let img = read_until_ready(&p, [10, 20, 100, 80], 3000);
        assert_eq!(img.as_raw().as_slice(), expected_region(10, 20, 100, 80, false));
        fs::remove_file(&p).unwrap();
        release_path(&p);
        let _ = fs::remove_dir_all(&dir);
    }

    fn working_set_bytes() -> usize {
        #[repr(C)]
        struct Pmc {
            cb: u32,
            page_fault_count: u32,
            peak_working_set_size: usize,
            working_set_size: usize,
            quota_peak_paged_pool_usage: usize,
            quota_paged_pool_usage: usize,
            quota_peak_non_paged_pool_usage: usize,
            quota_non_paged_pool_usage: usize,
            pagefile_usage: usize,
            peak_pagefile_usage: usize,
        }
        unsafe extern "system" {
            fn GetCurrentProcess() -> *mut std::ffi::c_void;
            fn K32GetProcessMemoryInfo(
                hprocess: *mut std::ffi::c_void,
                pmc: *mut Pmc,
                cb: u32,
            ) -> i32;
        }
        unsafe {
            let mut pmc = Pmc {
                cb: std::mem::size_of::<Pmc>() as u32,
                page_fault_count: 0,
                peak_working_set_size: 0,
                working_set_size: 0,
                quota_peak_paged_pool_usage: 0,
                quota_paged_pool_usage: 0,
                quota_peak_non_paged_pool_usage: 0,
                quota_non_paged_pool_usage: 0,
                pagefile_usage: 0,
                peak_pagefile_usage: 0,
            };
            K32GetProcessMemoryInfo(GetCurrentProcess(), &mut pmc, pmc.cb);
            pmc.working_set_size
        }
    }

    #[test]
    #[ignore = "manual local benchmark requiring KAKAVIEW_TEST_BIG_PNG"]
    fn real_file_benchmark() {
        let Some(path) = std::env::var_os("KAKAVIEW_TEST_BIG_PNG")
            .map(PathBuf::from)
            .filter(|p| p.exists())
        else {
            eprintln!("KAKAVIEW_TEST_BIG_PNG not set or missing, skipping");
            return;
        };
        assert!(supports_streaming(&path));

        let ws0 = working_set_bytes();
        let t_fit = Instant::now();
        let (fit, scale) = decode_stream_fit(&path, 2560, 1914, 2560, &|| false).unwrap();
        let fit_ms = t_fit.elapsed().as_millis();
        let ws_after_fit = working_set_bytes();
        assert_eq!((fit.width(), fit.height()), (1914, 2560));
        eprintln!(
            "decode_stream_fit: {} ms, fit_scale={scale:.6} (expected {}), WS before={} MB after={} MB (delta {} MB)",
            fit_ms,
            1914.0f32 / 8361.0,
            ws0 / (1024 * 1024),
            ws_after_fit / (1024 * 1024),
            (ws_after_fit as i64 - ws0 as i64) / (1024 * 1024)
        );
        drop(fit);

        release_path(&path);
        let exact_rects: Vec<[u32; 4]> = (0..3)
            .flat_map(|r| (0..4).map(move |c| [1500 + c * 480, 5660 + r * 360, 480, 360]))
            .collect();
        let t_first = Instant::now();
        let wait_secs = if cfg!(debug_assertions) { 30 } else { 3 };
        let deadline = Instant::now() + Duration::from_secs(wait_secs);
        let mut results: Vec<Option<RgbaImage>> = vec![None; exact_rects.len()];
        while Instant::now() < deadline {
            let mut all_done = true;
            for (i, &r) in exact_rects.iter().enumerate() {
                if results[i].is_none() {
                    results[i] = read_region(&path, r, &|| false, 50);
                }
                if results[i].is_none() {
                    all_done = false;
                }
            }
            if all_done {
                break;
            }
        }
        let first_ms = t_first.elapsed().as_millis();
        assert!(results.iter().all(|r| r.is_some()));
        eprintln!("first 12 tiles total: {} ms", first_ms);

        let t_cached = Instant::now();
        let mut cached_imgs = Vec::new();
        for &r in &exact_rects {
            let img = read_region(&path, r, &|| false, 50).unwrap();
            assert_eq!((img.width(), img.height()), (r[2], r[3]));
            cached_imgs.push(img);
        }
        let cached_ms = t_cached.elapsed().as_secs_f64() * 1000.0;
        eprintln!("cached 12 tiles total: {:.3} ms", cached_ms);
        if !cfg!(debug_assertions) {
            assert!(first_ms < 600, "first 12 tiles too slow: {first_ms} ms");
            assert!(cached_ms < 20.0, "cached 12 tiles too slow: {cached_ms} ms");
        }

        let full = image::open(&path).unwrap().to_rgba8();
        for pick in [0usize, 5, 11] {
            let rr = exact_rects[pick];
            let crop = image::imageops::crop_imm(&full, rr[0], rr[1], rr[2], rr[3]).to_image();
            assert_eq!(cached_imgs[pick].as_raw(), crop.as_raw(), "real PNG mismatch idx {pick}");
        }

        release_path(&path);
        eprintln!("cached_bytes after release: {}", cached_bytes());
    }
}

#[cfg(test)]
mod budget_tests {
    use super::*;

    #[test]
    fn per_file_and_global_budget_eviction() {
        let start_bytes = CACHED_BYTES.load(Ordering::Relaxed);
        let row_len = 65536usize; // 64 KiB per row -> budget_rows = 1536
        let core = Core {
            path: PathBuf::from("nonexistent-test-budget.png"),
            width: (row_len / 4) as u32,
            height: 10000,
            row_bytes: row_len,
            stop: AtomicBool::new(false),
            mutex: Mutex::new(SessionState {
                rows: HashMap::new(),
                bytes: 0,
                focus_y: 5000,
                hint_bottom: 5000,
                requests: HashMap::new(),
                threads_started: false,
                handles: Vec::new(),
            }),
            cv: Condvar::new(),
        };
        {
            let mut st = core.mutex.lock().unwrap();
            st.requests.insert(1, (5000, 5100));
            for y in 0..6000u32 {
                let arc: Arc<[u8]> = Arc::from(vec![7u8; row_len].into_boxed_slice());
                insert_row_locked(&mut st, y, arc);
            }
            assert!(st.bytes > MAX_PER_FILE_BYTES);
            evict_rows(&core, &mut st, false);
            assert!(st.bytes <= MAX_PER_FILE_BYTES, "per-file bytes {} exceeded {}", st.bytes, MAX_PER_FILE_BYTES);
            assert!((5000..5100).all(|y| st.rows.contains_key(&y)), "requested rows must survive eviction");

            let before_global = CACHED_BYTES.load(Ordering::Relaxed);
            evict_rows(&core, &mut st, true);
            assert!(CACHED_BYTES.load(Ordering::Relaxed) <= before_global);
            let remaining = st.bytes;
            st.rows.clear();
            st.bytes = 0;
            sub_cached_bytes(remaining);
        }
        drop(core);
        assert!(CACHED_BYTES.load(Ordering::Relaxed) <= start_bytes.saturating_add(16 * 1024 * 1024), "concurrent test accounting leak");
    }
}
