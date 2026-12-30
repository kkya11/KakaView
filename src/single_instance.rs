//! 单实例合并：资源管理器双击或右键“打开”多个文件时，汇入已在运行的咔看窗口，不重复开进程。
//! 使用 Windows 本机命名管道（不走网络端口，无防火墙弹窗），协议为定长头 + 定长体，稳定可靠。
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::Duration;

#[cfg(windows)]
const DEFAULT_PIPE_BASE: &str = r"\\.\pipe\KakaView.SingleInstance.v1";
#[cfg(windows)]
const DEFAULT_MUTEX_BASE: &str = r"Local\KakaView.SingleInstance.Mutex.v1";

#[cfg(windows)]
fn ipc_scope_key() -> Option<String> {
    for key in ["KAKAVIEW_PIPE_NAME", "KAKAVIEW_CONFIG_DIR"] {
        if let Some(val) = std::env::var_os(key).filter(|v| !v.is_empty()) {
            return Some(format!("{key}={}", val.to_string_lossy()));
        }
    }
    if std::env::var_os("KAKAVIEW_ISOLATED").is_some_and(|v| v != "0" && !v.is_empty()) {
        return Some("isolated=1".to_string());
    }
    None
}

#[cfg(windows)]
fn scoped_ipc_name(base: &str) -> String {
    match ipc_scope_key() {
        None => base.to_string(),
        Some(scope) => {
            use std::hash::{Hash, Hasher};
            let mut hasher = std::collections::hash_map::DefaultHasher::new();
            scope.hash(&mut hasher);
            format!("{base}.{:08x}", (hasher.finish() & 0xFFFF_FFFF) as u32)
        }
    }
}

#[cfg(windows)]
fn pipe_name() -> String {
    // KAKAVIEW_PIPE_NAME 若已直接给出完整管道名（含 \\.\pipe\），直接使用原名（加隔离哈希）
    if let Some(custom) = std::env::var_os("KAKAVIEW_PIPE_NAME").filter(|v| !v.is_empty()) {
        let raw = custom.to_string_lossy().to_string();
        let full = if raw.starts_with(r"\\.\pipe\") {
            raw
        } else {
            format!(r"\\.\pipe\{raw}")
        };
        if std::env::var_os("KAKAVIEW_CONFIG_DIR").is_some_and(|v| !v.is_empty())
            || std::env::var_os("KAKAVIEW_ISOLATED").is_some_and(|v| v != "0" && !v.is_empty())
        {
            return scoped_ipc_name(&full);
        }
        return full;
    }
    scoped_ipc_name(DEFAULT_PIPE_BASE)
}

#[cfg(windows)]
fn mutex_name() -> String {
    scoped_ipc_name(DEFAULT_MUTEX_BASE)
}

/// 尝试把文件列表交给已运行的实例。成功送达并唤醒窗口则返回 true（本进程可直接退出）。
pub fn try_forward(paths: &[PathBuf]) -> bool {
    #[cfg(windows)]
    {
        windows_ipc::try_forward(paths)
    }
    #[cfg(not(windows))]
    {
        let _ = paths;
        false
    }
}

/// 检查是否已有其他实例在监听管道（仅在无文件参数启动时用于聚焦已有窗口）。
pub fn existing_instance_running() -> bool {
    #[cfg(windows)]
    {
        windows_ipc::pipe_exists()
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// 启动后台监听线程；返回接收器供 UI 主循环轮询。
/// 收到新文件时必须立即 `egui_ctx.request_repaint()` 唤醒深度休眠（0% 空闲 CPU）的事件循环，
/// 否则双击第二个文件后画面要等到用户动一下鼠标才会刷新。
pub fn start_server(egui_ctx: eframe::egui::Context) -> Receiver<Vec<PathBuf>> {
    let (tx, rx) = mpsc::channel();
    #[cfg(windows)]
    {
        thread::Builder::new()
            .name("kakaview-ipc".into())
            .spawn(move || windows_ipc::serve_loop(tx, egui_ctx))
            .ok();
    }
    #[cfg(not(windows))]
    {
        let _ = egui_ctx;
    }
    rx
}

pub fn activate_existing_window() {
    #[cfg(windows)]
    windows_ipc::activate_window();
}

pub fn normalize_arg_paths(raw: &[String]) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for a in raw {
        if a.starts_with("--") {
            continue;
        }
        let p = PathBuf::from(a.trim_matches('"'));
        if p.exists() {
            out.push(normalize_canonical(&p));
        }
    }
    out
}

pub fn normalize_canonical(p: &Path) -> PathBuf {
    let c = p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
    #[cfg(windows)]
    {
        let s = c.to_string_lossy();
        if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
            return PathBuf::from(format!(r"\\{rest}"));
        } else if let Some(rest) = s.strip_prefix(r"\\?\") {
            return PathBuf::from(rest);
        }
    }
    c
}

#[cfg(windows)]
mod windows_ipc {
    use super::*;
    use std::os::windows::io::FromRawHandle;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use windows::Win32::Foundation::{
        CloseHandle, ERROR_PIPE_BUSY, ERROR_PIPE_CONNECTED, GENERIC_WRITE, GetLastError, HANDLE,
    };
    use windows::Win32::Storage::FileSystem::{
        CreateFileW, FILE_FLAGS_AND_ATTRIBUTES, FILE_SHARE_MODE, OPEN_EXISTING, PIPE_ACCESS_INBOUND,
    };
    use windows::Win32::System::Pipes::{
        ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, GetNamedPipeServerProcessId,
        PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_WAIT, WaitNamedPipeW,
    };
    use windows::Win32::System::Threading::{
        CreateMutexW, OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
        QueryFullProcessImageNameW,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        FindWindowW, IsIconic, IsWindow, SW_RESTORE, SetForegroundWindow, ShowWindowAsync,
    };
    use windows::core::{PCWSTR, PWSTR};

    const MAX_INFLIGHT_CONNECTIONS: usize = 32;

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    struct HandleGuard(HANDLE);

    impl Drop for HandleGuard {
        fn drop(&mut self) {
            if !self.0.is_invalid() {
                unsafe {
                    let _ = CloseHandle(self.0);
                }
            }
        }
    }

    fn ensure_mutex() {
        unsafe {
            let name = wide(&mutex_name());
            let _ = CreateMutexW(None, false, PCWSTR(name.as_ptr()));
        }
    }

    fn process_image_path(pid: u32) -> Option<PathBuf> {
        if pid == 0 {
            return None;
        }
        unsafe {
            let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
            let _guard = HandleGuard(h);
            let mut buf = vec![0u16; 1024];
            let mut len = buf.len() as u32;
            QueryFullProcessImageNameW(
                h,
                PROCESS_NAME_WIN32,
                PWSTR(buf.as_mut_ptr()),
                &mut len,
            )
            .ok()?;
            buf.truncate(len as usize);
            Some(PathBuf::from(String::from_utf16_lossy(&buf)))
        }
    }

    fn path_equals_ci(a: &Path, b: &Path) -> bool {
        a.to_string_lossy()
            .eq_ignore_ascii_case(&b.to_string_lossy())
    }

    fn is_trusted_server_pid(pid: u32) -> bool {
        if pid == std::process::id() {
            return true;
        }
        let Some(server_exe) = process_image_path(pid) else {
            return false;
        };
        if let Ok(self_exe) = std::env::current_exe()
            && path_equals_ci(&server_exe, &self_exe)
        {
            return true;
        }
        server_exe
            .file_name()
            .is_some_and(|n| n.to_string_lossy().eq_ignore_ascii_case("kakaview.exe"))
    }

    fn pipe_server_is_trusted(pipe: HANDLE) -> bool {
        let mut pid = 0u32;
        if unsafe { GetNamedPipeServerProcessId(pipe, &mut pid) }.is_err() {
            return false;
        }
        is_trusted_server_pid(pid)
    }

    pub fn pipe_exists() -> bool {
        ensure_mutex();
        unsafe {
            let wname = wide(&pipe_name());
            let ready = WaitNamedPipeW(PCWSTR(wname.as_ptr()), 120).as_bool();
            let err = GetLastError();
            if !ready && err != ERROR_PIPE_BUSY {
                return false;
            }
            let h = CreateFileW(
                PCWSTR(wname.as_ptr()),
                GENERIC_WRITE.0,
                FILE_SHARE_MODE(0),
                None,
                OPEN_EXISTING,
                FILE_FLAGS_AND_ATTRIBUTES(0),
                None,
            );
            match h {
                Ok(h) => {
                    let _guard = HandleGuard(h);
                    pipe_server_is_trusted(h)
                }
                Err(_) => GetLastError() == ERROR_PIPE_BUSY,
            }
        }
    }

    pub fn try_forward(paths: &[PathBuf]) -> bool {
        ensure_mutex();
        let wname = wide(&pipe_name());
        let deadline = std::time::Instant::now() + Duration::from_millis(1600);
        loop {
            unsafe {
                let h = CreateFileW(
                    PCWSTR(wname.as_ptr()),
                    GENERIC_WRITE.0,
                    FILE_SHARE_MODE(0),
                    None,
                    OPEN_EXISTING,
                    FILE_FLAGS_AND_ATTRIBUTES(0),
                    None,
                );
                if let Ok(h) = h {
                    if !pipe_server_is_trusted(h) {
                        let _ = CloseHandle(h);
                        return false;
                    }
                    let mut f = std::fs::File::from_raw_handle(h.0 as *mut std::ffi::c_void);
                    let payload = encode_paths(paths);
                    let ok = std::io::Write::write_all(&mut f, &payload).is_ok()
                        && std::io::Write::flush(&mut f).is_ok();
                    drop(f); // closes handle
                    if ok {
                        // 给服务端极短处理时间后把已有窗口置前
                        thread::sleep(Duration::from_millis(40));
                        activate_window();
                        return true;
                    }
                } else {
                    let err = GetLastError();
                    // 没有已运行实例时管道不存在，立即进入正常启动路径。
                    // 把 ERROR_FILE_NOT_FOUND 放进重试条件会让每次默认看图器
                    // 双击无条件空等约 1.6 秒。
                    if err != ERROR_PIPE_BUSY {
                        return false;
                    }
                    let _ = WaitNamedPipeW(PCWSTR(wname.as_ptr()), 250);
                }
            }
            if std::time::Instant::now() >= deadline {
                return false;
            }
            thread::sleep(Duration::from_millis(50));
        }
    }

    #[cfg(test)]
    pub fn encode_paths_for_test(paths: &[PathBuf]) -> Vec<u8> {
        encode_paths(paths)
    }

    fn encode_paths(paths: &[PathBuf]) -> Vec<u8> {
        let mut body = Vec::new();
        let n = paths.len().min(4096) as u32;
        body.extend_from_slice(&n.to_le_bytes());
        for p in paths.iter().take(4096) {
            let s = p.to_string_lossy();
            let mut len = s.len().min(32768);
            while !s.is_char_boundary(len) {
                len -= 1;
            }
            body.extend_from_slice(&(len as u32).to_le_bytes());
            body.extend_from_slice(&s.as_bytes()[..len]);
        }
        let mut out = Vec::with_capacity(8 + body.len());
        out.extend_from_slice(b"KKV1");
        out.extend_from_slice(&(body.len() as u32).to_le_bytes());
        out.extend_from_slice(&body);
        out
    }

    fn decode_body(body: &[u8]) -> Option<Vec<PathBuf>> {
        if body.len() < 4 {
            return None;
        }
        let n = u32::from_le_bytes([body[0], body[1], body[2], body[3]]) as usize;
        let mut off = 4usize;
        let mut out = Vec::new();
        for _ in 0..n.min(4096) {
            if off + 4 > body.len() {
                break;
            }
            let len = u32::from_le_bytes([body[off], body[off + 1], body[off + 2], body[off + 3]])
                as usize;
            off += 4;
            if off + len > body.len() || len > 32768 {
                break;
            }
            if let Ok(s) = std::str::from_utf8(&body[off..off + len]) {
                out.push(PathBuf::from(s));
            }
            off += len;
        }
        if out.is_empty() { None } else { Some(out) }
    }

    fn handle_connection(
        h: HANDLE,
        tx: &mpsc::Sender<Vec<PathBuf>>,
        egui_ctx: &eframe::egui::Context,
        active: &AtomicUsize,
    ) {
        struct ActiveGuard<'a>(&'a AtomicUsize);
        impl Drop for ActiveGuard<'_> {
            fn drop(&mut self) {
                self.0.fetch_sub(1, Ordering::SeqCst);
            }
        }
        let _active_guard = ActiveGuard(active);
        let guard = HandleGuard(h);
        let mut f = unsafe { std::fs::File::from_raw_handle(guard.0.0 as *mut std::ffi::c_void) };
        std::mem::forget(guard); // File 接管关闭句柄，避免重复 CloseHandle

        let mut header = [0u8; 8];
        if std::io::Read::read_exact(&mut f, &mut header).is_ok() && &header[0..4] == b"KKV1" {
            let blen = u32::from_le_bytes([header[4], header[5], header[6], header[7]]) as usize;
            if blen >= 4 && blen <= 8 * 1024 * 1024 {
                let mut body = vec![0u8; blen];
                if std::io::Read::read_exact(&mut f, &mut body).is_ok()
                    && let Some(paths) = decode_body(&body)
                {
                    if tx.send(paths).is_ok() {
                        // 唤醒 0% CPU 休眠中的 egui 事件循环，让 logic() 立即消费新路径并开图
                        egui_ctx.request_repaint();
                        activate_window();
                    }
                }
            }
        }
        // 主动断开，让客户端 flush/write 立即完成
        unsafe {
            let _ = DisconnectNamedPipe(h);
        }
        drop(f);
    }

    pub fn serve_loop(tx: mpsc::Sender<Vec<PathBuf>>, egui_ctx: eframe::egui::Context) {
        ensure_mutex();
        let wname = wide(&pipe_name());
        let active = Arc::new(AtomicUsize::new(0));
        loop {
            unsafe {
                let h = CreateNamedPipeW(
                    PCWSTR(wname.as_ptr()),
                    PIPE_ACCESS_INBOUND,
                    PIPE_TYPE_BYTE
                        | PIPE_READMODE_BYTE
                        | PIPE_WAIT
                        | PIPE_REJECT_REMOTE_CLIENTS,
                    64,
                    65536,
                    1048576,
                    4000,
                    None,
                );
                if h.is_invalid() {
                    thread::sleep(Duration::from_millis(400));
                    continue;
                }
                let guard = HandleGuard(h);
                let connected = ConnectNamedPipe(h, None);
                if connected.is_err() && GetLastError() != ERROR_PIPE_CONNECTED {
                    continue;
                }
                if active.load(Ordering::SeqCst) >= MAX_INFLIGHT_CONNECTIONS {
                    // 慢连接/恶意连接占满处理名额时立即断开新连接，绝不阻塞 accept 主循环
                    let _ = DisconnectNamedPipe(h);
                    continue;
                }
                let raw_val = guard.0.0 as usize;
                std::mem::forget(guard);
                active.fetch_add(1, Ordering::SeqCst);
                let tx_c = tx.clone();
                let ctx_c = egui_ctx.clone();
                let active_c = Arc::clone(&active);
                if thread::Builder::new()
                    .name("kakaview-ipc-conn".into())
                    .spawn(move || {
                        handle_connection(
                            HANDLE(raw_val as *mut std::ffi::c_void),
                            &tx_c,
                            &ctx_c,
                            &active_c,
                        )
                    })
                    .is_err()
                {
                    active.fetch_sub(1, Ordering::SeqCst);
                    let _ = CloseHandle(HANDLE(raw_val as *mut std::ffi::c_void));
                }
            }
        }
    }

    pub fn activate_window() {
        unsafe {
            for name in ["KakaView", "咔看 KakaView"] {
                let title = wide(name);
                if let Ok(h) = FindWindowW(None, PCWSTR(title.as_ptr())) {
                    if IsWindow(Some(h)).as_bool() {
                        if IsIconic(h).as_bool() {
                            let _ = ShowWindowAsync(h, SW_RESTORE);
                        }
                        let _ = SetForegroundWindow(h);
                        break;
                    }
                }
            }
        }
    }
}

#[cfg(all(test, windows))]
mod tests {
    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn pipe_name_defaults_and_isolates() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let prev_pipe = std::env::var_os("KAKAVIEW_PIPE_NAME");
        let prev_cfg = std::env::var_os("KAKAVIEW_CONFIG_DIR");
        let prev_iso = std::env::var_os("KAKAVIEW_ISOLATED");
        struct RestoreEnv {
            prev_pipe: Option<std::ffi::OsString>,
            prev_cfg: Option<std::ffi::OsString>,
            prev_iso: Option<std::ffi::OsString>,
        }
        impl Drop for RestoreEnv {
            fn drop(&mut self) {
                // SAFETY: 持有 ENV_LOCK，测试结束时恢复全部相关环境变量
                unsafe {
                    match self.prev_pipe.take() {
                        Some(v) => std::env::set_var("KAKAVIEW_PIPE_NAME", v),
                        None => std::env::remove_var("KAKAVIEW_PIPE_NAME"),
                    }
                    match self.prev_cfg.take() {
                        Some(v) => std::env::set_var("KAKAVIEW_CONFIG_DIR", v),
                        None => std::env::remove_var("KAKAVIEW_CONFIG_DIR"),
                    }
                    match self.prev_iso.take() {
                        Some(v) => std::env::set_var("KAKAVIEW_ISOLATED", v),
                        None => std::env::remove_var("KAKAVIEW_ISOLATED"),
                    }
                }
            }
        }
        let _restore = RestoreEnv {
            prev_pipe,
            prev_cfg,
            prev_iso,
        };

        // SAFETY: 持有 ENV_LOCK，串行修改本测试环境变量
        unsafe {
            std::env::remove_var("KAKAVIEW_PIPE_NAME");
            std::env::remove_var("KAKAVIEW_CONFIG_DIR");
            std::env::remove_var("KAKAVIEW_ISOLATED");
        }
        let default_name = super::pipe_name();
        assert_eq!(default_name, r"\\.\pipe\KakaView.SingleInstance.v1");
        unsafe { std::env::set_var("KAKAVIEW_CONFIG_DIR", r"C:\Temp\kv-isolated-test") };
        let isolated = super::pipe_name();
        assert_ne!(isolated, default_name);
        assert!(isolated.starts_with(r"\\.\pipe\KakaView.SingleInstance.v1."));
        unsafe { std::env::remove_var("KAKAVIEW_CONFIG_DIR") };
    }

    #[test]
    fn encode_paths_truncates_on_utf8_boundary() {
        // "C:\\" 3 字节 + 10921 个汉字（32763 字节）= 32766 字节，第 10922 个汉字占 32766..32769，
        // 32768 落在该汉字内部，截断应回退到 32766 的字节边界。
        let long_name = format!("C:\\{}tail.png", "狮".repeat(10922));
        let encoded =
            super::windows_ipc::encode_paths_for_test(&[std::path::PathBuf::from(long_name)]);
        assert_eq!(&encoded[0..4], b"KKV1");
        let body = &encoded[8..];
        let path_len = u32::from_le_bytes([body[4], body[5], body[6], body[7]]) as usize;
        assert_eq!(path_len, 32766);
        assert!(std::str::from_utf8(&body[8..8 + path_len]).is_ok());
        assert_eq!(path_len % 3, 0);
    }
}
