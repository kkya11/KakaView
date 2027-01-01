//! 统一的原像素仓库：每张位图只有一个实例、唯一顺序解码线程写入分页共享内存。
//! 按需惰性启动填充（仅在放大到需要原像素瓦片时），瓦片只非阻塞读取已解码行。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use windows::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};

use crate::decode::FileKind;
use crate::paged_image::PagedRgba;

pub type StoreKey = (PathBuf, usize);
type FileStamp = crate::worker::FileStamp;

const MAX_STORE_BYTES: u64 = 2_000_000_000;
const MIN_RETAINED_BYTES: u64 = 256 * 1024 * 1024;
const MAX_RETAINED_BYTES_CAP: u64 = 1024 * 1024 * 1024;
const RETAINED_RAM_RATIO_PERCENT: u64 = 6;
const MIN_AVAIL_PHYS_BYTES: u64 = 2 * 1024 * 1024 * 1024;
const MAX_RETAINED_STORES: usize = 2;
const MAX_FILE_PROBES: usize = 32;

/// 位图静态探测信息：尺寸、EXIF 方向、CMYK 与 ICC 每个文件版本最多读取一次。
#[derive(Clone)]
pub(crate) struct FileProbe {
    pub stamp: Option<FileStamp>,
    pub raw_dims: (u32, u32),
    pub orientation: u16,
    pub is_cmyk: bool,
    pub supports_store_ext: bool,
    pub icc: Option<Vec<u8>>,
    pub color_mode: String,
    pub bit_depth: String,
}

impl FileProbe {
    pub(crate) fn oriented_dims(&self) -> (u32, u32) {
        if matches!(self.orientation, 5..=8) {
            (self.raw_dims.1, self.raw_dims.0)
        } else {
            self.raw_dims
        }
    }
}

fn probe_cache() -> &'static Mutex<HashMap<PathBuf, (u64, Arc<FileProbe>)>> {
    static C: OnceLock<Mutex<HashMap<PathBuf, (u64, Arc<FileProbe>)>>> = OnceLock::new();
    C.get_or_init(|| Mutex::new(HashMap::new()))
}

pub(crate) fn supports_store_ext(path: &Path) -> bool {
    path.extension()
        .and_then(|s| s.to_str())
        .map(|s| {
            matches!(
                s.to_ascii_lowercase().as_str(),
                "png" | "jpg" | "jpeg" | "bmp" | "webp" | "ico" | "tga" | "tif" | "tiff"
            )
        })
        .unwrap_or(false)
}

fn compute_file_probe(path: &Path) -> FileProbe {
    let stamp = file_stamp(path);
    let ext = path
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let check_color = matches!(ext.as_str(), "jpg" | "jpeg" | "tif" | "tiff");
    let mut raw_dims = (1920, 1080);
    let mut is_cmyk = false;
    let mut icc = None;
    let mut color_mode = "RGB 颜色".to_string();
    let mut bit_depth = "8 位/通道".to_string();

    if let Ok(r) = image::ImageReader::open(path).and_then(|r| r.with_guessed_format()) {
        if let Ok(mut d) = r.into_decoder() {
            use image::ImageDecoder as _;
            let dims = d.dimensions();
            if dims.0 > 0 && dims.1 > 0 {
                raw_dims = dims;
            }
            let ct = d.original_color_type();
            if check_color {
                is_cmyk = matches!(
                    ct,
                    image::ExtendedColorType::Cmyk8 | image::ExtendedColorType::Cmyk16
                );
            }
            let ch = ct.channel_count().max(1) as u16;
            bit_depth = format!("{} 位/通道", ct.bits_per_pixel() / ch);
            color_mode = match ct {
                image::ExtendedColorType::Cmyk8 | image::ExtendedColorType::Cmyk16 => "CMYK 颜色",
                image::ExtendedColorType::L8
                | image::ExtendedColorType::L16
                | image::ExtendedColorType::La8
                | image::ExtendedColorType::La16 => "灰度",
                _ => "RGB 颜色",
            }
            .to_string();
            icc = d.icc_profile().ok().flatten();
        }
    }
    let orientation = crate::exif_meta::exif_orientation(path);
    FileProbe {
        stamp,
        raw_dims,
        orientation,
        is_cmyk,
        supports_store_ext: supports_store_ext(path),
        icc,
        color_mode,
        bit_depth,
    }
}

pub(crate) fn file_probe(path: &Path) -> Arc<FileProbe> {
    file_probe_with_stamp(path, file_stamp(path))
}

fn file_probe_with_stamp(path: &Path, stamp: Option<FileStamp>) -> Arc<FileProbe> {
    if let Ok(mut map) = probe_cache().lock() {
        if let Some((tick, probe)) = map.get_mut(path)
            && probe.stamp == stamp
            && stamp.is_some()
        {
            *tick = next_seq();
            return Arc::clone(probe);
        }
    }

    let probe = Arc::new(compute_file_probe(path));
    if probe.stamp.is_some()
        && let Ok(mut map) = probe_cache().lock()
    {
        map.insert(path.to_path_buf(), (next_seq(), Arc::clone(&probe)));
        while map.len() > MAX_FILE_PROBES {
            let oldest_key = map
                .iter()
                .min_by_key(|(_, (tick, _))| *tick)
                .map(|(k, _)| k.clone());
            let Some(key) = oldest_key else { break };
            map.remove(&key);
        }
    }
    probe
}

pub struct PixelStore {
    pub width: u32,
    pub height: u32,
    pub icc: Option<Vec<u8>>,
    store_bytes: u64,
    paged: PagedRgba,
    cancelled: AtomicBool,
    last_used: AtomicU64,
    ready_notified: AtomicBool,
}

unsafe impl Send for PixelStore {}
unsafe impl Sync for PixelStore {}

struct StoreEntry {
    store: Arc<PixelStore>,
    stamp: Option<FileStamp>,
}

#[cfg(not(test))]
fn with_registry<T>(operation: impl FnOnce(&Mutex<HashMap<StoreKey, StoreEntry>>) -> T) -> T {
    static R: OnceLock<Mutex<HashMap<StoreKey, StoreEntry>>> = OnceLock::new();
    operation(R.get_or_init(|| Mutex::new(HashMap::new())))
}

#[cfg(test)]
fn with_registry<T>(operation: impl FnOnce(&Mutex<HashMap<StoreKey, StoreEntry>>) -> T) -> T {
    thread_local! {
        static R: Mutex<HashMap<StoreKey, StoreEntry>> = Mutex::new(HashMap::new());
    }
    R.with(operation)
}

fn next_seq() -> u64 {
    static SEQ: AtomicU64 = AtomicU64::new(1);
    SEQ.fetch_add(1, Ordering::Relaxed)
}

fn file_stamp(path: &Path) -> Option<FileStamp> {
    crate::worker::file_stamp(path)
}

pub(crate) fn retained_budget_for(total_phys: u64, avail_phys: u64) -> u64 {
    let ratio_budget = total_phys.saturating_mul(RETAINED_RAM_RATIO_PERCENT) / 100;
    let headroom = avail_phys.saturating_sub(MIN_AVAIL_PHYS_BYTES);
    ratio_budget
        .clamp(MIN_RETAINED_BYTES, MAX_RETAINED_BYTES_CAP)
        .min(headroom.max(MIN_RETAINED_BYTES / 2))
}

pub(crate) fn retained_budget() -> u64 {
    let mut status = MEMORYSTATUSEX {
        dwLength: std::mem::size_of::<MEMORYSTATUSEX>() as u32,
        ..Default::default()
    };
    if unsafe { GlobalMemoryStatusEx(&mut status) }.is_ok() {
        retained_budget_for(status.ullTotalPhys, status.ullAvailPhys)
    } else {
        retained_budget_for(8 * 1024 * 1024 * 1024, 8 * 1024 * 1024 * 1024)
    }
}

fn select_lru_victim_key(
    candidates: impl Iterator<Item = (StoreKey, u64, bool)>,
) -> Option<StoreKey> {
    let items: Vec<(StoreKey, u64, bool)> = candidates.collect();
    items
        .iter()
        .filter(|(_, _, shared)| !shared)
        .min_by_key(|(_, last_used, _)| *last_used)
        .or_else(|| items.iter().min_by_key(|(_, last_used, _)| *last_used))
        .map(|(k, _, _)| k.clone())
}

impl PixelStore {
    pub fn is_failed(&self) -> bool {
        self.paged.is_failed()
    }

    pub fn is_complete(&self) -> bool {
        self.paged.is_complete()
    }

    pub fn decoded_rows(&self) -> u64 {
        self.paged.decoded_rows()
    }

    pub fn store_bytes(&self) -> u64 {
        self.store_bytes
    }

    pub fn touch(&self) {
        self.last_used.store(next_seq(), Ordering::Relaxed);
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }

    pub fn request_cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
        self.paged.request_cancel();
    }

    pub fn read_region(&self, rect: [u32; 4], out: &mut [u8]) -> StoreReadResult {
        let [x, y, w, h] = rect;
        if self.cancelled.load(Ordering::Acquire) {
            return StoreReadResult::Cancelled;
        }
        if self.paged.is_failed() {
            return StoreReadResult::Failed;
        }
        if w == 0 || h == 0 || x.saturating_add(w) > self.width || y.saturating_add(h) > self.height
        {
            return StoreReadResult::Failed;
        }
        if self.decoded_rows() >= u64::from(y + h) {
            if self.paged.copy_region(x, y, w, h, out) {
                StoreReadResult::Ready
            } else {
                StoreReadResult::Failed
            }
        } else {
            StoreReadResult::Pending
        }
    }
}

pub enum StoreReadResult {
    Ready,
    Pending,
    Cancelled,
    Failed,
}

pub fn get_or_start(
    path: &Path,
    page: usize,
    kind: FileKind,
    lw: u32,
    lh: u32,
    on_wake: Arc<dyn Fn() + Send + Sync>,
) -> Option<Arc<PixelStore>> {
    get_or_start_with_probe(path, page, kind, lw, lh, on_wake, file_probe(path))
}

pub(crate) fn get_or_start_with_probe(
    path: &Path,
    page: usize,
    kind: FileKind,
    lw: u32,
    lh: u32,
    on_wake: Arc<dyn Fn() + Send + Sync>,
    probe: Arc<FileProbe>,
) -> Option<Arc<PixelStore>> {
    if lw == 0 || lh == 0 || kind != FileKind::Raster || !probe.supports_store_ext || probe.is_cmyk {
        return None;
    }
    let store_bytes = u64::from(lw) * u64::from(lh) * 4;
    if store_bytes > MAX_STORE_BYTES {
        return None;
    }
    let budget = retained_budget();
    if store_bytes > budget {
        return None;
    }
    let key: StoreKey = (path.to_path_buf(), page);
    let stamp = probe.stamp;
    let icc = probe.icc.clone();
    let orientation = probe.orientation;

    let mut victims: Vec<Arc<PixelStore>> = Vec::new();
    let (new_store, is_new) = with_registry(|registry| {
        let mut reg = registry.lock().ok()?;
        if let Some(e) = reg.get(&key) {
            if e.stamp == stamp
                && stamp.is_some()
                && !e.store.is_failed()
                && !e.store.cancelled.load(Ordering::Acquire)
            {
                e.store.touch();
                return Some((Arc::clone(&e.store), false));
            }
        }

        if let Some(old) = reg.remove(&key) {
            old.store.request_cancel();
            victims.push(old.store);
        }

        let mut total: u64 = reg.values().map(|e| e.store.store_bytes).sum();
        while reg.len() >= MAX_RETAINED_STORES || total.saturating_add(store_bytes) > budget {
            let victim_key = select_lru_victim_key(reg.iter().map(|(k, e)| {
                let lu = e.store.last_used.load(Ordering::Relaxed);
                (k.clone(), lu, Arc::strong_count(&e.store) > 1)
            }))?;
            let Some(old) = reg.remove(&victim_key) else {
                break;
            };
            total = total.saturating_sub(old.store.store_bytes);
            old.store.request_cancel();
            victims.push(old.store);
        }

        let paged = PagedRgba::allocate(lw, lh).ok()?;
        let store = Arc::new(PixelStore {
            width: lw,
            height: lh,
            icc,
            store_bytes,
            paged,
            cancelled: AtomicBool::new(false),
            last_used: AtomicU64::new(next_seq()),
            ready_notified: AtomicBool::new(false),
        });
        reg.insert(
            key.clone(),
            StoreEntry {
                store: Arc::clone(&store),
                stamp,
            },
        );
        Some((store, true))
    })?;
    drop_victims_async(victims);
    if !is_new {
        return Some(new_store);
    }

    let store_for_thread = Arc::clone(&new_store);
    let path_buf = path.to_path_buf();
    let last_wake = Mutex::new(std::time::Instant::now() - std::time::Duration::from_millis(500));
    let on_progress_wake = Arc::clone(&on_wake);
    let on_progress = move || {
        if let Ok(mut last) = last_wake.lock()
            && last.elapsed() >= std::time::Duration::from_millis(250)
        {
            *last = std::time::Instant::now();
            on_progress_wake();
        }
    };
    let spawned = thread::Builder::new()
        .name("kakaview-pixel-store".into())
        .spawn(move || {
            let cancelled = || store_for_thread.cancelled.load(Ordering::Acquire);
            let _ =
                store_for_thread
                    .paged
                    .fill_into(&path_buf, orientation, &cancelled, &on_progress);
            if store_for_thread.is_complete()
                && !store_for_thread
                    .ready_notified
                    .swap(true, Ordering::Relaxed)
            {
                on_wake();
            }
        });
    if spawned.is_err() {
        new_store.request_cancel();
    }
    Some(new_store)
}

pub fn lookup(path: &Path, page: usize) -> Option<Arc<PixelStore>> {
    let key: StoreKey = (path.to_path_buf(), page);
    with_registry(|registry| {
        let reg = registry.lock().ok()?;
        let entry = reg.get(&key)?;
        entry.store.touch();
        Some(Arc::clone(&entry.store))
    })
}

/// 仅当已有同一文件版本且已完整解码的仓库存在时返回（不触发任何新填充）。
pub fn lookup_complete(path: &Path, page: usize, stamp: Option<FileStamp>) -> Option<Arc<PixelStore>> {
    if stamp.is_none() {
        return None;
    }
    let key: StoreKey = (path.to_path_buf(), page);
    with_registry(|registry| {
        let reg = registry.lock().ok()?;
        let entry = reg.get(&key)?;
        if entry.stamp != stamp || !entry.store.is_complete() || entry.store.is_failed() {
            return None;
        }
        entry.store.touch();
        Some(Arc::clone(&entry.store))
    })
}

fn drop_victims_async(victims: Vec<Arc<PixelStore>>) {
    if victims.is_empty() {
        return;
    }
    let _ = thread::Builder::new()
        .name("kakaview-store-release".into())
        .spawn(move || {
            for v in victims {
                v.request_cancel();
                drop(v);
            }
        });
}

pub fn release_path(path: &Path) {
    let mut victims = Vec::new();
    with_registry(|registry| {
        if let Ok(mut reg) = registry.lock() {
            let keys: Vec<StoreKey> = reg.keys().filter(|(p, _)| p == path).cloned().collect();
            for k in keys {
                if let Some(e) = reg.remove(&k) {
                    e.store.request_cancel();
                    victims.push(e.store);
                }
            }
        }
    });
    drop_victims_async(victims);
}

pub(crate) fn release_probe(path: &Path) {
    if let Ok(mut map) = probe_cache().lock() {
        map.remove(path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dummy_store_entry(bytes: u64, last_used: u64) -> StoreEntry {
        let paged = PagedRgba::allocate(16, 16).unwrap();
        StoreEntry {
            store: Arc::new(PixelStore {
                width: 16,
                height: 16,
                icc: None,
                store_bytes: bytes,
                paged,
                cancelled: AtomicBool::new(false),
                last_used: AtomicU64::new(last_used),
                ready_notified: AtomicBool::new(false),
            }),
            stamp: Some((last_used as i128, 1)),
        }
    }

    #[test]
    fn dynamic_budget_respects_ratio_and_clamps() {
        let gib = 1024u64 * 1024 * 1024;
        // 8 GiB total, plenty free -> 6% = ~480 MiB (between 256 MiB min and 1 GiB cap)
        let b8 = retained_budget_for(8 * gib, 6 * gib);
        assert!(b8 >= 480 * 1024 * 1024 - 1024 * 1024 && b8 <= 512 * 1024 * 1024);
        // 4 GiB machine: 6% = ~240 MiB -> clamped to 256 MiB min
        assert_eq!(retained_budget_for(4 * gib, 3 * gib), MIN_RETAINED_BYTES);
        // 64 GiB machine: 6% = 3.84 GiB -> clamped to 1 GiB cap
        assert_eq!(retained_budget_for(64 * gib, 40 * gib), MAX_RETAINED_BYTES_CAP);
        // Low available memory (only 1 GiB free): budget shrinks below min for protection
        let low_avail = retained_budget_for(8 * gib, gib);
        assert!(low_avail < MIN_RETAINED_BYTES);
        // High pressure just above 2 GiB available cannot retain more than headroom
        let tight = retained_budget_for(16 * gib, MIN_AVAIL_PHYS_BYTES + 128 * 1024 * 1024);
        assert!(tight <= MIN_RETAINED_BYTES);
    }

    #[test]
    fn eviction_uses_smallest_last_used_not_insertion_seq_and_skips_shared() {
        with_registry(|registry| {
            let mut reg = registry.lock().unwrap();
            reg.clear();
            // Inserted first (seq=1) but touched recently (last_used=30)
            let e1 = dummy_store_entry(100, 1);
            e1.store.touch();
            e1.store.last_used.store(30, Ordering::Relaxed);
            // Inserted third (seq=3) but least recently used (last_used=10)
            let e3 = dummy_store_entry(100, 10);
            // Inserted second (seq=2) with last_used=20
            let e2 = dummy_store_entry(100, 20);
            let k1 = (PathBuf::from("recent-but-oldest-insert.png"), 0);
            let k2 = (PathBuf::from("mid.png"), 0);
            let k3 = (PathBuf::from("oldest-used.png"), 0);
            reg.insert(k1.clone(), e1);
            reg.insert(k2.clone(), e2);
            reg.insert(k3.clone(), e3);

            let pick = select_lru_victim_key(reg.iter().map(|(k, e)| {
                (k.clone(), e.store.last_used.load(Ordering::Relaxed), false)
            }));
            assert_eq!(pick, Some(k3.clone()), "LRU must pick smallest last_used, not insertion order");

            // Make k3 shared (held by a tile job) -> should skip it in favor of unshared k2
            let held = Arc::clone(&reg.get(&k3).unwrap().store);
            let pick_skip_shared = select_lru_victim_key(reg.iter().map(|(k, e)| {
                let shared = Arc::strong_count(&e.store) > 1;
                (k.clone(), e.store.last_used.load(Ordering::Relaxed), shared)
            }));
            assert_eq!(pick_skip_shared, Some(k2.clone()));
            drop(held);
            reg.clear();
        });
    }

    struct TestDir(PathBuf);

    impl TestDir {
        fn new(tag: &str) -> Self {
            static SEQ: AtomicU64 = AtomicU64::new(0);
            let n = SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "kv-ps-{tag}-{}-{n}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn file_probe_cached_and_validated_by_stamp() {
        let dir = TestDir::new("probe");
        let path = dir.0.join("probe.png");
        image::RgbaImage::from_pixel(24, 16, image::Rgba([10, 20, 30, 255]))
            .save(&path)
            .unwrap();
        release_probe(&path);
        let p1 = file_probe(&path);
        assert_eq!(p1.raw_dims, (24, 16));
        assert_eq!(p1.oriented_dims(), (24, 16));
        assert!(p1.supports_store_ext && !p1.is_cmyk);
        let p2 = file_probe(&path);
        assert!(Arc::ptr_eq(&p1, &p2), "unchanged stamp must reuse cached probe");
        release_probe(&path);
    }

    #[test]
    fn get_or_start_dedupes_and_fills_with_exact_pixels() {
        let dir = TestDir::new("store");
        let path = dir.0.join("store_card.png");
        image::RgbaImage::from_pixel(64, 48, image::Rgba([11, 22, 33, 255]))
            .save(&path)
            .unwrap();
        release_path(&path);
        let s1 = get_or_start(&path, 0, FileKind::Raster, 64, 48, Arc::new(|| {}))
            .expect("store supported");
        let s2 = get_or_start(&path, 0, FileKind::Raster, 64, 48, Arc::new(|| {})).unwrap();
        assert!(Arc::ptr_eq(&s1, &s2), "in-flight store must be reused, never restarted");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !s1.is_complete() && !s1.is_failed() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(s1.is_complete() && !s1.is_failed(), "fill failed: {:?}", s1.paged.error_message());
        let stamp = file_stamp(&path);
        let cached = lookup_complete(&path, 0, stamp).expect("complete store available");
        assert!(Arc::ptr_eq(&s1, &cached));
        let mut px = [0u8; 4];
        assert!(matches!(s1.read_region([1, 1, 1, 1], &mut px), StoreReadResult::Ready));
        assert_eq!(px, [11, 22, 33, 255]);
        drop(cached);
        drop(s2);
        drop(s1);
        release_path(&path);
    }
}
