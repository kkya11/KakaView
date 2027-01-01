//! 老版 AI / EPS 的 Ghostscript 运行时按需下载与安装。
//!
//! 下载官方 7-Zip 与 Ghostscript 安装包（校验大小和 SHA-256），用 7zr → 7z 免管理员解压，
//! 裁剪后先做 `gswin64c.exe --version` 试运行，再原子替换到 `<runtime_root>/gs`。

use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::AtomicBool;
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

use crate::decode::{self, FileKind};

const SEVENZR_URL: &str = "https://github.com/ip7z/7zip/releases/download/26.06/7zr.exe";
const SEVENZR_SIZE: u64 = 600_064;
const SEVENZR_SHA256: &str = "e80db2dad715a6c5adabe292d31ed54e11f4e9b99ca349827b50573b175891bc";

const SEVENZ_INSTALLER_URL: &str =
    "https://github.com/ip7z/7zip/releases/download/26.06/7z2606-x64.exe";
const SEVENZ_INSTALLER_SIZE: u64 = 1_659_704;
const SEVENZ_INSTALLER_SHA256: &str =
    "9b697f65ecc2d9b0152f5ee96d72dde522a7827690349d9307935dacf40f42ec";

const GS_INSTALLER_URL: &str =
    "https://github.com/ArtifexSoftware/ghostpdl-downloads/releases/download/gs10081/gs10081w64.exe";
const GS_INSTALLER_SIZE: u64 = 65_097_816;
const GS_INSTALLER_SHA256: &str =
    "e661bfbbbbbd3935a5b6f26dd5e5856e3b1434288178a1132be1cdd5fc28adb8";

const DOWNLOAD_BUDGET_BYTES: u64 = 80 * 1024 * 1024;
const EXTRACT_TIMEOUT: Duration = Duration::from_secs(60);
const VERSION_TIMEOUT: Duration = Duration::from_secs(10);
const STALE_DIR_AGE: Duration = Duration::from_secs(60 * 60);

const STAGE_TOOLS: &str = "正在下载解压工具…";
const STAGE_GS: &str = "正在下载老版 AI / EPS 预览组件（约 65 MB）…";
const STAGE_EXTRACT: &str = "正在解压预览组件…";
const STAGE_VERIFY: &str = "正在校验并安装预览组件…";

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GsStatus {
    Installed,
    NotInstalled,
    Downloading { downloaded: u64, total: u64, stage: String },
    Failed { message: String },
}

struct RuntimeState {
    status: GsStatus,
}

fn shared() -> &'static Mutex<RuntimeState> {
    static SHARED: OnceLock<Mutex<RuntimeState>> = OnceLock::new();
    SHARED.get_or_init(|| {
        Mutex::new(RuntimeState {
            status: GsStatus::NotInstalled,
        })
    })
}

fn lock_state() -> MutexGuard<'static, RuntimeState> {
    shared()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Ghostscript 运行时的根目录（其下应有 `bin/gswin64c.exe`）。
pub fn install_dir() -> PathBuf {
    if let Some(custom) = std::env::var_os("KAKAVIEW_GS_DIR").filter(|v| !v.is_empty()) {
        return PathBuf::from(custom);
    }
    if crate::config::is_isolated_mode() {
        return crate::config::config_dir()
            .join("runtime")
            .join("gs");
    }
    std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .map(|base| base.join("KakaView").join("runtime").join("gs"))
        .unwrap_or_else(|| crate::config::config_dir().join("runtime").join("gs"))
}

pub fn status() -> GsStatus {
    if decode::find_ghostscript().is_some() {
        return GsStatus::Installed;
    }
    let guard = lock_state();
    if !matches!(guard.status, GsStatus::Downloading { .. }) {
        drop(guard);
        cleanup_stale_work_dirs();
        return lock_state().status.clone();
    }
    guard.status.clone()
}

pub fn start_install() -> bool {
    if decode::find_ghostscript().is_some() {
        *lock_state() = RuntimeState {
            status: GsStatus::Installed,
        };
        return false;
    }
    {
        let mut guard = lock_state();
        if matches!(guard.status, GsStatus::Downloading { .. }) {
            return false;
        }
        guard.status = GsStatus::Downloading {
            downloaded: 0,
            total: GS_INSTALLER_SIZE + SEVENZ_INSTALLER_SIZE + SEVENZR_SIZE,
            stage: STAGE_TOOLS.to_string(),
        };
    }

    let target = install_dir();
    match std::thread::Builder::new()
        .name("kakaview-gs-install".to_string())
        .spawn(move || run_install_thread(target))
    {
        Ok(_) => true,
        Err(e) => {
            set_status(GsStatus::Failed {
                message: format!("无法启动下载线程：{e}"),
            });
            false
        }
    }
}

pub fn needs_ghostscript(path: &Path) -> bool {
    matches!(decode::detect_kind(path), FileKind::AiEps | FileKind::Eps)
}

fn set_status(status: GsStatus) {
    lock_state().status = status;
}

fn set_stage(stage: &str) {
    let mut guard = lock_state();
    if let GsStatus::Downloading { stage: current, .. } = &mut guard.status {
        *current = stage.to_string();
    }
}

fn advance_progress(stage: &str, base_done: u64, delta: u64) {
    let total = GS_INSTALLER_SIZE + SEVENZ_INSTALLER_SIZE + SEVENZR_SIZE;
    let done = base_done.saturating_add(delta).min(total);
    let mut guard = lock_state();
    guard.status = GsStatus::Downloading {
        downloaded: done,
        total,
        stage: stage.to_string(),
    };
}

fn cleanup_stale_work_dirs() {
    static CLEANED: OnceLock<()> = OnceLock::new();
    if CLEANED.set(()).is_err() {
        return;
    }
    cleanup_install_leftovers(&install_dir());
    let temp = std::env::temp_dir();
    let Ok(entries) = fs::read_dir(&temp) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if !(name.starts_with("kakaview-gs-dl-")
            || name.starts_with("kakaview-gs-staging-"))
        {
            continue;
        }
        let fresh = entry
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|m| m.elapsed().ok())
            .is_some_and(|age| age < STALE_DIR_AGE);
        if !fresh {
            let _ = fs::remove_dir_all(entry.path());
        }
    }
}

fn staging_dir_for(install_root: &Path) -> PathBuf {
    let pid = std::process::id();
    let name = install_root
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "gs".to_string());
    install_root
        .parent()
        .map(|p| p.join(format!("gs-staging-{name}-{pid}")))
        .unwrap_or_else(|| std::env::temp_dir().join(format!("kakaview-gs-staging-{name}-{pid}")))
}

fn cleanup_install_leftovers(install_root: &Path) {
    let Some(parent) = install_root.parent() else {
        return;
    };
    let Some(name) = install_root.file_name().map(|s| s.to_string_lossy().into_owned()) else {
        return;
    };
    let Ok(entries) = fs::read_dir(parent) else {
        return;
    };
    for entry in entries.flatten() {
        let entry_name = entry.file_name().to_string_lossy().into_owned();
        let is_old = entry_name.starts_with(&format!("{name}.old-"));
        let is_staging = entry_name.starts_with(&format!("gs-staging-{name}-"));
        if !(is_old || is_staging) || !entry.path().is_dir() {
            continue;
        }
        let fresh = entry
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|m| m.elapsed().ok())
            .is_some_and(|age| age < STALE_DIR_AGE);
        if !fresh || is_old {
            let _ = fs::remove_dir_all(entry.path());
        }
    }
}

fn run_install_thread(install_root: PathBuf) {
    let pid = std::process::id();
    let work_dir = std::env::temp_dir().join(format!("kakaview-gs-dl-{pid}"));
    let staging = staging_dir_for(&install_root);

    let _ = fs::remove_dir_all(&work_dir);
    let _ = fs::remove_dir_all(&staging);

    let result = (|| -> Result<(), String> {
        fs::create_dir_all(&work_dir).map_err(|e| format!("无法创建临时目录：{e}"))?;
        if let Some(parent) = install_root.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("无法创建运行时目录：{e}"))?;
        }
        install_pipeline(&work_dir, &staging, &install_root)
    })();

    let _ = fs::remove_dir_all(&work_dir);
    let _ = fs::remove_dir_all(&staging);

    match result {
        Ok(()) => {
            cleanup_install_leftovers(&install_root);
            set_status(GsStatus::Installed);
        }
        Err(message) => set_status(GsStatus::Failed { message }),
    }
}

fn install_pipeline(work_dir: &Path, staging: &Path, install_root: &Path) -> Result<(), String> {
    cleanup_install_leftovers(install_root);

    let cache_dir = std::env::temp_dir().join("kakaview-gs-cache");
    fs::create_dir_all(&cache_dir).map_err(|e| format!("无法创建缓存目录：{e}"))?;

    set_stage(STAGE_TOOLS);
    let sevenzr = fetch_verified(
        SEVENZR_URL,
        SEVENZR_SIZE,
        SEVENZR_SHA256,
        &cache_dir.join("7zr.exe"),
        STAGE_TOOLS,
        0,
    )?;

    let sevenz_installer = fetch_verified(
        SEVENZ_INSTALLER_URL,
        SEVENZ_INSTALLER_SIZE,
        SEVENZ_INSTALLER_SHA256,
        &cache_dir.join("7z2606-x64.exe"),
        STAGE_TOOLS,
        SEVENZR_SIZE,
    )?;

    let gs_installer = fetch_verified(
        GS_INSTALLER_URL,
        GS_INSTALLER_SIZE,
        GS_INSTALLER_SHA256,
        &cache_dir.join("gs10081w64.exe"),
        STAGE_GS,
        SEVENZR_SIZE + SEVENZ_INSTALLER_SIZE,
    )?;

    set_stage(STAGE_EXTRACT);
    let tools_dir = work_dir.join("tools");
    let mut sevenzr_cmd = Command::new(&sevenzr);
    sevenzr_cmd
        .arg("x")
        .arg("-y")
        .arg(format!("-o{}", tools_dir.display()))
        .arg(&sevenz_installer)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    run_process_with_timeout(sevenzr_cmd, EXTRACT_TIMEOUT, "解压 7-Zip 工具")?;

    let sevenz_exe = tools_dir.join("7z.exe");
    if !sevenz_exe.is_file() {
        return Err("解压 7-Zip 工具失败：未找到 7z.exe".into());
    }
    let mut sevenz_cmd = Command::new(&sevenz_exe);
    sevenz_cmd
        .current_dir(&tools_dir)
        .arg("x")
        .arg("-y")
        .arg(format!("-o{}", work_dir.join("gs_raw").display()))
        .arg(&gs_installer)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    run_process_with_timeout(sevenz_cmd, EXTRACT_TIMEOUT, "解压 Ghostscript 安装包")?;

    let gs_raw = work_dir.join("gs_raw");
    copy_trimmed_gs(&gs_raw, staging).map_err(|e| format!("{STAGE_VERIFY} {e}"))?;

    let staged_exe = staging.join("bin").join("gswin64c.exe");
    if !staged_exe.is_file() || !staging.join("bin").join("gsdll64.dll").is_file() {
        return Err("预览组件文件不完整（缺少 gswin64c.exe 或 gsdll64.dll）".into());
    }
    verify_gs_runs(&staged_exe).map_err(|e| format!("{STAGE_VERIFY}{e}"))?;

    swap_directory(staging, install_root).map_err(|e| format!("安装预览组件失败：{e}"))?;
    let _ = fs::remove_file(&gs_installer);
    let _ = fs::remove_file(&sevenzr);
    let _ = fs::remove_file(&sevenz_installer);
    let _ = fs::remove_dir(&cache_dir);
    Ok(())
}

fn fetch_verified(
    url: &str,
    expected_size: u64,
    expected_sha256: &str,
    dest: &Path,
    stage: &str,
    base_done: u64,
) -> Result<PathBuf, String> {
    if verify_cached_file(dest, expected_size, expected_sha256) {
        advance_progress(stage, base_done, expected_size);
        return Ok(dest.to_path_buf());
    }

    let part = dest.with_extension("part");
    let _ = fs::remove_file(&part);
    let cancel = AtomicBool::new(false);
    let last_ui_update = std::cell::Cell::new(Instant::now());

    let download_result = (|| -> Result<(), String> {
        let mut file = BufWriter::new(
            File::create(&part).map_err(|e| format!("无法创建临时下载文件：{e}"))?,
        );
        let mut done = 0u64;
        crate::updater::http_get(
            url,
            DOWNLOAD_BUDGET_BYTES,
            &cancel,
            &mut |_| {},
            &mut |chunk: &[u8]| {
                file.write_all(chunk)
                    .map_err(|e| format!("写入下载文件失败：{e}"))?;
                done += chunk.len() as u64;
                if done > expected_size {
                    return Err("下载文件大小超出预期".into());
                }
                if last_ui_update.get().elapsed() >= Duration::from_millis(100)
                    || done == expected_size
                {
                    last_ui_update.set(Instant::now());
                    advance_progress(stage, base_done, done);
                }
                Ok(())
            },
        )?;
        file.flush().map_err(|e| format!("保存下载文件失败：{e}"))?;
        drop(file);
        Ok(())
    })();

    if let Err(e) = download_result {
        let _ = fs::remove_file(&part);
        return Err(format!("{stage}{e}"));
    }

    advance_progress(stage, base_done, expected_size);
    if !verify_cached_file(&part, expected_size, expected_sha256) {
        let _ = fs::remove_file(&part);
        return Err("下载文件校验失败，请重试".into());
    }

    let _ = fs::remove_file(dest);
    fs::rename(&part, dest).map_err(|e| format!("保存下载文件失败：{e}"))?;
    Ok(dest.to_path_buf())
}

fn verify_cached_file(path: &Path, expected_size: u64, expected_sha256: &str) -> bool {
    if fs::metadata(path).map(|m| m.len()).ok() != Some(expected_size) {
        return false;
    }
    crate::updater::sha256_file(path)
        .map(|hash| hash.eq_ignore_ascii_case(expected_sha256))
        .unwrap_or(false)
}

fn copy_trimmed_gs(src_root: &Path, out_dir: &Path) -> Result<(), String> {
    if out_dir.exists() {
        fs::remove_dir_all(out_dir).map_err(|e| format!("无法清理旧暂存目录：{e}"))?;
    }
    fs::create_dir_all(out_dir).map_err(|e| format!("无法创建暂存目录：{e}"))?;

    let bin_out = out_dir.join("bin");
    fs::create_dir_all(&bin_out).map_err(|e| format!("无法创建 bin 目录：{e}"))?;
    for name in ["gswin64c.exe", "gsdll64.dll"] {
        let src = src_root.join("bin").join(name);
        if !src.is_file() {
            return Err(format!("安装包内缺少 bin/{name}"));
        }
        fs::copy(&src, bin_out.join(name))
            .map_err(|e| format!("复制 {name} 失败：{e}"))?;
    }

    copy_dir_recursive(&src_root.join("Resource"), &out_dir.join("Resource"))?;
    copy_dir_recursive(&src_root.join("lib"), &out_dir.join("lib"))?;
    copy_dir_recursive(&src_root.join("iccprofiles"), &out_dir.join("iccprofiles"))?;

    let droid = out_dir
        .join("Resource")
        .join("CIDFSubst")
        .join("DroidSansFallback.ttf");
    if droid.is_file() {
        let _ = fs::remove_file(droid);
    }
    let droid_alt = out_dir
        .join("Resource")
        .join("Font")
        .join("DroidSansFallback.ttf");
    if droid_alt.is_file() {
        let _ = fs::remove_file(droid_alt);
    }

    let lib_dir = out_dir.join("lib");
    if let Ok(entries) = fs::read_dir(&lib_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            if should_drop_gs_lib_file(&entry.file_name().to_string_lossy()) {
                let _ = fs::remove_file(path);
            }
        }
    }

    let copying_src = src_root.join("doc").join("COPYING");
    if copying_src.is_file() {
        fs::copy(&copying_src, out_dir.join("COPYING.txt"))
            .map_err(|e| format!("复制 COPYING 失败：{e}"))?;
    }
    Ok(())
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> Result<(), String> {
    if !src.is_dir() {
        return Ok(());
    }
    fs::create_dir_all(dst).map_err(|e| format!("无法创建目录 {}：{e}", dst.display()))?;
    let entries = fs::read_dir(src).map_err(|e| format!("无法读取目录 {}：{e}", src.display()))?;
    for entry in entries.flatten() {
        let path = entry.path();
        let target = dst.join(entry.file_name());
        if path.is_dir() {
            copy_dir_recursive(&path, &target)?;
        } else if path.is_file() {
            fs::copy(&path, &target)
                .map_err(|e| format!("复制 {} 失败：{e}", path.display()))?;
        }
    }
    Ok(())
}

fn should_drop_gs_lib_file(name: &str) -> bool {
    if name.starts_with("Fontmap.") && name != "Fontmap.GS" {
        return true;
    }
    if let Some((_, ext)) = name.rsplit_once('.') {
        if matches!(
            ext.to_ascii_lowercase().as_str(),
            "upp" | "ppd" | "rpd" | "awk" | "bat" | "cmd" | "cat" | "inf" | "xbm" | "xpm" | "plist"
                | "readme"
        ) {
            return true;
        }
    }
    matches!(
        name,
        "dvipdf" | "eps2eps" | "ps2pdf" | "ps2pdfwrp" | "ps2pdfxx" | "pdf2dsc" | "ps2epsi"
    )
}

fn swap_directory(staging: &Path, dest: &Path) -> Result<(), String> {
    if !staging.is_dir() {
        return Err("暂存目录不存在".into());
    }
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("无法创建父目录：{e}"))?;
    }

    let mut backup = None;
    if dest.exists() {
        let parent = dest.parent().unwrap_or_else(|| Path::new("."));
        let name = dest
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| "gs".to_string());
        let backup_dir = parent.join(format!("{name}.old-{}", std::process::id()));
        let _ = fs::remove_dir_all(&backup_dir);
        fs::rename(dest, &backup_dir)
            .map_err(|e| format!("无法替换旧预览组件目录：{e}"))?;
        backup = Some(backup_dir);
    }

    if let Err(e) = fs::rename(staging, dest) {
        if let Some(backup_dir) = &backup {
            let _ = fs::rename(backup_dir, dest);
        }
        return Err(format!("无法启用新预览组件目录：{e}"));
    }

    if let Some(backup_dir) = backup {
        let _ = fs::remove_dir_all(backup_dir);
    }
    Ok(())
}

fn verify_gs_runs(gs_exe: &Path) -> Result<(), String> {
    let mut cmd = Command::new(gs_exe);
    cmd.arg("--version")
        .current_dir(gs_exe.parent().unwrap_or_else(|| Path::new(".")))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let output = run_process_output_with_timeout(cmd, VERSION_TIMEOUT, "试运行 Ghostscript")?;
    if !output.status.success() {
        return Err("预览组件试运行未通过（可能缺少运行库或被安全软件拦截）".into());
    }
    Ok(())
}

fn run_process_with_timeout(
    cmd: Command,
    timeout: Duration,
    label: &str,
) -> Result<(), String> {
    let status = run_process_output_with_timeout(cmd, timeout, label)?.status;
    if !status.success() {
        return Err(format!("{label}失败（退出码 {:?}）", status.code()));
    }
    Ok(())
}

fn run_process_output_with_timeout(
    mut cmd: Command,
    timeout: Duration,
    label: &str,
) -> Result<std::process::Output, String> {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x08000000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("无法启动{label}：{e}"))?;
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => {
                return child
                    .wait_with_output()
                    .map_err(|e| format!("读取{label}结果失败：{e}"));
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    kill_and_reap(&mut child);
                    return Err(format!("{label}超时"));
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(e) => {
                kill_and_reap(&mut child);
                return Err(format!("检查{label}状态失败：{e}"));
            }
        }
    }
}

fn kill_and_reap(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_SEQ: AtomicU64 = AtomicU64::new(0);

    struct TestDir(PathBuf);

    impl TestDir {
        fn new(tag: &str) -> Self {
            let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "kv-gs-runtime-test-{tag}-{}-{seq}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn write_file(path: &Path, bytes: &[u8]) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, bytes).unwrap();
    }

    #[test]
    fn copy_trimmed_gs_keeps_only_expected_files_and_copying() {
        let tmp = TestDir::new("trim");
        let raw = tmp.path().join("gs_raw");
        write_file(&raw.join("bin/gswin64c.exe"), b"exe");
        write_file(&raw.join("bin/gsdll64.dll"), b"dll");
        write_file(&raw.join("bin/gswin64.exe"), b"ui-exe");
        write_file(&raw.join("bin/gsdll64.lib"), b"lib");
        write_file(
            &raw.join("Resource/Font/DroidSansFallback.ttf"),
            b"font-dup",
        );
        write_file(
            &raw.join("Resource/CIDFSubst/DroidSansFallback.ttf"),
            b"font-dup-2",
        );
        write_file(&raw.join("Resource/CMap/GBK-EUC-H"), b"cmap");
        write_file(&raw.join("lib/Fontmap.GS"), b"keep");
        write_file(&raw.join("lib/Fontmap.OS2"), b"drop");
        write_file(&raw.join("lib/printer.ppd"), b"drop");
        write_file(&raw.join("lib/ps2pdf"), b"drop");
        write_file(&raw.join("lib/a.ps"), b"keep");
        write_file(&raw.join("iccprofiles/a.icc"), b"icc");
        write_file(&raw.join("doc/COPYING"), b"license text");
        write_file(&raw.join("doc/News.htm"), b"news");

        let out = tmp.path().join("out_gs");
        copy_trimmed_gs(&raw, &out).unwrap();

        assert!(out.join("bin/gswin64c.exe").is_file());
        assert!(out.join("bin/gsdll64.dll").is_file());
        assert!(!out.join("bin/gswin64.exe").exists());
        assert!(!out.join("bin/gsdll64.lib").exists());
        assert!(!out
            .join("Resource/Font/DroidSansFallback.ttf")
            .exists());
        assert!(!out
            .join("Resource/CIDFSubst/DroidSansFallback.ttf")
            .exists());
        assert!(out.join("Resource/CMap/GBK-EUC-H").is_file());
        assert!(out.join("lib/Fontmap.GS").is_file());
        assert!(out.join("lib/a.ps").is_file());
        assert!(!out.join("lib/Fontmap.OS2").exists());
        assert!(!out.join("lib/printer.ppd").exists());
        assert!(!out.join("lib/ps2pdf").exists());
        assert!(out.join("iccprofiles/a.icc").is_file());
        assert_eq!(fs::read(out.join("COPYING.txt")).unwrap(), b"license text");
        assert!(!out.join("doc").exists());
    }

    #[test]
    fn copy_trimmed_gs_fails_when_binary_missing() {
        let tmp = TestDir::new("trim-missing");
        let raw = tmp.path().join("gs_raw");
        fs::create_dir_all(&raw).unwrap();
        let out = tmp.path().join("out_gs");
        assert!(copy_trimmed_gs(&raw, &out).is_err());
    }

    #[test]
    fn swap_directory_replaces_existing_dest_and_cleans_backup() {
        let tmp = TestDir::new("swap");
        let dest = tmp.path().join("gs");
        let staging = tmp.path().join("gs-staging");
        write_file(&dest.join("old.txt"), b"old");
        write_file(&staging.join("bin/gswin64c.exe"), b"new");

        swap_directory(&staging, &dest).unwrap();
        assert!(!staging.exists());
        assert!(!dest.join("old.txt").exists());
        assert_eq!(fs::read(dest.join("bin/gswin64c.exe")).unwrap(), b"new");
        assert!(!tmp.path().join("gs.old-").exists());
        assert!(
            fs::read_dir(tmp.path())
                .unwrap()
                .flatten()
                .all(|e| !e.file_name().to_string_lossy().contains(".old-"))
        );

        let staging2 = tmp.path().join("gs-staging-2");
        write_file(&staging2.join("marker.txt"), b"v2");
        swap_directory(&staging2, &dest).unwrap();
        assert_eq!(fs::read(dest.join("marker.txt")).unwrap(), b"v2");
    }

    #[test]
    fn swap_directory_into_fresh_destination() {
        let tmp = TestDir::new("swap-fresh");
        let dest = tmp.path().join("nested/gs");
        let staging = tmp.path().join("staging");
        write_file(&staging.join("bin/gswin64c.exe"), b"new");
        swap_directory(&staging, &dest).unwrap();
        assert!(dest.join("bin/gswin64c.exe").is_file());
        assert!(swap_directory(&staging, &dest).is_err());
    }

    #[test]
    fn verify_gs_runs_accepts_success_and_rejects_nonzero_or_timeout() {
        let tmp = TestDir::new("verify-run");
        #[cfg(windows)]
        {
            let ok_cmd = tmp.path().join("ok.cmd");
            write_file(&ok_cmd, b"@exit /b 0\r\n");
            assert!(verify_gs_runs(&ok_cmd).is_ok());

            let fail_cmd = tmp.path().join("fail.cmd");
            write_file(&fail_cmd, b"@exit /b 3\r\n");
            assert!(verify_gs_runs(&fail_cmd).is_err());

            let slow_cmd = {
                let mut c = Command::new("cmd");
                c.arg("/C").arg("ping -n 10 127.0.0.1 >nul");
                c
            };
            let started = Instant::now();
            assert!(
                run_process_output_with_timeout(
                    slow_cmd,
                    Duration::from_millis(300),
                    "测试超时进程"
                )
                .is_err()
            );
            assert!(started.elapsed() < Duration::from_secs(5));
        }
        #[cfg(not(windows))]
        {
            let _ = tmp;
        }
    }

    #[test]
    fn needs_ghostscript_matches_decode_detect_kind() {
        let tmp = TestDir::new("needs-gs");
        let eps = tmp.path().join("drawing.eps");
        write_file(&eps, b"%!PS-Adobe-3.0 EPSF-3.0\n%%BoundingBox: 0 0 10 10\n");
        let legacy_ai = tmp.path().join("legacy.ai");
        write_file(&legacy_ai, b"%!PS-Adobe-3.0\n%%Creator: Illustrator\n");
        let pdf_ai = tmp.path().join("modern.ai");
        write_file(&pdf_ai, b"%PDF-1.5\n%%EOF\n");
        let pdf = tmp.path().join("doc.pdf");
        write_file(&pdf, b"%PDF-1.5\n%%EOF\n");
        let png = tmp.path().join("pic.png");
        write_file(&png, b"\x89PNG\r\n");

        assert!(needs_ghostscript(&eps));
        assert!(needs_ghostscript(&legacy_ai));
        assert!(!needs_ghostscript(&pdf_ai));
        assert!(!needs_ghostscript(&pdf));
        assert!(!needs_ghostscript(&png));
        for p in [&eps, &legacy_ai, &pdf_ai, &pdf, &png] {
            assert_eq!(
                needs_ghostscript(p),
                matches!(decode::detect_kind(p), FileKind::AiEps | FileKind::Eps)
            );
        }
    }

    #[test]
    fn runtime_state_transitions_and_download_guard() {
        let _test_guard = STATE_TEST_MUTEX.lock().unwrap_or_else(|p| p.into_inner());
        {
            let mut state = lock_state();
            state.status = GsStatus::Downloading {
                downloaded: 0,
                total: GS_INSTALLER_SIZE,
                stage: STAGE_TOOLS.to_string(),
            };
            assert!(matches!(state.status, GsStatus::Downloading { .. }));
        }
        advance_progress(STAGE_GS, 100, 2048);
        {
            let guard = lock_state();
            match &guard.status {
                GsStatus::Downloading {
                    downloaded,
                    total,
                    stage,
                } => {
                    assert_eq!(*downloaded, 2148);
                    assert!(*total >= GS_INSTALLER_SIZE);
                    assert_eq!(stage, STAGE_GS);
                }
                other => panic!("expected Downloading, got {other:?}"),
            }
        }
        set_status(GsStatus::Failed {
            message: "下载文件校验失败，请重试".to_string(),
        });
        assert_eq!(
            lock_state().status,
            GsStatus::Failed {
                message: "下载文件校验失败，请重试".to_string()
            }
        );
        set_status(GsStatus::NotInstalled);
        assert_eq!(lock_state().status, GsStatus::NotInstalled);
    }

    static STATE_TEST_MUTEX: Mutex<()> = Mutex::new(());

    struct EnvGuard {
        key: &'static str,
        previous: Option<std::ffi::OsString>,
    }

    impl EnvGuard {
        fn set(key: &'static str, value: &Path) -> Self {
            let previous = std::env::var_os(key);
            unsafe { std::env::set_var(key, value) };
            Self { key, previous }
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            unsafe {
                match &self.previous {
                    Some(v) => std::env::set_var(self.key, v),
                    None => std::env::remove_var(self.key),
                }
            }
        }
    }

    #[test]
    fn env_override_controls_install_dir_and_status_installed() {
        let _test_guard = STATE_TEST_MUTEX.lock().unwrap_or_else(|p| p.into_inner());
        let tmp = TestDir::new("env-override");
        let empty_root = tmp.path().join("empty_gs");
        let _override_empty = EnvGuard::set("KAKAVIEW_GS_DIR", &empty_root);
        assert_eq!(install_dir(), empty_root);
        assert_eq!(status(), GsStatus::NotInstalled);
        drop(_override_empty);

        write_file(&empty_root.join("bin/gswin64c.exe"), b"exe");
        write_file(&empty_root.join("bin/gsdll64.dll"), b"dll");
        let _override_full = EnvGuard::set("KAKAVIEW_GS_DIR", &empty_root);
        assert_eq!(install_dir(), empty_root);
        assert_eq!(status(), GsStatus::Installed);
        assert_eq!(decode::find_ghostscript(), Some(empty_root.join("bin/gswin64c.exe")));
    }

    #[test]
    fn progress_never_exceeds_total() {
        let _test_guard = STATE_TEST_MUTEX.lock().unwrap_or_else(|p| p.into_inner());
        advance_progress(STAGE_TOOLS, u64::MAX - 1, 100);
        if let GsStatus::Downloading { downloaded, total, .. } = &lock_state().status {
            assert!(downloaded <= total);
        }
        set_status(GsStatus::NotInstalled);
    }
}
