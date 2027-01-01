//! 应用内更新：检查更新清单（latest.json）、下载安装包、SHA-256 校验并启动安装程序。
//!
//! 更新清单格式：
//! ```json
//! { "version": "1.1.0", "url": "KakaView-Setup-1.1.0.exe", "sha256": "…", "size": 12345678, "notes": "更新说明" }
//! ```
//! `url` 可以是绝对地址，也可以是相对清单地址的同目录文件名。

use std::ffi::c_void;
use std::fs::{self, File};
use std::io::{BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};

use serde::{Deserialize, Serialize};

const MAX_MANIFEST_BYTES: u64 = 1024 * 1024;
const MAX_INSTALLER_BYTES: u64 = 512 * 1024 * 1024;
const READ_CHUNK: u32 = 64 * 1024;

pub const DEFAULT_REPO_URL: &str = "https://github.com/kkya11/KakaView";
pub const DEFAULT_FEED_URL: &str =
    "https://github.com/kkya11/KakaView/releases/latest/download/latest.json";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct UpdateManifest {
    pub version: String,
    pub url: String,
    #[serde(default)]
    pub sha256: String,
    #[serde(default)]
    pub notes: String,
    #[serde(default)]
    pub size: u64,
}

#[derive(Debug, Clone)]
pub enum UpdateEvent {
    Checked(Result<UpdateManifest, String>),
    Progress { done: u64, total: u64 },
    Downloaded(Result<PathBuf, String>),
}

/// 更新清单地址：环境变量 `KAKAVIEW_UPDATE_FEED` 优先，其次用设置里保存的地址，最后回退到官方仓库。
pub fn configured_feed(config_feed: &str) -> String {
    if let Ok(env_feed) = std::env::var("KAKAVIEW_UPDATE_FEED") {
        let env_feed = env_feed.trim();
        if !env_feed.is_empty() {
            return normalize_feed_url(env_feed);
        }
    }
    let config_feed = config_feed.trim();
    if !config_feed.is_empty() {
        return normalize_feed_url(config_feed);
    }
    DEFAULT_FEED_URL.to_string()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CheckPhase {
    Idle,
    Checking,
    UpToDate(String),
    Available(UpdateManifest),
    Failed(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DownloadPhase {
    Idle,
    Downloading { done: u64, total: u64 },
    Done(PathBuf),
    Failed(String),
}

/// 界面侧的更新状态：持有后台线程事件通道，不直接依赖 egui。
pub struct UpdateUi {
    pub open: bool,
    pub phase: CheckPhase,
    pub download: DownloadPhase,
    tx: Sender<UpdateEvent>,
    rx: Receiver<UpdateEvent>,
    check_running: bool,
    download_running: bool,
}

impl Default for UpdateUi {
    fn default() -> Self {
        Self::new()
    }
}

impl UpdateUi {
    pub fn new() -> Self {
        let (tx, rx) = mpsc::channel();
        Self {
            open: false,
            phase: CheckPhase::Idle,
            download: DownloadPhase::Idle,
            tx,
            rx,
            check_running: false,
            download_running: false,
        }
    }

    pub fn busy(&self) -> bool {
        self.check_running || self.download_running
    }

    pub fn start_check(&mut self, feed: String) {
        if self.check_running {
            return;
        }
        self.check_running = true;
        self.phase = CheckPhase::Checking;
        self.download = DownloadPhase::Idle;
        self.download_running = false;
        let tx = self.tx.clone();
        let feed = feed.trim().to_string();
        std::thread::Builder::new()
            .name("kakaview-update-check".into())
            .spawn(move || {
                let result = check_for_update(&feed);
                let _ = tx.send(UpdateEvent::Checked(result));
                crate::window_shell::wake_repaint();
            })
            .ok();
    }

    pub fn start_download(&mut self, feed: String, manifest: UpdateManifest) {
        if self.download_running {
            return;
        }
        self.download_running = true;
        self.download = DownloadPhase::Downloading { done: 0, total: manifest.size };
        let tx = self.tx.clone();
        let feed = feed.trim().to_string();
        std::thread::Builder::new()
            .name("kakaview-update-download".into())
            .spawn(move || {
                let dir = update_dir();
                let last_sent = std::cell::Cell::new(0u64);
                let result = download_installer(&feed, &manifest, &dir, &|done, total| {
                    if done == 0
                        || done == total
                        || done.saturating_sub(last_sent.get()) >= 256 * 1024
                    {
                        last_sent.set(done);
                        let _ = tx.send(UpdateEvent::Progress { done, total });
                    }
                });
                let _ = tx.send(UpdateEvent::Downloaded(result));
                crate::window_shell::wake_repaint();
            })
            .ok();
    }

    /// 收取后台事件。发现比 `current_version` 更新的版本时返回该清单（用于提示一次）。
    pub fn drain(&mut self, current_version: &str) -> Option<UpdateManifest> {
        let mut found = None;
        while let Ok(event) = self.rx.try_recv() {
            match event {
                UpdateEvent::Checked(Ok(manifest)) => {
                    self.check_running = false;
                    if is_newer(&manifest.version, current_version) {
                        self.phase = CheckPhase::Available(manifest.clone());
                        found = Some(manifest);
                    } else {
                        self.phase = CheckPhase::UpToDate(current_version.to_string());
                    }
                }
                UpdateEvent::Checked(Err(e)) => {
                    self.check_running = false;
                    self.phase = CheckPhase::Failed(e);
                }
                UpdateEvent::Progress { done, total } => {
                    if self.download_running {
                        self.download = DownloadPhase::Downloading { done, total };
                    }
                }
                UpdateEvent::Downloaded(Ok(path)) => {
                    self.download_running = false;
                    self.download = DownloadPhase::Done(path);
                }
                UpdateEvent::Downloaded(Err(e)) => {
                    self.download_running = false;
                    self.download = DownloadPhase::Failed(e);
                }
            }
        }
        found
    }
}

pub fn parse_manifest(json: &str) -> Result<UpdateManifest, String> {
    let manifest: UpdateManifest =
        serde_json::from_str(json).map_err(|e| format!("更新清单格式无效：{e}"))?;
    if manifest.version.trim().is_empty() {
        return Err("更新清单缺少 version".into());
    }
    if manifest.url.trim().is_empty() {
        return Err("更新清单缺少 url".into());
    }
    if !manifest.sha256.is_empty()
        && (manifest.sha256.len() != 64 || !manifest.sha256.bytes().all(|b| b.is_ascii_hexdigit()))
    {
        return Err("更新清单的 sha256 不是 64 位十六进制".into());
    }
    Ok(manifest)
}

/// 把 `1.2.3` / `v1.2.3-beta` 归一成可比较的数字段（忽略非数字后缀）。
fn version_parts(version: &str) -> Vec<u64> {
    version
        .trim()
        .trim_start_matches(['v', 'V'])
        .split('.')
        .map(|seg| {
            let digits: String = seg.chars().take_while(|c| c.is_ascii_digit()).collect();
            digits.parse().unwrap_or(0)
        })
        .collect()
}

pub fn is_newer(remote: &str, current: &str) -> bool {
    let mut a = version_parts(remote);
    let mut b = version_parts(current);
    let len = a.len().max(b.len());
    a.resize(len, 0);
    b.resize(len, 0);
    a > b
}

/// 校验更新清单地址（仅限 http/https 且包含主机名）。
pub fn valid_feed_url(url: &str) -> Result<(), String> {
    let u = url.trim();
    if u.is_empty() {
        return Err("更新清单地址不能为空".into());
    }
    if !u.starts_with("https://") && !u.starts_with("http://") {
        return Err("更新清单地址必须以 https:// 或 http:// 开头".into());
    }
    let rest = u.split_once("://").map(|(_, r)| r).unwrap_or("");
    if rest.is_empty() || rest.starts_with('/') || rest.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err("更新清单地址格式无效".into());
    }
    Ok(())
}

/// 相对清单地址的安装包 URL 解析成完整地址。
pub fn resolve_release_url(feed_url: &str, release_url: &str) -> Result<String, String> {
    let rel = release_url.trim();
    if rel.starts_with("https://") || rel.starts_with("http://") {
        return Ok(rel.to_string());
    }
    let feed = feed_url.trim();
    let base = feed
        .rsplit_once('/')
        .map(|(dir, _)| dir)
        .ok_or_else(|| "更新清单地址无效".to_string())?;
    if !base.starts_with("http://") && !base.starts_with("https://") {
        return Err("更新清单地址必须以 http:// 或 https:// 开头".into());
    }
    let rel = rel.trim_start_matches('/');
    Ok(format!("{base}/{rel}"))
}

pub fn update_dir() -> PathBuf {
    let base = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    base.join("KakaView").join("update")
}

/// 归一化用户输入的更新源：支持直接粘贴 GitHub 仓库或 Releases 地址。
pub fn normalize_feed_url(input: &str) -> String {
    let mut u = input.trim().trim_end_matches('/').to_string();
    if let Some(repo) = u.strip_suffix(".git") {
        u = repo.to_string();
    }
    if let Some(rest) = u.strip_prefix("https://github.com/").or_else(|| u.strip_prefix("http://github.com/")) {
        let parts: Vec<&str> = rest.split('/').filter(|s| !s.is_empty()).collect();
        if parts.len() == 2 {
            return format!("https://github.com/{}/{}/releases/latest/download/latest.json", parts[0], parts[1]);
        }
        if parts.len() == 4 && parts[2] == "releases" && (parts[3] == "latest" || parts[3] == "download") {
            return format!("https://github.com/{}/{}/releases/latest/download/latest.json", parts[0], parts[1]);
        }
    }
    u
}

pub fn check_for_update(feed_url: &str) -> Result<UpdateManifest, String> {
    let url = normalize_feed_url(feed_url);
    let mut body = Vec::new();
    http_get(
        &url,
        MAX_MANIFEST_BYTES,
        &AtomicBool::new(false),
        &mut |_| {},
        &mut |chunk| {
            if body.len() as u64 + chunk.len() as u64 > MAX_MANIFEST_BYTES {
                return Err("更新清单过大".into());
            }
            body.extend_from_slice(chunk);
            Ok(())
        },
    )?;
    let text = String::from_utf8(body).map_err(|_| "更新清单不是 UTF-8 文本".to_string())?;
    parse_manifest(&text)
}

pub fn download_installer(
    feed_url: &str,
    manifest: &UpdateManifest,
    dest_dir: &Path,
    progress: &dyn Fn(u64, u64),
) -> Result<PathBuf, String> {
    let url = resolve_release_url(&normalize_feed_url(feed_url), &manifest.url)?;
    let file_name = installer_file_name(&url, &manifest.version);
    fs::create_dir_all(dest_dir).map_err(|e| format!("无法创建更新目录：{e}"))?;
    let dest = dest_dir.join(&file_name);
    let part = dest.with_extension("exe.part");
    let expected_total = manifest.size;
    let cancel = AtomicBool::new(false);

    let download_result = (|| -> Result<(), String> {
        let mut file = BufWriter::new(
            File::create(&part).map_err(|e| format!("无法创建临时文件：{e}"))?,
        );
        let mut done = 0u64;
        http_get(
            &url,
            MAX_INSTALLER_BYTES,
            &cancel,
            &mut |content_len| {
                if let Some(total) = content_len {
                    progress(0, expected_total.max(total));
                }
            },
            &mut |chunk| {
                file.write_all(chunk)
                    .map_err(|e| format!("写入更新文件失败：{e}"))?;
                done += chunk.len() as u64;
                if done > MAX_INSTALLER_BYTES {
                    return Err("安装包超出大小上限".into());
                }
                progress(done, expected_total);
                Ok(())
            },
        )?;
        file.flush().map_err(|e| format!("保存更新文件失败：{e}"))?;
        Ok(())
    })();
    if let Err(e) = download_result {
        let _ = fs::remove_file(&part);
        return Err(e);
    }

    let size = fs::metadata(&part).map(|m| m.len()).unwrap_or(0);
    if manifest.size > 0 && size != manifest.size {
        let _ = fs::remove_file(&part);
        return Err(format!(
            "安装包大小不符（期望 {}，实际 {size}）",
            manifest.size
        ));
    }
    if !manifest.sha256.is_empty() {
        let actual = sha256_file(&part)?;
        if !actual.eq_ignore_ascii_case(&manifest.sha256) {
            let _ = fs::remove_file(&part);
            return Err(format!("安装包 SHA-256 校验失败（实际 {actual}）"));
        }
    }
    if dest.exists() {
        let _ = fs::remove_file(&dest);
    }
    fs::rename(&part, &dest).map_err(|e| format!("完成更新文件失败：{e}"))?;
    Ok(dest)
}

fn installer_file_name(url: &str, version: &str) -> String {
    let base = url.split(['?', '#']).next().unwrap_or(url);
    let name = base.rsplit('/').next().unwrap_or("");
    let valid = !name.is_empty()
        && !base.split('/').any(|seg| seg == "..")
        && !name.contains("..")
        && name.len() <= 120
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | ' '))
        && name.to_ascii_lowercase().ends_with(".exe");
    if valid {
        name.to_string()
    } else {
        format!("KakaView-Setup-{}.exe", version.trim().trim_start_matches('v'))
    }
}

#[cfg(test)]
mod installer_name_tests {
    use super::*;

    #[test]
    fn installer_name_rejects_parent_dir_component() {
        assert_eq!(
            installer_file_name("https://x/y/../evil.exe", "1.2.0"),
            "KakaView-Setup-1.2.0.exe"
        );
    }
}

const INSTALLER_ARGS: &str =
    "/VERYSILENT /SUPPRESSMSGBOXES /NORESTART /CLOSEAPPLICATIONS /FORCECLOSEAPPLICATIONS /NORESTARTAPPLICATIONS";

const INNO_UNINSTALL_KEY: &str =
    r"Software\Microsoft\Windows\CurrentVersion\Uninstall\{7F3B1C2D-9A4E-4B8D-8E6A-2C5D9F1A3B4C}_is1";

#[cfg(windows)]
fn inno_install_dir() -> Option<PathBuf> {
    use winreg::RegKey;
    use winreg::enums::HKEY_CURRENT_USER;
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let key = hkcu.open_subkey(INNO_UNINSTALL_KEY).ok()?;
    if let Ok(dir) = key.get_value::<String, _>("Inno Setup: App Path") {
        if !dir.trim().is_empty() {
            return Some(PathBuf::from(dir));
        }
    }
    let loc: String = key.get_value("InstallLocation").ok()?;
    let loc = loc.trim();
    if loc.is_empty() {
        None
    } else {
        Some(PathBuf::from(loc))
    }
}

#[cfg(not(windows))]
fn inno_install_dir() -> Option<PathBuf> {
    None
}

/// 决定覆盖安装的目标目录（传给 Inno `/DIR=`）：
/// - 当前目录就是 Inno 安装目录（有 `unins*.exe`）：传当前目录，保证精准覆盖当前正在运行的版本。
/// - 当前是纯便携解压目录（有 `assets`、无 `unins*.exe`、无开发目录标记）且系统未在别处装 Inno 版：
///   原地更新到便携目录，避免另装一份导致机器上同时存在新旧两个 KakaView。
/// - 系统已在别处装过 Inno 版（与当前目录不同）：返回 None，让 Inno 沿用其原安装目录（`UsePreviousAppDir`），
///   不改动该 AppId 已记录的安装位置。
fn install_dir_for_current_exe(current_exe: &Path) -> Option<PathBuf> {
    let dir = current_exe.parent()?.to_path_buf();
    let has_inno_uninstaller = fs::read_dir(&dir).ok().is_some_and(|it| {
        it.flatten().any(|e| {
            let name = e.file_name().to_string_lossy().to_ascii_lowercase();
            name.starts_with("unins") && name.ends_with(".exe")
        })
    });
    if has_inno_uninstaller {
        return Some(dir);
    }
    if !dir.join("assets").is_dir() {
        return None;
    }
    if dir.join("Cargo.toml").exists()
        || dir.join(".git").exists()
        || dir.parent().is_some_and(|p| p.file_name().is_some_and(|n| n == "target"))
    {
        return None;
    }
    if inno_install_dir().is_some() {
        return None;
    }
    Some(dir)
}

/// 把更新脚本交给独立的 PowerShell 进程执行：脚本以 UTF-16LE Base64（-EncodedCommand）传递，
/// 安装包路径、重开路径、原地安装目录与当前进程 PID 全部通过环境变量传入，任何位置都不出现非 ASCII 字面量，
/// 因此中文/空格/单引号路径都不会被 cmd 或脚本编码破坏。
pub fn launch_installer(installer: &Path) -> Result<(), String> {
    let current_exe = std::env::current_exe().ok();
    launch_installer_with(installer, current_exe.as_deref(), current_exe.as_deref().and_then(install_dir_for_current_exe).as_deref())
}

fn launch_installer_with(
    installer: &Path,
    relaunch: Option<&Path>,
    install_dir: Option<&Path>,
) -> Result<(), String> {
    if !installer.is_file() {
        return Err("安装程序不存在，请重新下载".into());
    }
    let relaunch = relaunch.filter(|p| p.is_file());
    let install_dir = install_dir.filter(|p| p.is_dir());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;

        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let script = build_installer_script(relaunch.is_some());
        let utf16: Vec<u8> = script
            .encode_utf16()
            .flat_map(|u| u.to_le_bytes())
            .collect();
        let encoded = base64_encode(&utf16);

        let mut cmd = std::process::Command::new("powershell.exe");
        cmd.args([
            "-NoProfile",
            "-ExecutionPolicy",
            "Bypass",
            "-WindowStyle",
            "Hidden",
            "-EncodedCommand",
            &encoded,
        ])
        .env("KV_UPDATER_INSTALLER", installer)
        .env("KV_UPDATER_PID", std::process::id().to_string())
        .creation_flags(CREATE_NO_WINDOW);
        if let Some(exe) = relaunch {
            cmd.env("KV_UPDATER_RELAUNCH", exe);
        }
        if let Some(dir) = install_dir {
            cmd.env("KV_UPDATER_DIR", dir);
        }
        cmd.spawn().map_err(|e| {
            format!("无法启动更新安装器：{e}。请稍后重试，或手动双击安装包完成更新。")
        })?;
        Ok(())
    }
    #[cfg(not(windows))]
    {
        let _ = (relaunch, install_dir);
        Err("仅支持 Windows".into())
    }
}

fn build_installer_script(relaunch: bool) -> String {
    let flags = INSTALLER_ARGS
        .split_whitespace()
        .map(|flag| format!("'{flag}'"))
        .collect::<Vec<_>>()
        .join(", ");
    let mut s = format!(
        "$ErrorActionPreference = 'Continue'\n\
         $installer = $env:KV_UPDATER_INSTALLER\n\
         $pidToWait = 0\n\
         [void][int]::TryParse($env:KV_UPDATER_PID, [ref]$pidToWait)\n\
         if ($pidToWait -gt 0) {{\n\
         \x20   try {{ Wait-Process -Id $pidToWait -Timeout 30 -ErrorAction SilentlyContinue }} catch {{}}\n\
         }}\n\
         $targetDir = $env:KV_UPDATER_DIR\n\
         if (-not $targetDir) {{ $targetDir = $env:KV_UPDATER_RELAUNCH }}\n\
         if ($targetDir) {{\n\
         \x20   $dirPrefix = [System.IO.Path]::GetFullPath($targetDir).TrimEnd('\\') + '\\'\n\
         \x20   Get-CimInstance Win32_Process -Filter \"Name='kakaview.exe'\" -ErrorAction SilentlyContinue |\n\
         \x20       Where-Object {{ $_.ExecutablePath -and $_.ExecutablePath.StartsWith($dirPrefix, [System.StringComparison]::OrdinalIgnoreCase) }} |\n\
         \x20       ForEach-Object {{ Stop-Process -Id $_.ProcessId -Force -ErrorAction SilentlyContinue }}\n\
         }}\n\
         $argsList = @({flags})\n\
         if ($env:KV_UPDATER_DIR) {{ $argsList += \"/DIR=`\"$($env:KV_UPDATER_DIR)`\"\" }}\n\
         $code = 1\n\
         try {{\n\
         \x20   $p = Start-Process -FilePath $installer -ArgumentList $argsList -PassThru -Wait -ErrorAction Stop\n\
         \x20   if ($p -and $null -ne $p.ExitCode) {{ $code = [int]$p.ExitCode }}\n\
         }} catch {{}}\n",
    );
    if relaunch {
        s.push_str(
            "if ($code -eq 0) {\n\
             \x20   Start-Sleep -Milliseconds 300\n\
             \x20   $relaunch = $env:KV_UPDATER_RELAUNCH\n\
             \x20   if ($relaunch -and (Test-Path -LiteralPath $relaunch)) {\n\
             \x20       try { Start-Process -FilePath $relaunch -WorkingDirectory (Split-Path -Parent $relaunch) -ErrorAction SilentlyContinue } catch {}\n\
             \x20   }\n\
             }\n",
        );
    }
    s
}

fn base64_encode(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = chunk.get(1).copied().unwrap_or(0) as u32;
        let b2 = chunk.get(2).copied().unwrap_or(0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 0x3F) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3F) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((n >> 6) & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(n & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

// ───────────────────────────── SHA-256（BCrypt） ─────────────────────────────

pub fn sha256_file(path: &Path) -> Result<String, String> {
    use windows::Win32::Security::Cryptography::*;
    let mut file = File::open(path).map_err(|e| format!("读取文件失败：{e}"))?;
    unsafe {
        let mut alg = BCRYPT_ALG_HANDLE::default();
        check_nt(BCryptOpenAlgorithmProvider(
            &mut alg,
            BCRYPT_SHA256_ALGORITHM,
            None,
            BCRYPT_OPEN_ALGORITHM_PROVIDER_FLAGS(0),
        ))
        .map_err(|e| format!("初始化 SHA-256 失败：{e}"))?;
        let _alg_guard = AlgGuard(alg);

        let mut obj_len = 0u32;
        let mut got = 0u32;
        check_nt(BCryptGetProperty(
            BCRYPT_HANDLE(alg.0),
            BCRYPT_OBJECT_LENGTH,
            Some(std::slice::from_raw_parts_mut(
                &mut obj_len as *mut u32 as *mut u8,
                4,
            )),
            &mut got,
            0,
        ))
        .map_err(|e| format!("读取哈希长度失败：{e}"))?;

        let mut obj = vec![0u8; obj_len as usize];
        let mut hash = BCRYPT_HASH_HANDLE::default();
        check_nt(BCryptCreateHash(alg, &mut hash, Some(&mut obj), None, 0))
            .map_err(|e| format!("创建哈希失败：{e}"))?;
        let _hash_guard = HashGuard(hash);

        let mut buf = vec![0u8; 128 * 1024];
        loop {
            let n = file
                .read(&mut buf)
                .map_err(|e| format!("读取文件失败：{e}"))?;
            if n == 0 {
                break;
            }
            check_nt(BCryptHashData(hash, &buf[..n], 0))
                .map_err(|e| format!("计算哈希失败：{e}"))?;
        }
        let mut digest = [0u8; 32];
        check_nt(BCryptFinishHash(hash, &mut digest, 0))
            .map_err(|e| format!("完成哈希失败：{e}"))?;
        Ok(digest.iter().map(|b| format!("{b:02x}")).collect())
    }
}

struct AlgGuard(windows::Win32::Security::Cryptography::BCRYPT_ALG_HANDLE);
impl Drop for AlgGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = windows::Win32::Security::Cryptography::BCryptCloseAlgorithmProvider(self.0, 0);
        }
    }
}

struct HashGuard(windows::Win32::Security::Cryptography::BCRYPT_HASH_HANDLE);
impl Drop for HashGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = windows::Win32::Security::Cryptography::BCryptDestroyHash(self.0);
        }
    }
}

fn check_nt(status: windows::Win32::Foundation::NTSTATUS) -> Result<(), String> {
    if status.0 >= 0 {
        Ok(())
    } else {
        Err(format!("NTSTATUS 0x{:08X}", status.0 as u32))
    }
}

// ───────────────────────────── WinHTTP GET ─────────────────────────────

struct HttpUrl {
    https: bool,
    host: String,
    port: u16,
    path: String,
}

fn parse_http_url(url: &str) -> Result<HttpUrl, String> {
    let url = url.trim();
    let (https, rest) = if let Some(r) = url.strip_prefix("https://") {
        (true, r)
    } else if let Some(r) = url.strip_prefix("http://") {
        (false, r)
    } else {
        return Err("更新源地址必须以 http:// 或 https:// 开头".into());
    };
    let (authority, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    if authority.is_empty()
        || authority.chars().any(|c| c.is_control() || c.is_whitespace())
    {
        return Err("更新源地址无效".into());
    }
    let (host, port) = if let Some(rest) = authority.strip_prefix('[') {
        let end = rest.find(']').ok_or_else(|| "更新源地址无效".to_string())?;
        let host = &rest[..end];
        let after = &rest[end + 1..];
        let port = match after.strip_prefix(':') {
            Some(p) => p.parse::<u16>().map_err(|_| "更新源端口无效".to_string())?,
            None if after.is_empty() => {
                if https { 443 } else { 80 }
            }
            None => return Err("更新源地址无效".into()),
        };
        (host.to_string(), port)
    } else if let Some((h, p)) = authority.rsplit_once(':') {
        let port = p.parse::<u16>().map_err(|_| "更新源端口无效".to_string())?;
        (h.to_string(), port)
    } else {
        (authority.to_string(), if https { 443 } else { 80 })
    };
    if host.is_empty() {
        return Err("更新源地址无效".into());
    }
    Ok(HttpUrl {
        https,
        host,
        port,
        path: path.to_string(),
    })
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

pub(crate) fn http_get(
    url: &str,
    max_bytes: u64,
    cancel: &AtomicBool,
    on_start: &mut dyn FnMut(Option<u64>),
    on_data: &mut dyn FnMut(&[u8]) -> Result<(), String>,
) -> Result<(), String> {
    use windows::Win32::Networking::WinHttp::*;
    use windows::core::PCWSTR;

    let parsed = parse_http_url(url)?;
    unsafe {
        let agent = wide("KakaView-Updater/1.0");
        let session = WinHttpOpen(
            PCWSTR(agent.as_ptr()),
            WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
            PCWSTR::null(),
            PCWSTR::null(),
            0,
        );
        let session = if session.is_null() {
            WinHttpOpen(
                PCWSTR(agent.as_ptr()),
                WINHTTP_ACCESS_TYPE_DEFAULT_PROXY,
                PCWSTR::null(),
                PCWSTR::null(),
                0,
            )
        } else {
            session
        };
        if session.is_null() {
            return Err("初始化网络会话失败".into());
        }
        let _session = HandleGuard(session);
        let _ = WinHttpSetTimeouts(session, 10_000, 15_000, 15_000, 30_000);

        let host = wide(&parsed.host);
        let connect = WinHttpConnect(session, PCWSTR(host.as_ptr()), parsed.port, 0);
        if connect.is_null() {
            return Err(format!("无法连接 {}", parsed.host));
        }
        let _connect = HandleGuard(connect);

        let verb = wide("GET");
        let path = wide(&parsed.path);
        let flags = if parsed.https {
            WINHTTP_FLAG_SECURE
        } else {
            WINHTTP_OPEN_REQUEST_FLAGS(0)
        };
        let request = WinHttpOpenRequest(
            connect,
            PCWSTR(verb.as_ptr()),
            PCWSTR(path.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            std::ptr::null(),
            flags,
        );
        if request.is_null() {
            return Err("创建网络请求失败".into());
        }
        let _request = HandleGuard(request);
        let redirect = WINHTTP_OPTION_REDIRECT_POLICY_ALWAYS.to_le_bytes();
        let _ = WinHttpSetOption(
            Some(request as *const c_void),
            WINHTTP_OPTION_REDIRECT_POLICY,
            Some(&redirect),
        );

        let send = WinHttpSendRequest(request, None, None, 0, 0, 0);
        if let Err(e) = send {
            return Err(format!("网络请求失败：{e}"));
        }
        WinHttpReceiveResponse(request, std::ptr::null_mut())
            .map_err(|e| format!("接收响应失败：{e}"))?;

        let mut status = 0u32;
        let mut status_len = std::mem::size_of::<u32>() as u32;
        WinHttpQueryHeaders(
            request,
            WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
            PCWSTR::null(),
            Some(&mut status as *mut u32 as *mut c_void),
            &mut status_len,
            std::ptr::null_mut(),
        )
        .map_err(|e| format!("读取响应状态失败：{e}"))?;
        if status != 200 {
            return Err(format!("服务器返回 HTTP {status}"));
        }

        let mut total = 0u32;
        let mut total_len = std::mem::size_of::<u32>() as u32;
        let has_total = WinHttpQueryHeaders(
            request,
            WINHTTP_QUERY_CONTENT_LENGTH | WINHTTP_QUERY_FLAG_NUMBER,
            PCWSTR::null(),
            Some(&mut total as *mut u32 as *mut c_void),
            &mut total_len,
            std::ptr::null_mut(),
        )
        .is_ok();
        on_start(has_total.then_some(u64::from(total)));

        let mut buf = vec![0u8; READ_CHUNK as usize];
        let mut read_total = 0u64;
        loop {
            if cancel.load(Ordering::Relaxed) {
                return Err("已取消下载".into());
            }
            let mut available = 0u32;
            WinHttpQueryDataAvailable(request, &mut available)
                .map_err(|e| format!("读取响应失败：{e}"))?;
            if available == 0 {
                break;
            }
            let want = available.min(READ_CHUNK);
            let mut got = 0u32;
            WinHttpReadData(
                request,
                buf.as_mut_ptr().cast(),
                want,
                &mut got,
            )
            .map_err(|e| format!("读取数据失败：{e}"))?;
            if got == 0 {
                break;
            }
            read_total += u64::from(got);
            if read_total > max_bytes {
                return Err("响应内容过大".into());
            }
            on_data(&buf[..got as usize])?;
        }
        Ok(())
    }
}

struct HandleGuard(*mut c_void);
impl Drop for HandleGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = windows::Win32::Networking::WinHttp::WinHttpCloseHandle(self.0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_compare_handles_padding_and_prefix() {
        assert!(is_newer("1.2.4", "1.2.3"));
        assert!(is_newer("v1.10.0", "1.9.9"));
        assert!(is_newer("2.0", "1.9.9"));
        assert!(!is_newer("1.0.0", "1.0.0"));
        assert!(!is_newer("1.0.0", "1.0.1"));
        assert!(is_newer("1.0.0.1", "1.0.0"));
    }

    #[test]
    fn manifest_parses_and_validates() {
        let m = parse_manifest(
            r#"{"version":"1.1.0","url":"KakaView-Setup-1.1.0.exe","sha256":"","size":10,"notes":"修复"}"#,
        )
        .unwrap();
        assert_eq!(m.version, "1.1.0");
        assert_eq!(m.notes, "修复");
        assert!(parse_manifest(r#"{"version":"","url":"a.exe"}"#).is_err());
        assert!(parse_manifest(r#"{"version":"1.0","url":"a.exe","sha256":"zz"}"#).is_err());
    }

    #[test]
    fn release_url_resolves_relative_to_feed() {
        assert_eq!(
            resolve_release_url("https://example.com/dl/latest.json", "KakaView-Setup-2.0.exe")
                .unwrap(),
            "https://example.com/dl/KakaView-Setup-2.0.exe"
        );
        assert_eq!(
            resolve_release_url("https://example.com/dl/latest.json", "https://cdn.example.com/a.exe")
                .unwrap(),
            "https://cdn.example.com/a.exe"
        );
    }

    #[test]
    fn installer_name_is_sanitized() {
        assert_eq!(
            installer_file_name("https://x/y/KakaView-Setup-1.2.0.exe?dl=1", "1.2.0"),
            "KakaView-Setup-1.2.0.exe"
        );
    }

    #[test]
    fn installer_script_is_ascii_and_uses_env_paths() {
        for relaunch in [false, true] {
            let script = build_installer_script(relaunch);
            assert!(script.is_ascii(), "script must be pure ASCII: {script}");
            assert!(script.contains("$env:KV_UPDATER_INSTALLER"));
            assert!(script.contains("Wait-Process -Id $pidToWait"));
            assert!(script.contains("/SUPPRESSMSGBOXES"));
            assert!(script.contains("/FORCECLOSEAPPLICATIONS"));
            assert!(script.contains("/NORESTARTAPPLICATIONS"));
            assert!(script.contains("KV_UPDATER_DIR"));
            assert_eq!(script.contains("Start-Process -FilePath $relaunch"), relaunch);
            let utf16: Vec<u8> = script.encode_utf16().flat_map(|u| u.to_le_bytes()).collect();
            let b64 = base64_encode(&utf16);
            assert!(!b64.is_empty() && b64.len() % 4 == 0);
        }
    }

    #[test]
    fn install_dir_detection_respects_uninstaller_and_dev_dirs() {
        let root = std::env::temp_dir().join(format!("kv-portable-check-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let inno_dir = root.join("已安装版");
        fs::create_dir_all(inno_dir.join("assets")).unwrap();
        fs::write(inno_dir.join("kakaview.exe"), b"exe").unwrap();
        fs::write(inno_dir.join("unins000.exe"), b"unins").unwrap();
        assert_eq!(install_dir_for_current_exe(&inno_dir.join("kakaview.exe")), Some(inno_dir.clone()));

        let no_assets = root.join("no-assets");
        fs::create_dir_all(&no_assets).unwrap();
        assert_eq!(install_dir_for_current_exe(&no_assets.join("kakaview.exe")), None);

        let portable = root.join("便携包目录");
        fs::create_dir_all(portable.join("assets")).unwrap();
        let portable_exe = portable.join("kakaview.exe");
        if inno_install_dir().is_none() {
            assert_eq!(install_dir_for_current_exe(&portable_exe), Some(portable.clone()));
        } else {
            assert_eq!(install_dir_for_current_exe(&portable_exe), None);
        }

        fs::write(portable.join("Cargo.toml"), b"[package]").unwrap();
        assert_eq!(install_dir_for_current_exe(&portable_exe), None);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn base64_matches_rfc4648_vectors() {
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(base64_encode(b"foobar"), "Zm9vYmFy");
    }

    #[cfg(windows)]
    #[test]
    fn launch_installer_rejects_missing_file_without_spawning() {
        let missing = std::env::temp_dir().join("kv-updater-does-not-exist-12345.exe");
        assert!(launch_installer(&missing).is_err());
        assert!(launch_installer_with(&missing, None, None).is_err());
    }

    #[test]
    fn github_repo_url_normalizes_to_release_feed() {
        assert_eq!(
            normalize_feed_url("https://github.com/owner/repo"),
            "https://github.com/owner/repo/releases/latest/download/latest.json"
        );
        assert_eq!(
            normalize_feed_url("https://github.com/owner/repo.git/"),
            "https://github.com/owner/repo/releases/latest/download/latest.json"
        );
        assert_eq!(
            normalize_feed_url("http://127.0.0.1:8765/latest.json"),
            "http://127.0.0.1:8765/latest.json"
        );
    }

    #[test]
    fn http_url_parser_handles_scheme_port_and_path() {
        let u = parse_http_url("https://example.com/a/b.json").unwrap();
        assert!(u.https && u.host == "example.com" && u.port == 443 && u.path == "/a/b.json");
        let u = parse_http_url("http://127.0.0.1:8080/x").unwrap();
        assert!(!u.https && u.host == "127.0.0.1" && u.port == 8080 && u.path == "/x");
        let u = parse_http_url("https://[::1]:8443/").unwrap();
        assert!(u.host == "::1" && u.port == 8443);
        assert!(parse_http_url("ftp://x/y").is_err());
    }

    #[test]
    fn sha256_matches_known_vector() {
        let path = std::env::temp_dir().join(format!("kv-updater-sha-{}.bin", std::process::id()));
        std::fs::write(&path, b"abc").unwrap();
        let hex = sha256_file(&path).unwrap();
        let _ = std::fs::remove_file(&path);
        assert_eq!(
            hex,
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn check_and_download_over_real_http() {
        use std::io::{BufRead, BufReader, Write as _};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let manifest = r#"{"version":"9.9.9","url":"pkg.exe","sha256":"ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad","size":3,"notes":"t"}"#;
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut request_line = String::new();
                reader.read_line(&mut request_line).unwrap();
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap() == 0 || line == "\r\n" {
                        break;
                    }
                }
                let (status, body): (&str, &[u8]) = if request_line.contains("/latest.json") {
                    ("200 OK", manifest.as_bytes())
                } else if request_line.contains("/pkg.exe") {
                    ("200 OK", b"abc")
                } else {
                    ("404 Not Found", b"")
                };
                let header = format!(
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                stream.write_all(header.as_bytes()).unwrap();
                stream.write_all(body).unwrap();
            }
        });

        let feed = format!("http://{addr}/latest.json");
        let manifest = check_for_update(&feed).unwrap();
        assert_eq!(manifest.version, "9.9.9");
        assert!(is_newer(&manifest.version, "1.0.0"));

        let dir = std::env::temp_dir().join(format!("kv-updater-http-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let downloaded = download_installer(&feed, &manifest, &dir, &|_, _| {}).unwrap();
        assert_eq!(fs::read(&downloaded).unwrap(), b"abc");
        let _ = fs::remove_dir_all(&dir);
        server.join().unwrap();
    }
}
