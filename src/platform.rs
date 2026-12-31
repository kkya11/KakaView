//! 系统平台集成：OLE 文件拖出到 PS、回收站删除、打开方式、壁纸、剪贴板、系统打开。
use std::path::{Path, PathBuf};
use std::process::Command;

use image::RgbaImage;
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
use windows::core::PCWSTR;

pub fn open_url(url: &str) -> std::io::Result<()> {
    let operation: Vec<u16> = "open\0".encode_utf16().collect();
    let url: Vec<u16> = url.encode_utf16().chain(std::iter::once(0)).collect();
    let result = unsafe {
        ShellExecuteW(
            None,
            PCWSTR::from_raw(operation.as_ptr()),
            PCWSTR::from_raw(url.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        )
    };
    if result.0 as isize <= 32 {
        Err(std::io::Error::other("Windows 无法打开此链接"))
    } else {
        Ok(())
    }
}

pub fn open_file_default(path: &Path) -> Result<(), String> {
    if !path.exists() {
        return Err("文件已不存在".into());
    }
    let operation: Vec<u16> = "open\0".encode_utf16().collect();
    let file: Vec<u16> = path
        .as_os_str()
        .to_string_lossy()
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let result = unsafe {
        ShellExecuteW(
            None,
            PCWSTR::from_raw(operation.as_ptr()),
            PCWSTR::from_raw(file.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        )
    };
    if result.0 as isize <= 32 {
        Err("系统默认程序无法打开该文件".into())
    } else {
        Ok(())
    }
}

/// 去掉 canonicalize 产生的 `\\?\` 前缀，避免 Explorer 无法识别路径。
fn strip_verbatim_prefix(path: &Path) -> PathBuf {
    let s = path.to_string_lossy();
    if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
        PathBuf::from(format!(r"\\{rest}"))
    } else if let Some(rest) = s.strip_prefix(r"\\?\") {
        PathBuf::from(rest)
    } else {
        path.to_path_buf()
    }
}

pub fn reveal_in_folder(path: &Path) {
    if !path.exists() {
        return;
    }
    if path.is_dir() {
        let _ = Command::new("explorer.exe").arg(path).spawn();
        return;
    }
    let target = strip_verbatim_prefix(path);
    // lpParameters 原样传给 explorer.exe，确保是 /select,"C:\a b\c.jpg"（逗号后无空格、路径整体带引号）
    let params: Vec<u16> = format!("/select,\"{}\"", target.display())
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let exe: Vec<u16> = "explorer.exe"
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let result = unsafe {
        ShellExecuteW(
            None,
            PCWSTR::null(),
            PCWSTR::from_raw(exe.as_ptr()),
            PCWSTR::from_raw(params.as_ptr()),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        )
    };
    if result.0 as isize <= 32 {
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            let _ = Command::new("explorer.exe")
                .raw_arg(format!("/select,\"{}\"", target.display()))
                .spawn();
        }
    }
}

fn valid_photoshop_exe(p: PathBuf) -> Option<PathBuf> {
    let name_ok = p
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.eq_ignore_ascii_case("photoshop.exe"));
    if name_ok && p.is_file() {
        Some(p)
    } else {
        None
    }
}

fn photoshop_exe_from_command(cmd: &str) -> Option<PathBuf> {
    let s = cmd.trim();
    if s.is_empty() {
        return None;
    }
    let raw = if let Some(rest) = s.strip_prefix('"') {
        let end = rest.find('"').unwrap_or(rest.len());
        &rest[..end]
    } else if let Some(pos) = s.to_ascii_lowercase().find(".exe") {
        &s[..pos + 4]
    } else {
        s.split_whitespace().next().unwrap_or("")
    };
    let candidate = PathBuf::from(raw.trim().trim_matches('"'));
    if candidate
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.eq_ignore_ascii_case("photoshop.exe"))
    {
        Some(candidate)
    } else {
        None
    }
}

fn ps_version_number(name: &str) -> f64 {
    let t = name.trim();
    if let Ok(v) = t.parse::<f64>() {
        return v;
    }
    let mut last_num: Option<f64> = None;
    let mut cur = String::new();
    for ch in t.chars().chain(std::iter::once(' ')) {
        if ch.is_ascii_digit() {
            cur.push(ch);
        } else if !cur.is_empty() {
            last_num = cur.parse::<f64>().ok();
            cur.clear();
        }
    }
    last_num.unwrap_or(-1.0)
}

fn cmp_ps_version_desc(a: &str, b: &str) -> std::cmp::Ordering {
    ps_version_number(b)
        .partial_cmp(&ps_version_number(a))
        .unwrap_or(std::cmp::Ordering::Equal)
        .then_with(|| b.cmp(a))
}

#[cfg(windows)]
fn fixed_drive_adobe_roots(out: &mut Vec<PathBuf>) {
    use windows::Win32::Storage::FileSystem::{GetDriveTypeW, GetLogicalDrives};
    unsafe {
        let mask = GetLogicalDrives();
        for i in 0..26u32 {
            if mask & (1 << i) == 0 {
                continue;
            }
            let root = format!("{}:\\", (b'A' + i as u8) as char);
            let wide: Vec<u16> = root.encode_utf16().chain(std::iter::once(0)).collect();
            // 只扫描固定硬盘（3 = DRIVE_FIXED），避开空光驱、U 盘和网络盘导致的卡顿
            if GetDriveTypeW(PCWSTR::from_raw(wide.as_ptr())) != 3 {
                continue;
            }
            let r = PathBuf::from(&root);
            out.push(r.join("Adobe"));
            out.push(r.join("Program Files").join("Adobe"));
            out.push(r.join("Program Files (x86)").join("Adobe"));
        }
    }
}

pub fn photoshop_executable() -> Option<PathBuf> {
    use winreg::RegKey;
    use winreg::enums::{HKEY_CLASSES_ROOT, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE};

    // 0. 手动指定（绿色版或未写注册表的版本）：环境变量 KAKAVIEW_PHOTOSHOP_EXE
    if let Some(v) = std::env::var_os("KAKAVIEW_PHOTOSHOP_EXE") {
        let s = v.to_string_lossy();
        let t = s.trim().trim_matches('"');
        if !t.is_empty() {
            if let Some(p) = valid_photoshop_exe(PathBuf::from(t)) {
                return Some(p);
            }
        }
    }

    // 1. App Paths 注册表
    let app_path = r"SOFTWARE\Microsoft\Windows\CurrentVersion\App Paths\Photoshop.exe";
    for hive in [HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE] {
        if let Ok(key) = RegKey::predef(hive).open_subkey(app_path) {
            if let Ok(executable) = key.get_value::<String, _>("") {
                if let Some(exe) = photoshop_exe_from_command(&executable) {
                    if let Some(p) = valid_photoshop_exe(exe) {
                        return Some(p);
                    }
                }
            }
            if let Ok(dir) = key.get_value::<String, _>("Path") {
                let p = PathBuf::from(dir.trim().trim_matches('"')).join("Photoshop.exe");
                if let Some(p) = valid_photoshop_exe(p) {
                    return Some(p);
                }
            }
        }
    }

    // 2. Adobe Photoshop 版本注册项（按版本号从新到旧，避免多版本并存时开到旧版）
    for hive in [HKEY_LOCAL_MACHINE, HKEY_CURRENT_USER] {
        for root in [
            r"SOFTWARE\Adobe\Photoshop",
            r"SOFTWARE\WOW6432Node\Adobe\Photoshop",
        ] {
            if let Ok(base) = RegKey::predef(hive).open_subkey(root) {
                let mut subs: Vec<String> = base.enum_keys().flatten().collect();
                subs.sort_by(|a, b| cmp_ps_version_desc(a, b));
                for sub in subs {
                    if let Ok(k) = base.open_subkey(&sub) {
                        for val in ["ApplicationPath", "InstallPath"] {
                            if let Ok(dir) = k.get_value::<String, _>(val) {
                                let p = PathBuf::from(dir.trim().trim_matches('"'))
                                    .join("Photoshop.exe");
                                if let Some(p) = valid_photoshop_exe(p) {
                                    return Some(p);
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    // 3. 资源管理器“打开方式”里登记的 Photoshop.exe 命令（与 .psd 默认打开方式无关，不会指向本程序）
    for (hive, sub) in [
        (HKEY_CURRENT_USER, r"Software\Classes\Applications\Photoshop.exe\shell\open\command"),
        (HKEY_CLASSES_ROOT, r"Applications\Photoshop.exe\shell\open\command"),
    ] {
        if let Ok(key) = RegKey::predef(hive).open_subkey(sub) {
            if let Ok(cmd) = key.get_value::<String, _>("") {
                if let Some(exe) = photoshop_exe_from_command(&cmd) {
                    if let Some(p) = valid_photoshop_exe(exe) {
                        return Some(p);
                    }
                }
            }
        }
    }

    // 4. 常见安装目录与各固定盘 Adobe 目录浅扫描（支持任意盘符、任意 Photoshop 版本目录名）
    let mut roots = Vec::new();
    for key in ["PROGRAMFILES", "PROGRAMFILES(X86)", "ProgramW6432"] {
        if let Some(v) = std::env::var_os(key) {
            roots.push(PathBuf::from(v).join("Adobe"));
        }
    }
    roots.push(PathBuf::from(r"D:\Adobe"));
    roots.push(PathBuf::from(r"D:\Program Files\Adobe"));
    #[cfg(windows)]
    fixed_drive_adobe_roots(&mut roots);
    roots.sort();
    roots.dedup();

    let mut candidates: Vec<PathBuf> = Vec::new();
    for root in &roots {
        if let Ok(entries) = std::fs::read_dir(root) {
            for entry in entries.flatten() {
                let p = entry.path();
                let is_ps_dir = p
                    .file_name()
                    .and_then(|n| n.to_str())
                    .map(|n| n.to_ascii_lowercase().starts_with("adobe photoshop"))
                    .unwrap_or(false);
                if is_ps_dir {
                    let exe = p.join("Photoshop.exe");
                    if valid_photoshop_exe(exe.clone()).is_some() {
                        candidates.push(exe);
                    }
                }
            }
        }
    }
    candidates.sort_by(|a, b| {
        let an = a
            .parent()
            .and_then(|d| d.file_name())
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        let bn = b
            .parent()
            .and_then(|d| d.file_name())
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        cmp_ps_version_desc(&an, &bn)
    });
    candidates.into_iter().next()
}

pub fn open_in_photoshop(path: &Path) -> Result<(), String> {
    if !path.is_file() {
        return Err("文件不存在，无法发送到 Photoshop".into());
    }
    let executable = photoshop_executable().ok_or_else(|| {
        "没有找到 Photoshop。可先打开 Photoshop 再试，或把图片拖到桌面的 Photoshop 图标上。".to_owned()
    })?;
    Command::new(&executable)
        .arg(path)
        .spawn()
        .map(|_| ())
        .map_err(|error| format!("无法启动 Photoshop：{error}"))
}

/// 判断是否为粘贴板临时生成的图片（严格限定在 temp/kakaview-paste/paste-*）。
pub fn is_app_temp_image(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    if !name.starts_with("paste-") {
        return false;
    }
    let Some(parent) = path.parent() else {
        return false;
    };
    let expected = std::env::temp_dir().join("kakaview-paste");
    normalized_path_key(parent) == normalized_path_key(&expected)
}

fn normalized_path_key(p: &Path) -> String {
    let abs = p.canonicalize().unwrap_or_else(|_| {
        std::path::absolute(p).unwrap_or_else(|_| p.to_path_buf())
    });
    let mut s = strip_verbatim_prefix(&abs)
        .to_string_lossy()
        .replace('/', "\\");
    while s.len() > 3 && s.ends_with('\\') {
        s.pop();
    }
    s.to_lowercase()
}

/// 移入 Windows 回收站（可在回收站还原）。
pub fn move_to_recycle_bin(path: &Path) -> Result<(), String> {
    use windows::Win32::UI::Shell::{
        FO_DELETE, FOF_ALLOWUNDO, FOF_NOCONFIRMATION, FOF_NOERRORUI, FOF_SILENT, SHFILEOPSTRUCTW,
        SHFileOperationW,
    };
    if !path.exists() {
        return Err("文件已不存在，无需删除".into());
    }
    if path.parent().is_none() {
        return Err("不能删除磁盘根目录".into());
    }
    // SHFileOperation 要求以双 NUL 结尾的宽字符串
    let clean_path = strip_verbatim_prefix(path);
    let mut from: Vec<u16> = clean_path.as_os_str().to_string_lossy().encode_utf16().collect();
    from.push(0);
    from.push(0);
    let mut op = SHFILEOPSTRUCTW {
        hwnd: windows::Win32::Foundation::HWND::default(),
        wFunc: FO_DELETE,
        pFrom: windows::core::PCWSTR(from.as_ptr()),
        pTo: windows::core::PCWSTR::null(),
        fFlags: (FOF_ALLOWUNDO | FOF_NOCONFIRMATION | FOF_NOERRORUI | FOF_SILENT).0 as u16,
        fAnyOperationsAborted: windows::core::BOOL(0),
        hNameMappings: std::ptr::null_mut(),
        lpszProgressTitle: windows::core::PCWSTR::null(),
    };
    let rc = unsafe { SHFileOperationW(&mut op) };
    if rc == 0 && !op.fAnyOperationsAborted.as_bool() {
        return Ok(());
    }
    if op.fAnyOperationsAborted.as_bool() {
        return Err("移入回收站已被取消".into());
    }
    let detail = match rc as u32 {
        0x80070005 | 0x00000005 | 0x00000078 => "权限不足或被其他程序拒绝访问".to_string(),
        0x80070020 | 0x00000020 => "文件正被其他程序占用".to_string(),
        0x80070002 | 0x00000002 => "找不到该文件".to_string(),
        0x80070003 | 0x00000003 => "文件路径无效".to_string(),
        0x0000007C => "系统不支持删除此位置的文件".to_string(),
        0x00000075 => "操作已被取消".to_string(),
        _ => std::io::Error::from_raw_os_error((rc as u32 & 0xFFFF) as i32).to_string(),
    };
    Err(format!("移入回收站失败：{detail}（错误码 0x{:08X}）", rc as u32))
}

/// `move_to_recycle_bin` 的语义化别名，供需要显式区分“移入回收站/永久删除”的调用方使用。
pub fn move_path_to_trash(path: &Path) -> Result<(), String> {
    move_to_recycle_bin(path)
}

fn recycle_path_key(p: &Path) -> String {
    let abs = if p.is_absolute() {
        p.to_path_buf()
    } else {
        std::path::absolute(p).unwrap_or_else(|_| p.to_path_buf())
    };
    let clean = strip_verbatim_prefix(&abs);
    let mut s = clean.to_string_lossy().replace('/', "\\").to_lowercase();
    while s.len() > 3 && s.ends_with('\\') {
        s.pop();
    }
    s
}

fn parse_recycle_info_path(data: &[u8]) -> Option<PathBuf> {
    if data.len() < 28 {
        return None;
    }
    let version = u32::from_le_bytes(data[0..4].try_into().ok()?);
    let wide: Vec<u16> = if version == 2 {
        let chars = u32::from_le_bytes(data[24..28].try_into().ok()?) as usize;
        if chars == 0 || chars > 32_768 || chars > (data.len() - 28) / 2 {
            return None;
        }
        data[28..28 + chars * 2]
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect()
    } else if version == 1 {
        if data.len() < 24 + 520 {
            return None;
        }
        data[24..24 + 520]
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect()
    } else {
        return None;
    };
    let end = wide.iter().position(|&c| c == 0).unwrap_or(wide.len());
    if end == 0 {
        return None;
    }
    let s = String::from_utf16(&wide[..end]).ok()?;
    Some(PathBuf::from(s))
}

// $I 头部偏移 16..24 为删除时间 FILETIME（100ns 间隔，小端 u64），可直接比较大小。
fn parse_recycle_deleted_filetime(data: &[u8]) -> Option<u64> {
    if data.len() < 24 {
        return None;
    }
    Some(u64::from_le_bytes(data[16..24].try_into().ok()?))
}

fn restore_recycle_item(r_path: &Path, target: &Path) -> bool {
    if std::fs::rename(r_path, target).is_ok() {
        return true;
    }
    let expected_len = std::fs::metadata(r_path).map(|m| m.len()).unwrap_or(0);
    let parent = target
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    static COPY_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let seq = COPY_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp_path = parent.join(format!(
        ".kv-undo-{}-{}-{}.tmp",
        std::process::id(),
        nanos,
        seq
    ));
    let copied_ok = (|| -> bool {
        let mut src = match std::fs::File::open(r_path) {
            Ok(f) => f,
            Err(_) => return false,
        };
        let mut dst = match std::fs::File::create(&tmp_path) {
            Ok(f) => f,
            Err(_) => return false,
        };
        if std::io::copy(&mut src, &mut dst).is_err() {
            return false;
        }
        if std::io::Write::flush(&mut dst).is_err() {
            return false;
        }
        if dst.sync_all().is_err() {
            return false;
        }
        drop(dst);
        if std::fs::metadata(&tmp_path).map(|m| m.len() != expected_len).unwrap_or(true) {
            return false;
        }
        std::fs::rename(&tmp_path, target).is_ok()
    })();
    if copied_ok {
        let _ = std::fs::remove_file(r_path);
        true
    } else {
        let _ = std::fs::remove_file(&tmp_path);
        false
    }
}

/// 从 Windows 回收站还原指定原始路径的文件，返回成功还原的数量。
/// 全部未找到时返回 `Err`，部分成功返回 `Ok(已还原数量)`。
pub fn undo_last_recycle_restore(original_paths: &[std::path::PathBuf]) -> Result<usize, String> {
    use std::collections::{HashMap, HashSet};
    use windows::Win32::Storage::FileSystem::GetDriveTypeW;
    use windows::Win32::UI::Shell::{SHCNE_DELETE, SHCNF_FLUSH, SHCNF_PATHW, SHChangeNotify};

    const NOT_FOUND_ERR: &str =
        "未能从系统回收站定位原文件（可能已被清空或清理），请打开系统回收站手动还原";

    if original_paths.is_empty() {
        return Err(NOT_FOUND_ERR.to_string());
    }

    let mut targets: HashMap<String, PathBuf> = HashMap::new();
    for p in original_paths {
        targets.entry(recycle_path_key(p)).or_insert_with(|| {
            let abs = std::path::absolute(p).unwrap_or_else(|_| p.clone());
            strip_verbatim_prefix(&abs)
        });
    }
    let mut handled: HashSet<String> = HashSet::new();
    let mut restored = 0usize;
    let mut best_candidates: HashMap<String, (u64, PathBuf, PathBuf)> = HashMap::new();

    for letter in b'A'..=b'Z' {
        let root_str = format!("{}:\\", letter as char);
        let root_wide: Vec<u16> = root_str.encode_utf16().chain(std::iter::once(0)).collect();
        let drive_type = unsafe { GetDriveTypeW(PCWSTR(root_wide.as_ptr())) };
        if drive_type != 3 {
            continue;
        }
        let recycle_root = PathBuf::from(&root_str).join("$Recycle.Bin");
        let Ok(sid_dirs) = std::fs::read_dir(&recycle_root) else {
            continue;
        };
        for sid_entry in sid_dirs.flatten() {
            let sid_dir = sid_entry.path();
            if !sid_entry.file_type().map(|ft| ft.is_dir()).unwrap_or(false) {
                continue;
            }
            let Ok(entries) = std::fs::read_dir(&sid_dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let name = entry.file_name();
                let name_str = name.to_string_lossy();
                if !name_str.starts_with("$I") || name_str.len() <= 2 {
                    continue;
                }
                let info_path = entry.path();
                let Ok(data) = std::fs::read(&info_path) else {
                    continue;
                };
                let Some(orig_path) = parse_recycle_info_path(&data) else {
                    continue;
                };
                let key = recycle_path_key(&orig_path);
                if handled.contains(&key) || !targets.contains_key(&key) {
                    continue;
                }
                let Some(deleted_ft) = parse_recycle_deleted_filetime(&data) else {
                    continue;
                };
                let r_path = sid_dir.join(format!("$R{}", &name_str[2..]));
                let Ok(r_meta) = std::fs::symlink_metadata(&r_path) else {
                    continue;
                };
                if !r_meta.is_file() {
                    continue;
                }
                match best_candidates.get(&key) {
                    Some((best_ft, _, _)) if *best_ft >= deleted_ft => {}
                    _ => {
                        best_candidates.insert(key, (deleted_ft, info_path, r_path));
                    }
                }
            }
        }
    }

    let found_candidates = !best_candidates.is_empty();
    for (key, (_, info_path, r_path)) in best_candidates {
        if restored >= targets.len() {
            break;
        }
        if handled.contains(&key) {
            continue;
        }
        let Some(target) = targets.get(&key) else {
            continue;
        };
        if target.exists() {
            handled.insert(key.clone());
            continue;
        }
        if let Some(parent) = target.parent() {
            if std::fs::create_dir_all(parent).is_err() {
                continue;
            }
        }
        if !restore_recycle_item(&r_path, target) {
            continue;
        }
        let _ = std::fs::remove_file(&info_path);

        let r_wide: Vec<u16> = r_path
            .as_os_str()
            .to_string_lossy()
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        unsafe {
            SHChangeNotify(
                SHCNE_DELETE,
                SHCNF_PATHW | SHCNF_FLUSH,
                Some(r_wide.as_ptr().cast::<std::ffi::c_void>()),
                None,
            );
        }
        handled.insert(key);
        restored += 1;
    }

    if restored == 0 {
        if found_candidates {
            Err("找到回收站记录，但还原文件失败（可能被占用、权限不足或磁盘空间不足）".to_string())
        } else {
            Err(NOT_FOUND_ERR.to_string())
        }
    } else {
        Ok(restored)
    }
}

/// 弹出 Windows 原生“打开方式”选择器（OAIF_EXEC：交给系统官方流程执行所选应用并处理「始终」偏好）。
pub fn open_with_dialog(path: &Path) -> Result<(), String> {
    use windows::Win32::UI::Shell::{OAIF_EXEC, OPENASINFO, SHOpenWithDialog};
    if !path.is_file() {
        return Err("文件不存在".into());
    }
    let wide: Vec<u16> = path
        .as_os_str()
        .to_string_lossy()
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let info = OPENASINFO {
        pcszFile: windows::core::PCWSTR(wide.as_ptr()),
        pcszClass: windows::core::PCWSTR::null(),
        oaifInFlags: OAIF_EXEC,
    };
    if let Err(e) = unsafe { SHOpenWithDialog(None, &info) } {
        if e.code().0 as u32 != 0x8007_04C7 {
            return Err(format!("无法打开“打开方式”对话框：{e}"));
        }
    }
    Ok(())
}

/// 弹出 Windows 文件属性对话框。
pub fn show_file_properties(path: &Path) -> Result<(), String> {
    use windows::Win32::UI::Shell::{SHOP_FILEPATH, SHObjectProperties};
    if !path.exists() {
        return Err("文件已不存在".into());
    }
    let target = strip_verbatim_prefix(path);
    let wide: Vec<u16> = target
        .as_os_str()
        .to_string_lossy()
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let verb: Vec<u16> = "properties"
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let result = unsafe {
        ShellExecuteW(
            None,
            PCWSTR::from_raw(verb.as_ptr()),
            PCWSTR::from_raw(wide.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        )
    };
    if result.0 as isize > 32 {
        return Ok(());
    }
    if unsafe { SHObjectProperties(None, SHOP_FILEPATH, PCWSTR(wide.as_ptr()), PCWSTR::null()) }.as_bool()
    {
        Ok(())
    } else {
        Err("无法打开文件属性对话框".into())
    }
}

/// 设为桌面壁纸（非 BMP 写入私有目录固定 BMP；BMP 原图直接设置）。
pub fn set_as_wallpaper(path: &Path) -> Result<(), String> {
    use windows::Win32::UI::WindowsAndMessaging::{
        SPI_SETDESKWALLPAPER, SPIF_SENDCHANGE, SPIF_UPDATEINIFILE, SystemParametersInfoW,
    };
    if !path.is_file() {
        return Err("文件不存在".into());
    }
    let is_bmp = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.eq_ignore_ascii_case("bmp"))
        .unwrap_or(false);
    let src: PathBuf = if is_bmp {
        path.to_path_buf()
    } else {
        let dir = std::env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir)
            .join("KakaView")
            .join("wallpaper");
        std::fs::create_dir_all(&dir).map_err(|e| format!("无法创建壁纸缓存目录：{e}"))?;
        let bmp_path = dir.join("current-wallpaper.bmp");
        // 走统一解码器（已处理 EXIF 转正），PSD / AI / PDF / SVG 也能直接设为壁纸
        let d = crate::decode::decode_any(path, 0, true)
            .map_err(|e| format!("读取图片用于壁纸失败：{e}"))?;
        let rgba = &*d.rgba;
        let mut rgb = image::RgbImage::new(rgba.width(), rgba.height());
        for (dst, src) in rgb.pixels_mut().zip(rgba.pixels()) {
            let a = src[3] as u32;
            let inv_a = 255 - a;
            let blend = |c: u8| ((c as u32 * a + 255 * inv_a + 127) / 255) as u8;
            *dst = image::Rgb([blend(src[0]), blend(src[1]), blend(src[2])]);
        }
        rgb.save(&bmp_path)
            .map_err(|e| format!("准备壁纸图片失败：{e}"))?;
        bmp_path
    };
    let mut wide: Vec<u16> = src.as_os_str().to_string_lossy().encode_utf16().collect();
    wide.push(0);
    unsafe {
        SystemParametersInfoW(
            SPI_SETDESKWALLPAPER,
            0,
            Some(wide.as_mut_ptr() as *mut std::ffi::c_void),
            SPIF_UPDATEINIFILE | SPIF_SENDCHANGE,
        )
    }
    .map_err(|e| format!("设置壁纸失败：{e}"))
}

pub fn copy_text_to_clipboard(text: &str) -> Result<(), String> {
    let mut cb = arboard::Clipboard::new().map_err(|e| format!("无法访问剪贴板：{e}"))?;
    cb.set()
        .text(text.to_string())
        .map_err(|e| format!("复制文本失败：{e}"))
}

pub fn copy_image_to_clipboard(rgba: &[u8], width: usize, height: usize) -> Result<(), String> {
    #[cfg(target_os = "windows")]
    {
        use image::RgbaImage;
        let raw = rgba.to_vec();
        let img = RgbaImage::from_raw(width as u32, height as u32, raw)
            .ok_or_else(|| "图片尺寸与像素缓冲不匹配".to_string())?;
        // 原生写三种格式：PNG（懂 PNG 的软件保留 alpha）、CF_DIBV5（带 AlphaMask）、白底合成 CF_DIB。
        // 不用 arboard 的默认写法是因为它只写 CF_DIBV5，Windows 自动补出的 CF_DIB 是不透明的，
        // Photoshop 的 Ctrl+V 优先拿 CF_DIB 就会把透明像素贴成实黑块。
        let dib_white = build_dib_white(&img);
        let dib_v5 = build_dib_v5(&img);
        let png_bytes = {
            let mut buf = Vec::new();
            image::DynamicImage::ImageRgba8(img.clone())
                .write_to(&mut std::io::Cursor::new(&mut buf), image::ImageFormat::Png)
                .map_err(|e| format!("PNG 编码失败：{e}"))?;
            buf
        };

        {
            use windows::Win32::System::DataExchange::{
                CloseClipboard, EmptyClipboard, OpenClipboard, RegisterClipboardFormatW,
                SetClipboardData,
            };
            use windows::Win32::System::Memory::{
                GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock,
            };
            use windows::Win32::System::Ole::CF_DIBV5;
            use windows::core::PCWSTR;

            fn put_hg(cf: u32, bytes: &[u8]) -> windows::core::Result<()> {
                let hg = unsafe { GlobalAlloc(GMEM_MOVEABLE, bytes.len().max(1))? };
                let p = unsafe { GlobalLock(hg) }.cast::<u8>();
                if p.is_null() {
                    return Err(windows::core::Error::from_hresult(
                        windows::Win32::Foundation::E_OUTOFMEMORY,
                    ));
                }
                unsafe {
                    std::ptr::copy_nonoverlapping(bytes.as_ptr(), p, bytes.len());
                    let _ = GlobalUnlock(hg);
                }
                unsafe { SetClipboardData(cf, Some(windows::Win32::Foundation::HANDLE(hg.0))) }?;
                Ok(())
            }

            if unsafe { OpenClipboard(None) }.is_err() {
                return Err("无法打开系统剪贴板".into());
            }
            let res = (|| {
                unsafe { EmptyClipboard() }?;
                let png_name: Vec<u16> = "PNG".encode_utf16().chain(std::iter::once(0)).collect();
                let cf_png = unsafe { RegisterClipboardFormatW(PCWSTR(png_name.as_ptr())) };
                if cf_png != 0 {
                    put_hg(cf_png as u32, &png_bytes)?;
                }
                put_hg(CF_DIBV5.0 as u32, &dib_v5)?;
                put_hg(8u32, &dib_white)?; // CF_DIB（白底合成兜底，避免系统自动生成的黑底 CF_DIB）
                Ok(())
            })();
            let _ = unsafe { CloseClipboard() };
            return res.map_err(|e: windows::core::Error| format!("写入剪贴板失败：{e}"));
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        let mut cb = arboard::Clipboard::new().map_err(|e| format!("无法访问剪贴板：{e}"))?;
        let img = arboard::ImageData {
            width,
            height,
            bytes: std::borrow::Cow::Borrowed(rgba),
        };
        cb.set()
            .image(img)
            .map_err(|e| format!("复制图片失败：{e}"))
    }
}

/// 40 字节 BITMAPINFOHEADER（BI_RGB）+ 白底合成 32bpp BGRA：任何只读 CF_DIB 的软件都不会把透明区画成黑块。
fn build_dib_white(img: &image::RgbaImage) -> Vec<u8> {
    let (w, h) = (img.width(), img.height());
    let mut out = Vec::with_capacity(40 + (w * h * 4) as usize);
    out.extend_from_slice(&40u32.to_le_bytes());
    out.extend_from_slice(&(w as i32).to_le_bytes());
    out.extend_from_slice(&(h as i32).to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&32u16.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes()); // BI_RGB
    out.extend_from_slice(&(w * h * 4).to_le_bytes());
    out.extend_from_slice(&2835i32.to_le_bytes());
    out.extend_from_slice(&2835i32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    for y in (0..h).rev() {
        for x in 0..w {
            let p = img.get_pixel(x, y);
            let a = p[3] as u32;
            let inv = 255 - a;
            out.push(((p[2] as u32 * a + 255 * inv) / 255) as u8);
            out.push(((p[1] as u32 * a + 255 * inv) / 255) as u8);
            out.push(((p[0] as u32 * a + 255 * inv) / 255) as u8);
            out.push(255);
        }
    }
    out
}

/// 124 字节 BITMAPV5HEADER（BI_BITFIELDS + AlphaMask + sRGB）+ 顶向下 32bpp BGRA。
fn build_dib_v5(img: &image::RgbaImage) -> Vec<u8> {
    #[cfg(target_os = "windows")]
    {
        use windows::Win32::Graphics::Gdi::{BI_BITFIELDS, BITMAPV5HEADER};
        let (w, h) = (img.width(), img.height());
        let hdr = BITMAPV5HEADER {
            bV5Size: std::mem::size_of::<BITMAPV5HEADER>() as u32,
            bV5Width: w as i32,
            bV5Height: -(h as i32),
            bV5Planes: 1,
            bV5BitCount: 32,
            bV5Compression: BI_BITFIELDS,
            bV5SizeImage: w * h * 4,
            bV5XPelsPerMeter: 2835,
            bV5YPelsPerMeter: 2835,
            bV5ClrUsed: 0,
            bV5ClrImportant: 0,
            bV5RedMask: 0x00FF_0000,
            bV5GreenMask: 0x0000_FF00,
            bV5BlueMask: 0x0000_00FF,
            bV5AlphaMask: 0xFF00_0000,
            bV5CSType: 0x7352_4742,
            bV5Endpoints: Default::default(),
            bV5GammaRed: 0,
            bV5GammaGreen: 0,
            bV5GammaBlue: 0,
            bV5Intent: 4,
            bV5ProfileData: 0,
            bV5ProfileSize: 0,
            bV5Reserved: 0,
        };
        let mut out = Vec::with_capacity(124 + (w * h * 4) as usize);
        unsafe {
            let p = std::ptr::from_ref(&hdr).cast::<u8>();
            out.extend_from_slice(std::slice::from_raw_parts(
                p,
                std::mem::size_of::<BITMAPV5HEADER>(),
            ));
        }
        for px in img.pixels() {
            out.push(px[2]);
            out.push(px[1]);
            out.push(px[0]);
            out.push(px[3]);
        }
        return out;
    }
    #[cfg(not(target_os = "windows"))]
    {
        let mut out = Vec::with_capacity(124 + img.len());
        for px in img.pixels() {
            out.push(px[2]);
            out.push(px[1]);
            out.push(px[0]);
            out.push(px[3]);
        }
        out
    }
}

/// 带透明蒙版（/SMask）的单页 PDF：Photoshop 拖放候选中 PDF 排在 CF_DIB 之前，/SMask 完整保留透明通道。
fn build_pdf_smask(img: &image::RgbaImage) -> Vec<u8> {
    let (w, h) = (img.width(), img.height());
    let n = (w as usize) * (h as usize);
    let mut rgb = Vec::with_capacity(n * 3);
    let mut alpha = Vec::with_capacity(n);
    let has_transparency = img.pixels().any(|p| p[3] < 255);
    for p in img.pixels() {
        rgb.extend_from_slice(&[p[0], p[1], p[2]]);
        alpha.push(p[3]);
    }
    let content = format!("q\n{w} 0 0 {h} 0 0 cm\n/Im0 Do\nQ\n");

    let mut obj4 = format!(
        "4 0 obj\n<< /Type /XObject /Subtype /Image /Width {w} /Height {h} /ColorSpace /DeviceRGB /BitsPerComponent 8 /Length {}",
        rgb.len()
    ).into_bytes();
    if has_transparency {
        obj4.extend_from_slice(b" /SMask 5 0 R >>\nstream\n");
    } else {
        obj4.extend_from_slice(b" >>\nstream\n");
    }
    obj4.extend_from_slice(&rgb);
    obj4.extend_from_slice(b"\nendstream\nendobj\n");

    let mut objs: Vec<Vec<u8>> = vec![
        b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n".to_vec(),
        b"2 0 obj\n<< /Type /Pages /Kids [3 0 R] /Count 1 >>\nendobj\n".to_vec(),
        format!("3 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 {w} {h}] /Resources << /XObject << /Im0 4 0 R >> >> /Contents 6 0 R >>\nendobj\n").into_bytes(),
        obj4,
    ];
    if has_transparency {
        let mut o5 = format!(
            "5 0 obj\n<< /Type /XObject /Subtype /Image /Width {w} /Height {h} /ColorSpace /DeviceGray /BitsPerComponent 8 /Length {} >>\nstream\n",
            alpha.len()
        ).into_bytes();
        o5.extend_from_slice(&alpha);
        o5.extend_from_slice(b"\nendstream\nendobj\n");
        objs.push(o5);
    } else {
        objs.push(b"5 0 obj\n<< >>\nendobj\n".to_vec());
    }
    let mut o6 = format!("6 0 obj\n<< /Length {} >>\nstream\n", content.len()).into_bytes();
    o6.extend_from_slice(content.as_bytes());
    o6.extend_from_slice(b"endstream\nendobj\n");
    objs.push(o6);

    let mut out: Vec<u8> = b"%PDF-1.4\n%\xe2\xe3\xcf\xd3\n".to_vec();
    let mut offsets = Vec::with_capacity(objs.len());
    for body in &objs {
        offsets.push(out.len());
        out.extend_from_slice(body);
    }
    let xref_pos = out.len();
    let total = objs.len() + 1;
    out.extend_from_slice(format!("xref\n0 {total}\n0000000000 65535 f \n").as_bytes());
    for off in &offsets {
        out.extend_from_slice(format!("{off:010} 00000 n \n").as_bytes());
    }
    out.extend_from_slice(
        format!("trailer\n<< /Size {total} /Root 1 0 R >>\nstartxref\n{xref_pos}\n%%EOF\n")
            .as_bytes(),
    );
    out
}

pub fn copy_file_to_clipboard(path: &Path) -> Result<(), String> {
    let mut cb = arboard::Clipboard::new().map_err(|e| format!("无法访问剪贴板：{e}"))?;
    cb.set()
        .file_list(&[path])
        .map_err(|e| format!("复制文件失败：{e}"))
}

/// 将多个文件以 CF_HDROP（DROPFILES + 双 NUL 结尾宽字符串列表）写入系统剪贴板。
pub fn copy_files_to_clipboard(paths: &[std::path::PathBuf]) -> Result<(), String> {
    use std::os::windows::ffi::OsStrExt;
    use windows::core::BOOL;
    use windows::Win32::Foundation::{HANDLE, POINT};
    use windows::Win32::System::DataExchange::{
        CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
    };
    use windows::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock};
    use windows::Win32::System::Ole::CF_HDROP;
    use windows::Win32::UI::Shell::DROPFILES;

    if paths.is_empty() {
        return Err("没有可复制的文件".into());
    }

    let mut file_list: Vec<u16> = Vec::new();
    for p in paths {
        let clean = strip_verbatim_prefix(p);
        let mut wide: Vec<u16> = clean.as_os_str().encode_wide().collect();
        if wide.is_empty() || wide.contains(&0) {
            return Err("文件路径为空或包含无效的 NUL 字符".into());
        }
        file_list.append(&mut wide);
        file_list.push(0);
    }
    file_list.push(0);

    let header_size = std::mem::size_of::<DROPFILES>();
    let total_bytes = header_size + file_list.len() * std::mem::size_of::<u16>();
    let dropfiles = DROPFILES {
        pFiles: header_size as u32,
        pt: POINT { x: 0, y: 0 },
        fNC: BOOL(0),
        fWide: BOOL(1),
    };

    unsafe {
        let hg = GlobalAlloc(GMEM_MOVEABLE, total_bytes)
            .map_err(|e| format!("分配剪贴板内存失败：{e}"))?;
        let data_ptr = GlobalLock(hg).cast::<u8>();
        if data_ptr.is_null() {
            let _ = windows::Win32::Foundation::GlobalFree(Some(hg));
            return Err("锁定剪贴板内存失败".into());
        }
        std::ptr::copy_nonoverlapping(
            std::ptr::from_ref(&dropfiles).cast::<u8>(),
            data_ptr,
            header_size,
        );
        std::ptr::copy_nonoverlapping(
            file_list.as_ptr(),
            data_ptr.add(header_size).cast::<u16>(),
            file_list.len(),
        );
        let _ = GlobalUnlock(hg);

        if OpenClipboard(None).is_err() {
            let _ = windows::Win32::Foundation::GlobalFree(Some(hg));
            return Err("无法打开系统剪贴板".into());
        }
        if EmptyClipboard().is_err() {
            let _ = CloseClipboard();
            let _ = windows::Win32::Foundation::GlobalFree(Some(hg));
            return Err("无法清空系统剪贴板".into());
        }
        match SetClipboardData(CF_HDROP.0 as u32, Some(HANDLE(hg.0))) {
            Ok(_) => {
                let _ = CloseClipboard();
                Ok(())
            }
            Err(e) => {
                let _ = CloseClipboard();
                let _ = windows::Win32::Foundation::GlobalFree(Some(hg));
                Err(format!("写入剪贴板失败：{e}"))
            }
        }
    }
}

pub enum PasteContent {
    Files(Vec<PathBuf>),
    Image(RgbaImage),
    Text(String),
}

pub fn paste_from_clipboard() -> Result<PasteContent, String> {
    use image::RgbaImage;
    let mut cb = arboard::Clipboard::new().map_err(|e| format!("无法访问剪贴板：{e}"))?;
    if let Ok(files) = cb.get().file_list() {
        let supported: Vec<PathBuf> = files
            .into_iter()
            .filter(|p| crate::decode::is_archive_or_folder_candidate(p))
            .collect();
        if !supported.is_empty() {
            return Ok(PasteContent::Files(supported));
        }
    }
    if let Ok(img) = cb.get().image() {
        if let Some(buf) =
            RgbaImage::from_raw(img.width as u32, img.height as u32, img.bytes.to_vec())
        {
            return Ok(PasteContent::Image(buf));
        }
    }
    if let Ok(text) = cb.get().text() {
        let trimmed = text.trim().trim_matches('"');
        if !trimmed.is_empty() {
            let p = PathBuf::from(trimmed);
            if p.is_file() {
                return Ok(PasteContent::Files(vec![p]));
            }
            return Ok(PasteContent::Text(text));
        }
    }
    Err("剪贴板里没有可识别的图片、图片文件或文件路径".into())
}

pub fn save_transformed_png(rgba: &RgbaImage, target: &Path) -> Result<(), String> {
    rgba.save_with_format(target, image::ImageFormat::Png)
        .map_err(|e| format!("保存 PNG 失败：{e}"))
}

/// 原件路径供 Windows 文件目标复制，像素供接收画布内容的软件使用。
pub struct DragSpec {
    pub path: PathBuf,
    pub pixels: Option<std::sync::Arc<RgbaImage>>,
    pub pixel_source: Option<DragPixelSource>,
    /// 用于光标旁拖影的低分辨率预览，可复用已解码的缩略图。
    pub preview: Option<std::sync::Arc<RgbaImage>>,
}

#[derive(Clone, Copy, Default)]
pub struct DragPixelSource {
    pub page: usize,
    pub angle: i32,
    pub flip_h: bool,
    pub flip_v: bool,
}

#[cfg(windows)]
#[path = "platform_drag.rs"]
mod windows_drag;

pub fn begin_file_drag(path: &Path) -> Result<(), String> {
    begin_image_drag(DragSpec {
        path: path.to_path_buf(),
        pixels: None,
        pixel_source: None,
        preview: None,
    })
    .map(|_| ())
}

/// 在仍按住左键时，由 UI 线程执行 OLE 拖放。成功复制返回 Ok(true)，取消返回 Ok(false)。
pub fn begin_image_drag(mut spec: DragSpec) -> Result<bool, String> {
    spec.path =
        std::path::absolute(&spec.path).map_err(|error| format!("无法读取原文件路径：{error}"))?;
    if !spec.path.is_file() {
        return Err("文件已不存在，无法拖放".to_owned());
    }
    #[cfg(windows)]
    {
        windows_drag::run(spec)
    }
    #[cfg(not(windows))]
    {
        let _ = spec;
        Ok(false)
    }
}

/// 把文件修改时间格式化为本地时间 "YYYY-MM-DD HH:MM"（通过 Windows 本机时区 API，零额外依赖）。
#[cfg(windows)]
pub fn format_modified_local(path: &Path) -> Option<String> {
    use std::time::UNIX_EPOCH;
    use windows::Win32::Foundation::{FILETIME, SYSTEMTIME};
    use windows::Win32::System::Time::{FileTimeToSystemTime, SystemTimeToTzSpecificLocalTime};
    let md = std::fs::metadata(path).ok()?;
    let t = md.modified().ok()?;
    let dur = t.duration_since(UNIX_EPOCH).ok()?;
    let secs = dur.as_secs();
    let nanos_100 = dur.subsec_nanos() as u64 / 100;
    // Windows FILETIME 以 1601-01-01 UTC 为起点，需加 1601→1970 的秒差
    const EPOCH_DIFF_SECS: u64 = 11_644_473_600;
    let total_100ns = (secs + EPOCH_DIFF_SECS) * 10_000_000 + nanos_100;
    let ft = FILETIME {
        dwLowDateTime: (total_100ns & 0xFFFF_FFFF) as u32,
        dwHighDateTime: (total_100ns >> 32) as u32,
    };
    unsafe {
        let mut utc = SYSTEMTIME::default();
        if FileTimeToSystemTime(&ft, &mut utc).is_err() {
            return None;
        }
        let mut local = SYSTEMTIME::default();
        if SystemTimeToTzSpecificLocalTime(None, &utc, &mut local).is_err() {
            return None;
        }
        Some(format!(
            "{:04}-{:02}-{:02} {:02}:{:02}",
            local.wYear, local.wMonth, local.wDay, local.wHour, local.wMinute
        ))
    }
}

#[cfg(not(windows))]
pub fn format_modified_local(_path: &Path) -> Option<String> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn app_temp_image_only_matches_paste_prefix_in_exact_dir() {
        let good = std::env::temp_dir().join("kakaview-paste").join("paste-1.png");
        assert!(is_app_temp_image(&good));
        let trailing_slash = PathBuf::from(format!(
            "{}\\",
            std::env::temp_dir().join("kakaview-paste").display()
        ));
        assert!(!is_app_temp_image(&trailing_slash));
        assert!(!is_app_temp_image(Path::new(r"D:\photos\kakaview-paste-test\a.jpg")));
        assert!(!is_app_temp_image(Path::new(r"D:\kakaview-paste\user.jpg")));
        assert!(!is_app_temp_image(
            &std::env::temp_dir().join("kakaview-paste").join("user.jpg")
        ));
        assert!(!is_app_temp_image(
            &std::env::temp_dir().join("other").join("paste-1.png")
        ));
    }

    #[test]
    fn photoshop_command_parser_extracts_only_photoshop_exe() {
        assert_eq!(
            photoshop_exe_from_command(r#""D:\Adobe\Adobe Photoshop 2025\Photoshop.exe" "%1""#),
            Some(PathBuf::from(r"D:\Adobe\Adobe Photoshop 2025\Photoshop.exe"))
        );
        assert_eq!(
            photoshop_exe_from_command(r"E:\PS\Photoshop.exe %1"),
            Some(PathBuf::from(r"E:\PS\Photoshop.exe"))
        );
        assert_eq!(
            photoshop_exe_from_command("  \"C:\\Tools\\photoshop.EXE\" -p  "),
            Some(PathBuf::from(r"C:\Tools\photoshop.EXE"))
        );
        assert!(photoshop_exe_from_command(r#""C:\Tools\kakaview.exe" "%1""#).is_none());
        assert!(photoshop_exe_from_command(r#"cmd.exe /c start Photoshop.exe"#).is_none());
        assert!(photoshop_exe_from_command("").is_none());
    }

    #[test]
    fn photoshop_version_sort_prefers_newest() {
        let mut keys = vec!["170.0", "CS6", "190.0", "180.0"];
        keys.sort_by(|a, b| cmp_ps_version_desc(a, b));
        assert_eq!(keys, vec!["190.0", "180.0", "170.0", "CS6"]);

        let mut dirs = vec!["Adobe Photoshop 2024", "Adobe Photoshop 2025", "Adobe Photoshop CS6"];
        dirs.sort_by(|a, b| cmp_ps_version_desc(a, b));
        assert_eq!(
            dirs,
            vec!["Adobe Photoshop 2025", "Adobe Photoshop 2024", "Adobe Photoshop CS6"]
        );
    }

    #[test]
    fn photoshop_detection_result_is_valid_if_found() {
        if let Some(p) = photoshop_executable() {
            assert!(p.is_file());
            assert!(p
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.eq_ignore_ascii_case("photoshop.exe")));
        }
    }
}
