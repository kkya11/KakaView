//! 统一的原像素仓库：每张位图只有一个实例、唯一顺序解码线程写入分页共享内存。
//! 瓦片直接从已解码行复制像素（1:1 零缩放零重采样），绝不允许多个 worker 并发重开压缩流整图解码。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
#[cfg(not(test))]
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use crate::color_mgmt;
use crate::decode::FileKind;
use crate::paged_image::PagedRgba;

pub type StoreKey = (PathBuf, usize, Option<usize>);
type FileStamp = crate::worker::FileStamp;

const MAX_STORE_BYTES: u64 = 2_000_000_000;
const MAX_RETAINED_BYTES: u64 = 1_600_000_000;
const MAX_RETAINED_STORES: usize = 3;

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
    seq: u64,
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

pub fn is_cmyk_raster(path: &Path) -> bool {
    let ext = path
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if !matches!(ext.as_str(), "jpg" | "jpeg" | "tif" | "tiff") {
        return false;
    }
    image::ImageReader::open(path)
        .ok()
        .and_then(|r| r.with_guessed_format().ok())
        .and_then(|r| r.into_decoder().ok())
        .map(|d| {
            use image::ImageDecoder as _;
            matches!(
                d.original_color_type(),
                image::ExtendedColorType::Cmyk8 | image::ExtendedColorType::Cmyk16
            )
        })
        .unwrap_or(false)
}

pub fn supports_pixel_store(kind: FileKind, path: &Path, layer: Option<usize>) -> bool {
    if kind != FileKind::Raster || layer.is_some() {
        return false;
    }
    let ext_ok = path
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| {
            matches!(
                s.to_ascii_lowercase().as_str(),
                "png" | "jpg" | "jpeg" | "bmp" | "webp" | "ico" | "tga" | "tif" | "tiff"
            )
        })
        .unwrap_or(false);
    ext_ok && !is_cmyk_raster(path)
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

    pub fn request_cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
        self.paged.request_cancel();
    }

    pub fn error_message(&self) -> Option<String> {
        self.paged.error_message()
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

    pub fn wait_read_region(
        &self,
        rect: [u32; 4],
        out: &mut [u8],
        cancel: &dyn Fn() -> bool,
        timeout: Duration,
    ) -> StoreReadResult {
        let deadline = Instant::now() + timeout;
        loop {
            if cancel() {
                return StoreReadResult::Cancelled;
            }
            match self.read_region(rect, out) {
                StoreReadResult::Pending => {
                    if Instant::now() >= deadline {
                        return StoreReadResult::Pending;
                    }
                    thread::sleep(Duration::from_millis(2));
                }
                other => return other,
            }
        }
    }
}

pub enum StoreReadResult {
    Ready,
    Pending,
    Cancelled,
    Failed,
}

/// 获取（或首次创建并启动填充）该图片唯一的原像素仓库。
/// 已存在且文件未变更时直接复用正在进行的填充，绝不取消重启。
pub fn get_or_start(
    path: &Path,
    page: usize,
    layer: Option<usize>,
    kind: FileKind,
    lw: u32,
    lh: u32,
    on_wake: Arc<dyn Fn() + Send + Sync>,
) -> Option<Arc<PixelStore>> {
    if lw == 0 || lh == 0 || !supports_pixel_store(kind, path, layer) {
        return None;
    }
    let store_bytes = u64::from(lw) * u64::from(lh) * 4;
    if store_bytes > MAX_STORE_BYTES {
        return None;
    }
    let key: StoreKey = (path.to_path_buf(), page, layer);
    let stamp = file_stamp(path);

    if let Some(existing) = lookup(path, page, layer) {
        let same_stamp = with_registry(|registry| {
            let reg = registry.lock().ok()?;
            Some(
                reg.get(&key).and_then(|e| e.stamp).is_some()
                    && reg.get(&key).and_then(|e| e.stamp) == stamp,
            )
        })?;
        if same_stamp && !existing.is_failed() && !existing.cancelled.load(Ordering::Acquire) {
            existing.touch();
            return Some(existing);
        }
    }

    let mut victims: Vec<Arc<PixelStore>> = Vec::new();
    let new_store = with_registry(|registry| {
        let mut reg = registry.lock().ok()?;
        if let Some(old) = reg.remove(&key) {
            old.store.request_cancel();
            victims.push(old.store);
        }

        loop {
            let total: u64 = reg.values().map(|e| e.store.store_bytes).sum();
            if reg.len() < MAX_RETAINED_STORES
                && total.saturating_add(store_bytes) <= MAX_RETAINED_BYTES
            {
                break;
            }
            let oldest_key = reg
                .iter()
                .filter(|(k, _)| **k != key)
                .min_by_key(|(_, e)| e.seq)
                .map(|(k, _)| k.clone());
            match oldest_key {
                Some(ok) => {
                    if let Some(old) = reg.remove(&ok) {
                        old.store.request_cancel();
                        victims.push(old.store);
                    }
                }
                None => break,
            }
        }

        let paged = PagedRgba::allocate(lw, lh).ok()?;
        let icc = color_mgmt::path_icc_profile(path);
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
                seq: next_seq(),
            },
        );
        Some(store)
    })?;
    drop_victims_async(victims);

    let store_for_thread = Arc::clone(&new_store);
    let path_buf = path.to_path_buf();
    let orientation = crate::exif_meta::exif_orientation(path);
    let on_wake_progress = Arc::clone(&on_wake);
    let on_progress = move || {
        on_wake_progress();
    };
    thread::Builder::new()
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
        })
        .ok();

    Some(new_store)
}

pub fn lookup(path: &Path, page: usize, layer: Option<usize>) -> Option<Arc<PixelStore>> {
    let key: StoreKey = (path.to_path_buf(), page, layer);
    with_registry(|registry| {
        let reg = registry.lock().ok()?;
        let entry = reg.get(&key)?;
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
            let keys: Vec<StoreKey> = reg.keys().filter(|(p, _, _)| p == path).cloned().collect();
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
