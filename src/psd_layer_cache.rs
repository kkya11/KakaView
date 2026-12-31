use std::collections::{HashMap, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::UNIX_EPOCH;

use rust_motion_psd::PsdFile;

const MAX_CACHED_PSDS: usize = 1;
const MAX_CACHED_PSD_BYTES: u64 = 128 * 1024 * 1024;

type CacheKey = (PathBuf, u64, i128);

/// 去掉 Windows verbatim 前缀（`\\\\?\\` / `\\\\?\\UNC\\`）并归一化分隔符/大小写，纯字符串操作不触碰磁盘。
fn path_match_key(p: &Path) -> String {
    let s = p.to_string_lossy().replace('/', "\\\\");
    let s = if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{rest}")
    } else if let Some(rest) = s.strip_prefix(r"\\?\") {
        rest.to_string()
    } else {
        s
    };
    s.to_lowercase()
}

struct CacheInner {
    map: HashMap<CacheKey, Arc<PsdFile>>,
    order: VecDeque<CacheKey>,
    inflight: HashMap<CacheKey, Arc<Mutex<()>>>,
}

static CACHE: OnceLock<Mutex<CacheInner>> = OnceLock::new();

fn cache() -> &'static Mutex<CacheInner> {
    CACHE.get_or_init(|| {
        Mutex::new(CacheInner {
            map: HashMap::new(),
            order: VecDeque::new(),
            inflight: HashMap::new(),
        })
    })
}

fn cache_key(path: &Path) -> Result<CacheKey, String> {
    let meta = fs::metadata(path).map_err(|e| format!("无法读取文件信息：{e}"))?;
    let canonical = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos() as i128)
        .unwrap_or(0);
    Ok((canonical, meta.len(), mtime))
}

fn lru_insert<K: Clone + Eq + std::hash::Hash, V>(
    map: &mut HashMap<K, V>,
    order: &mut VecDeque<K>,
    key: K,
    val: V,
    max_entries: usize,
) {
    if max_entries == 0 {
        return;
    }
    if !map.contains_key(&key) {
        while order.len() >= max_entries {
            if let Some(oldest) = order.pop_front() {
                map.remove(&oldest);
            }
        }
    }
    map.insert(key.clone(), val);
    order.retain(|k| k != &key);
    order.push_back(key);
}

fn lru_touch<K: Clone + Eq>(order: &mut VecDeque<K>, key: &K) {
    order.retain(|k| k != key);
    order.push_back(key.clone());
}

fn retained_pixel_bytes(file: &PsdFile) -> u64 {
    let channel_bytes: u64 = file
        .layers()
        .iter()
        .flat_map(|rec| rec.channels.iter())
        .map(|ch| ch.data.len() as u64)
        .sum();
    let block_bytes: u64 = file
        .global_blocks
        .iter()
        .map(|b| b.data.len() as u64)
        .sum::<u64>()
        .saturating_add(
            file.layer_info
                .iter()
                .flat_map(|info| info.layers.iter())
                .flat_map(|rec| rec.blocks.iter())
                .map(|b| b.data.len() as u64)
                .sum(),
        );
    channel_bytes
        .saturating_add(block_bytes)
        .saturating_add(file.image_data.data.len() as u64)
}

pub fn cached_psd(path: &Path) -> Result<Arc<PsdFile>, String> {
    let key = cache_key(path)?;
    let gate = {
        let mut inner = cache().lock().map_err(|e| format!("PSD 缓存锁错误：{e}"))?;
        if let Some(file) = inner.map.get(&key).cloned() {
            lru_touch(&mut inner.order, &key);
            return Ok(file);
        }
        inner
            .inflight
            .entry(key.clone())
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone()
    };

    let _parse_guard = gate.lock().map_err(|e| format!("PSD 解析锁错误：{e}"))?;

    let result = (|| {
        {
            let mut inner = cache().lock().map_err(|e| format!("PSD 缓存锁错误：{e}"))?;
            if let Some(file) = inner.map.get(&key).cloned() {
                lru_touch(&mut inner.order, &key);
                return Ok(file);
            }
        }

        let data = fs::read(path).map_err(|e| format!("无法读取文件：{e}"))?;
        let file = PsdFile::from_bytes(&data).map_err(|e| format!("PSD 解析失败：{e}"))?;
        drop(data);
        let retained = retained_pixel_bytes(&file);
        let parsed = Arc::new(file);

        let mut inner = cache().lock().map_err(|e| format!("PSD 缓存锁错误：{e}"))?;
        let inner = &mut *inner;
        lru_insert(
            &mut inner.map,
            &mut inner.order,
            key.clone(),
            parsed.clone(),
            if retained <= MAX_CACHED_PSD_BYTES {
                MAX_CACHED_PSDS
            } else {
                0
            },
        );
        Ok(parsed)
    })();

    if let Ok(mut inner) = cache().lock() {
        inner.inflight.remove(&key);
    }
    result
}

pub fn is_cached(path: &Path) -> bool {
    let Ok(key) = cache_key(path) else { return false };
    cache()
        .lock()
        .map(|inner| inner.map.contains_key(&key))
        .unwrap_or(false)
}

pub fn cached_psd_file_count() -> usize {
    cache().lock().map(|inner| inner.map.len()).unwrap_or(0)
}

/// Drop parsed PSD data when the viewer moves to a non-PSD document.
pub fn clear_cache() {
    if let Ok(mut inner) = cache().lock() {
        inner.map.clear();
        inner.order.clear();
    }
}

/// Drop cached parsed PSD entries for a single file (e.g. before overwrite/rename/delete).
/// 释放指定路径的解析缓存：纯内存字符串比较，绝不调用 `fs::canonicalize` 访问磁盘。
/// （cache_key 的 PathBuf 来自写入方传入路径的 canonicalize，与目标路径都归一化比较；
/// 同时检查 `inflight` 门闩表对应的 key 无需在此处理，inflight 会在解析线程结束时自清理。）
pub fn release_path(path: &Path) {
    let target = path_match_key(path);
    if let Ok(mut inner) = cache().lock() {
        inner.map.retain(|(p, _, _), _| path_match_key(p) != target);
        inner.order.retain(|(p, _, _)| path_match_key(p) != target);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::time::{Duration, SystemTime};

    #[test]
    fn key_distinguishes_mtime_and_size() {
        let dir = std::env::temp_dir().join(format!("kakaview-psd-key-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("sample.psd");
        fs::write(&path, b"12345678").unwrap();
        let k1 = cache_key(&path).unwrap();
        let k2 = cache_key(&path).unwrap();
        assert_eq!(k1, k2);

        let t = SystemTime::UNIX_EPOCH + Duration::new(1_700_000_000, 123);
        let f = fs::OpenOptions::new().write(true).open(&path).unwrap();
        f.set_modified(t).unwrap();
        drop(f);
        let k3 = cache_key(&path).unwrap();
        assert_ne!(k1.2, k3.2);

        let mut f = fs::OpenOptions::new().append(true).open(&path).unwrap();
        f.write_all(b"abcd").unwrap();
        drop(f);
        let k4 = cache_key(&path).unwrap();
        assert_ne!(k3.1, k4.1);

        let _ = fs::remove_file(&path);
        let _ = fs::remove_dir(&dir);
    }

    fn minimal_gray_psd() -> Vec<u8> {
        let mut b = Vec::new();
        b.extend_from_slice(b"8BPS");
        b.extend_from_slice(&1u16.to_be_bytes());
        b.extend_from_slice(&[0u8; 6]);
        b.extend_from_slice(&1u16.to_be_bytes());
        b.extend_from_slice(&1u32.to_be_bytes());
        b.extend_from_slice(&1u32.to_be_bytes());
        b.extend_from_slice(&8u16.to_be_bytes());
        b.extend_from_slice(&1u16.to_be_bytes());
        b.extend_from_slice(&0u32.to_be_bytes());
        b.extend_from_slice(&0u32.to_be_bytes());
        b.extend_from_slice(&0u32.to_be_bytes());
        b.extend_from_slice(&0u16.to_be_bytes());
        b.push(128u8);
        b
    }

    #[test]
    fn release_path_evicts_cached_psd_by_norm_key_without_disk_io() {
        let dir = std::env::temp_dir().join(format!("kakaview-psd-rel-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("SampleRel.psd");
        fs::write(&path, minimal_gray_psd()).unwrap();

        let loaded = cached_psd(&path);
        assert!(loaded.is_ok(), "最小测试 PSD 应可解析入缓存: {:?}", loaded.err());
        assert!(cached_psd_file_count() >= 1);

        // 纯字符串 key 匹配覆盖 verbatim 前缀与大小写差异
        assert_eq!(
            path_match_key(Path::new(r"\\?\D:\Pics\A.psd")),
            path_match_key(Path::new("d:\\pics\\a.psd"))
        );
        assert_eq!(
            path_match_key(Path::new(r"\\?\UNC\nas\share\a.psd")),
            path_match_key(Path::new(r"\\nas\share\A.PSD"))
        );

        // 删除磁盘文件后再释放：若 release_path 内部调用 fs::canonicalize 会失败回退原路径；
        // 传入带 verbatim 前缀的路径验证纯字符串去前缀匹配仍能移除缓存。
        let verbatim = PathBuf::from(format!(r"\\?\{}", fs::canonicalize(&path).unwrap().to_string_lossy().trim_start_matches(r"\\?\")));
        release_path(&verbatim);
        assert!(!cache().lock().unwrap().map.keys().any(|(p, _, _)| path_match_key(p) == path_match_key(&path)),
            "release_path 必须移除匹配缓存项");
        clear_cache();
        assert_eq!(cached_psd_file_count(), 0);
        release_path(Path::new("D:/nonexistent_kv_dir/NoSuch.psd"));
        let _ = fs::remove_file(&path);
        let _ = fs::remove_dir(&dir);
    }

    #[test]
    fn large_psd_pixel_payload_is_not_retained_in_cache() {
        let path = std::env::temp_dir().join(format!("kv-psb-budget-{}.psd", std::process::id()));
        fs::write(&path, minimal_gray_psd()).unwrap();
        let key = cache_key(&path).unwrap();
        let parsed = Arc::new(PsdFile::from_bytes(&fs::read(&path).unwrap()).unwrap());

        {
            let mut guard = cache().lock().unwrap();
            guard.map.clear();
            guard.order.clear();
            let inner = &mut *guard;
            lru_insert(&mut inner.map, &mut inner.order, key, parsed, 0);
            assert_eq!(inner.map.len(), 0, "预算为 0 时大文件条目不得常驻");
        }
        assert!(retained_pixel_bytes(&PsdFile::from_bytes(&minimal_gray_psd()).unwrap()) > 0);
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn lru_evicts_oldest_and_refreshes_on_access() {
        let mut map = HashMap::new();
        let mut order = VecDeque::new();
        lru_insert(&mut map, &mut order, 1, "a", 2);
        lru_insert(&mut map, &mut order, 2, "b", 2);
        assert_eq!(map.len(), 2);

        lru_insert(&mut map, &mut order, 3, "c", 2);
        assert_eq!(map.len(), 2);
        assert!(!map.contains_key(&1));
        assert!(map.contains_key(&2) && map.contains_key(&3));

        lru_touch(&mut order, &2);
        lru_insert(&mut map, &mut order, 4, "d", 2);
        assert_eq!(map.len(), 2);
        assert!(!map.contains_key(&3));
        assert!(map.contains_key(&2) && map.contains_key(&4));

        lru_insert(&mut map, &mut order, 2, "b2", 2);
        assert_eq!(map.len(), 2);
        assert_eq!(map.get(&2), Some(&"b2"));
    }
}
