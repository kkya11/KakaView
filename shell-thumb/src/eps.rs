use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use image::RgbaImage;

use crate::input::{Reader, Source};
use crate::psd::fit_thumbnail;

const MAX_RENDER_EDGE: u32 = 1024;
const MAX_EPS_BYTES: u64 = 64 * 1024 * 1024;
const TIMEOUT: Duration = Duration::from_secs(8);

/// 用随包分发的 Ghostscript 渲染 EPS / 老式 PostScript AI 的首页。
///
/// 没有内嵌预览的老版 AI / EPS 只能靠 Ghostscript 才能真正出图；
/// 找不到 gswin64c.exe 时返回 None，由 Shell 回退到文件图标。
pub fn thumbnail(source: &Source, edge: u32) -> Option<RgbaImage> {
    let gs = find_ghostscript()?;
    let reader = source.open_reader()?;
    if reader.len() > MAX_EPS_BYTES {
        return None;
    }
    let (_bbox, dpi) = probe_geometry(&reader, edge)?;
    let work = std::env::temp_dir().join(format!(
        "kv-thumb-gs-{}-{:x}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    std::fs::create_dir_all(&work).ok()?;
    let input = work.join("input.eps");
    let output = work.join("out.png");
    let result = (|| -> Option<RgbaImage> {
        copy_to_file(&reader, &input)?;
        let status = run_gs(&gs, &input, &output, dpi)?;
        if !status {
            return None;
        }
        let img = image::open(&output).ok()?.into_rgba8();
        Some(fit_thumbnail(&img, edge))
    })();
    let _ = std::fs::remove_dir_all(&work);
    result
}

fn run_gs(gs: &Path, input: &Path, output: &Path, dpi: u32) -> Option<bool> {
    use std::os::windows::process::CommandExt;
    let mut child = Command::new(gs)
        .creation_flags(0x0800_0000)
        .arg("-dSAFER")
        .arg("-dBATCH")
        .arg("-dNOPAUSE")
        .arg("-dEPSCrop")
        .arg("-sDEVICE=png16m")
        .arg(format!("-r{dpi}"))
        .arg("-dTextAlphaBits=4")
        .arg("-dGraphicsAlphaBits=4")
        .arg(format!("-sOutputFile={}", output.display()))
        .arg(input)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let started = Instant::now();
    loop {
        match child.try_wait().ok()? {
            Some(exit) => return Some(exit.success()),
            None if started.elapsed() > TIMEOUT => {
                let _ = child.kill();
                let _ = child.wait();
                return Some(false);
            }
            None => std::thread::sleep(Duration::from_millis(20)),
        }
    }
}

fn copy_to_file(reader: &Reader, dest: &Path) -> Option<()> {
    let mut out = std::fs::File::create(dest).ok()?;
    let mut offset = 0u64;
    let mut buf = vec![0u8; 256 * 1024];
    let len = reader.len();
    while offset < len {
        let want = (buf.len() as u64).min(len - offset) as usize;
        if !reader.read_at(offset, &mut buf[..want]) {
            return None;
        }
        use std::io::Write;
        out.write_all(&buf[..want]).ok()?;
        offset += want as u64;
    }
    Some(())
}

/// 解析 `%%BoundingBox` / `%%HiResBoundingBox`，据此选 DPI 让渲染结果落在目标边长附近。
fn probe_geometry(reader: &Reader, edge: u32) -> Option<((f32, f32, f32, f32), u32)> {
    let head = reader.read_slice(0, reader.len().min(64 * 1024))?;
    let text = String::from_utf8_lossy(&head);
    let mut bbox = None;
    for line in text.lines() {
        let line = line.trim();
        let rest = if let Some(r) = line.strip_prefix("%%HiResBoundingBox:") {
            r
        } else if let Some(r) = line.strip_prefix("%%BoundingBox:") {
            r
        } else {
            continue;
        };
        let nums: Vec<f32> = rest
            .split_whitespace()
            .filter_map(|s| s.parse::<f32>().ok())
            .collect();
        if nums.len() >= 4 {
            let (x0, y0, x1, y1) = (nums[0], nums[1], nums[2], nums[3]);
            if x1 > x0 && y1 > y0 {
                bbox = Some((x0, y0, x1, y1));
                // HiRes 优先，命中即用
                if line.starts_with("%%HiRes") {
                    break;
                }
            }
        }
    }
    let (x0, y0, x1, y1) = bbox?;
    let long_pt = (x1 - x0).max(y1 - y0).max(1.0);
    let target = edge.clamp(16, MAX_RENDER_EDGE) as f32;
    // 2 倍超采样后由 fit_thumbnail 缩小，边缘更干净；上限 600dpi 防止异常 BoundingBox 撑爆内存
    let dpi = (target * 2.0 * 72.0 / long_pt).clamp(24.0, 600.0);
    Some(((x0, y0, x1, y1), dpi.round() as u32))
}

fn find_ghostscript() -> Option<PathBuf> {
    let mut roots: Vec<PathBuf> = Vec::new();
    if let Some(custom) = std::env::var_os("KAKAVIEW_GS_DIR").filter(|v| !v.is_empty()) {
        roots.push(PathBuf::from(custom));
    } else {
        if let Some(dir) = self_dll_dir() {
            roots.push(dir.join("gs"));
            if let Some(parent) = dir.parent() {
                roots.push(parent.join("gs"));
                if let Some(grand) = parent.parent() {
                    roots.push(grand.join("assets").join("gs"));
                }
            }
        }
        if let Some(local) = std::env::var_os("LOCALAPPDATA") {
            roots.push(
                PathBuf::from(local)
                    .join("KakaView")
                    .join("runtime")
                    .join("gs"),
            );
        }
    }
    roots.into_iter().map(|root| root.join("bin").join("gswin64c.exe")).find(|p| {
        p.is_file()
            && p.parent()
                .is_some_and(|bin| bin.join("gsdll64.dll").is_file())
    })
}

fn self_dll_dir() -> Option<PathBuf> {
    use windows::Win32::Foundation::HMODULE;
    use windows::Win32::System::LibraryLoader::{GetModuleFileNameW, GetModuleHandleExW};
    unsafe {
        let mut hmod = HMODULE::default();
        GetModuleHandleExW(
            windows::Win32::System::LibraryLoader::GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS
                | windows::Win32::System::LibraryLoader::GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
            windows::core::PCWSTR(self_dll_dir as *const u16),
            &mut hmod,
        )
        .ok()?;
        let mut buf = [0u16; 1024];
        let n = GetModuleFileNameW(Some(hmod), &mut buf) as usize;
        if n == 0 || n >= buf.len() {
            return None;
        }
        PathBuf::from(String::from_utf16_lossy(&buf[..n]))
            .parent()
            .map(|p| p.to_path_buf())
    }
}
