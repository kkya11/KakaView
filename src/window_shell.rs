//! 自绘标题栏与 Windows 原生窗框行为。

use std::os::windows::ffi::OsStrExt;
use std::sync::atomic::{AtomicU32, Ordering};

use raw_window_handle::HasWindowHandle;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{
    DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUNDSMALL, DwmSetWindowAttribute,
};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromRect, MonitorFromWindow,
    RDW_INTERNALPAINT, RedrawWindow,
};
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass};
use windows::Win32::UI::WindowsAndMessaging::{
    GetWindowLongPtrW, GetWindowRect, GWL_STYLE, HTBOTTOM, HTBOTTOMLEFT, HTBOTTOMRIGHT, HTCAPTION,
    HTCLIENT, HTLEFT, HTRIGHT, HTTOP, HTTOPLEFT, HTTOPRIGHT, IsZoomed, PostMessageW,
    SPI_GETCLIENTAREAANIMATION, SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER,
    SetWindowPos, SystemParametersInfoW, WM_APP, WM_ERASEBKGND, WM_KEYDOWN, WM_NCCALCSIZE, WM_NCDESTROY,
    WM_NCHITTEST, WM_SYSKEYDOWN, WS_POPUP, NCCALCSIZE_PARAMS,
};
use windows::core::BOOL;

pub const HEADER_HEIGHT: f32 = 44.0;

const SHELL_SUBCLASS: usize = 1;
const WM_KV_WAKE_REPAINT: u32 = WM_APP + 0x4B;
static CAPTION_WIDTH: AtomicU32 = AtomicU32::new(0);
static MAIN_HWND_PTR: std::sync::atomic::AtomicIsize = std::sync::atomic::AtomicIsize::new(0);
static LAST_WAKE_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static PASTE_CHORD_COUNT: AtomicU32 = AtomicU32::new(0);

/// egui-winit 在剪贴板为纯图片/文件时不发 Ctrl+V 的 Key 事件，原生消息层旁路记录一次粘贴组合键。
pub fn take_native_paste_chords() -> u32 {
    PASTE_CHORD_COUNT.swap(0, Ordering::Relaxed)
}
/// 额外可拖动区间（相对窗口左边缘的逻辑像素 x0, x1），最多 4 段
static EXTRA_BANDS: std::sync::Mutex<[(f32, f32); 4]> = std::sync::Mutex::new([(0.0, 0.0); 4]);
/// 标题栏拖动区里需要抠出的可点击控件横向区间（逻辑像素 x0, x1），最多 4 段
static CAPTION_HOLES: std::sync::Mutex<[(f32, f32); 4]> = std::sync::Mutex::new([(0.0, 0.0); 4]);

/// x = 0 到右侧可点击控件起点，单位为 egui 逻辑点。传入零可禁用标题栏拖动。
pub fn set_caption_width(logical_points: f32) {
    CAPTION_WIDTH.store(logical_points.max(0.0).to_bits(), Ordering::Relaxed);
}

/// 设置额外的可拖动区间（避开按钮与下拉菜单区域）。
pub fn set_caption_extra_bands(bands: &[(f32, f32)]) {
    if let Ok(mut b) = EXTRA_BANDS.lock() {
        for slot in b.iter_mut() {
            *slot = (0.0, 0.0);
        }
        for (i, &(x0, x1)) in bands.iter().take(4).enumerate() {
            b[i] = (x0.max(0.0), x1.max(x0));
        }
    }
}

/// 在标题栏拖动区内设置不触发 HTCAPTION 的横向可点击区间（例如左上角的返回 Logo 按钮）。
pub fn set_caption_exclusions(bands: &[(f32, f32)]) {
    if let Ok(mut b) = CAPTION_HOLES.lock() {
        for slot in b.iter_mut() {
            *slot = (0.0, 0.0);
        }
        for (i, &(x0, x1)) in bands.iter().take(4).enumerate() {
            b[i] = (x0.max(0.0), x1.max(x0));
        }
    }
}

/// 让 Windows 原生右键菜单 / 系统控件跟随暗色模式。
pub fn set_immersive_dark(hwnd: HWND, dark: bool) {
    use windows::Win32::Graphics::Dwm::DwmSetWindowAttribute;
    const DWMWA_USE_IMMERSIVE_DARK_MODE: windows::Win32::Graphics::Dwm::DWMWINDOWATTRIBUTE =
        windows::Win32::Graphics::Dwm::DWMWINDOWATTRIBUTE(20);
    let val: i32 = if dark { 1 } else { 0 };
    unsafe {
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            std::ptr::from_ref(&val).cast(),
            std::mem::size_of_val(&val) as u32,
        );
    }
}

pub fn client_animations_enabled() -> bool {
    let mut enabled = BOOL(1);
    unsafe {
        SystemParametersInfoW(
            SPI_GETCLIENTAREAANIMATION,
            0,
            Some((&mut enabled as *mut BOOL).cast()),
            Default::default(),
        )
        .is_err()
            || enabled.as_bool()
    }
}

pub fn enable_high_dpi() {
    use windows::Win32::UI::HiDpi::{
        DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, DPI_AWARENESS_CONTEXT_SYSTEM_AWARE,
        SetProcessDpiAwarenessContext,
    };
    unsafe {
        if SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2).is_err() {
            let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_SYSTEM_AWARE);
        }
    }
}

/// 主显示器工作区大小（逻辑点）。用于按屏幕大小决定窗口初始 / 最小尺寸：
/// 1366×768 @150%（约 910×512 逻辑点）这类小屏上，写死的 1280×800 会被裁掉底栏。
pub fn primary_work_area_logical() -> Option<(f32, f32)> {
    use windows::Win32::Graphics::Gdi::{MONITOR_DEFAULTTOPRIMARY, MonitorFromPoint};
    use windows::Win32::UI::HiDpi::GetDpiForSystem;
    unsafe {
        let mon = MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY);
        let mut mi = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            rcMonitor: RECT::default(),
            rcWork: RECT::default(),
            dwFlags: 0,
        };
        if !GetMonitorInfoW(mon, &mut mi).as_bool() {
            return None;
        }
        let w = mi.rcWork.right - mi.rcWork.left;
        let h = mi.rcWork.bottom - mi.rcWork.top;
        if w <= 0 || h <= 0 {
            return None;
        }
        let dpi = GetDpiForSystem();
        let scale = if dpi > 0 { dpi as f32 / 96.0 } else { 1.0 };
        Some((w as f32 / scale, h as f32 / scale))
    }
}

/// 从任意线程可靠唤醒主窗口重绘：投递自定义消息唤醒 winit 的 MsgWaitForMultipleObjectsEx，
/// 在窗口子类化过程中调用 RDW_INTERNALPAINT（由标准 WM_PAINT 驱动 RedrawRequested），
/// 不经过 eframe 的跨线程 pass 号过期检查，也不同步重入绘制。
pub fn wake_repaint() {
    let hwnd_raw = MAIN_HWND_PTR.load(Ordering::Relaxed);
    if hwnd_raw == 0 {
        return;
    }
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    let last = LAST_WAKE_MS.load(Ordering::Relaxed);
    if now_ms.saturating_sub(last) < 8 {
        return;
    }
    if LAST_WAKE_MS
        .compare_exchange(last, now_ms, Ordering::Relaxed, Ordering::Relaxed)
        .is_err()
    {
        return;
    }
    unsafe {
        let _ = PostMessageW(
            Some(HWND(hwnd_raw as *mut std::ffi::c_void)),
            WM_KV_WAKE_REPAINT,
            WPARAM(0),
            LPARAM(0),
        );
    }
}

pub fn from_cc(cc: &eframe::CreationContext<'_>) -> Option<HWND> {
    let window = cc.winit_window()?;
    let handle = window.window_handle().ok()?;
    let raw_window_handle::RawWindowHandle::Win32(win32) = handle.as_raw() else {
        return None;
    };
    let hwnd = HWND(win32.hwnd.get() as *mut std::ffi::c_void);
    MAIN_HWND_PTR.store(hwnd.0 as isize, Ordering::Relaxed);
    unsafe {
        if SetWindowSubclass(hwnd, Some(shell_proc), SHELL_SUBCLASS, 0).as_bool() {
            // Win11 支持系统小圆角，Win10 保持方角。保留 DWM 原生投影以及缩放、贴靠行为。
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWA_WINDOW_CORNER_PREFERENCE,
                std::ptr::from_ref(&DWMWCP_ROUNDSMALL).cast(),
                std::mem::size_of_val(&DWMWCP_ROUNDSMALL) as u32,
            );
            let _ = SetWindowPos(
                hwnd,
                None,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
            );
        }
    }
    center_on_work_area(hwnd);
    set_window_icon(hwnd);
    Some(hwnd)
}

unsafe extern "system" fn shell_proc(
    hwnd: HWND,
    msg: u32,
    wp: WPARAM,
    lp: LPARAM,
    _: usize,
    _: usize,
) -> LRESULT {
    unsafe {
        match msg {
            WM_KV_WAKE_REPAINT => {
                let _ = RedrawWindow(Some(hwnd), None, None, RDW_INTERNALPAINT);
                return LRESULT(0);
            }
            WM_NCCALCSIZE => {
                // 客户区铺满整个窗口矩形，避免 winit 无边框阴影的 top/bottom +1 让 DWM 把画面纵向压 1px。
                if IsZoomed(hwnd).as_bool() {
                    let proposed = if wp.0 != 0 {
                        &(*(lp.0 as *const NCCALCSIZE_PARAMS)).rgrc[0]
                    } else {
                        &*(lp.0 as *const RECT)
                    };
                    let mon = MonitorFromRect(proposed, MONITOR_DEFAULTTONEAREST);
                    let mut mi = MONITORINFO {
                        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                        ..Default::default()
                    };
                    if !mon.is_invalid()
                        && windows::Win32::Graphics::Gdi::GetMonitorInfoW(mon, &mut mi).as_bool()
                    {
                        let rc = if wp.0 != 0 {
                            &mut (*(lp.0 as *mut NCCALCSIZE_PARAMS)).rgrc[0]
                        } else {
                            &mut *(lp.0 as *mut RECT)
                        };
                        *rc = mi.rcWork;
                    }
                }
                return LRESULT(0);
            }
            WM_NCHITTEST => {
                let caption_width = f32::from_bits(CAPTION_WIDTH.load(Ordering::Relaxed));
                if let Some(hit) = shell_hit_test(hwnd, lp, caption_width > 0.0) {
                    return LRESULT(hit as isize);
                }
            }
            WM_ERASEBKGND => return LRESULT(1),
            WM_KEYDOWN | WM_SYSKEYDOWN => {
                // 长按重复（lParam bit 30 == 1）不计入，一次按住只粘贴一次。
                let repeat = (lp.0 as usize) & (1 << 30) != 0;
                if !repeat {
                    use windows::Win32::UI::Input::KeyboardAndMouse::{
                        GetKeyState, VK_CONTROL, VK_INSERT, VK_SHIFT, VK_V,
                    };
                    let vk = wp.0 as u16;
                    let ctrl_down = GetKeyState(VK_CONTROL.0 as i32) < 0;
                    let shift_down = GetKeyState(VK_SHIFT.0 as i32) < 0;
                    if (vk == VK_V.0 && ctrl_down) || (vk == VK_INSERT.0 && shift_down) {
                        PASTE_CHORD_COUNT.fetch_add(1, Ordering::Relaxed);
                    }
                }
            }
            WM_NCDESTROY => {
                MAIN_HWND_PTR.store(0, Ordering::Relaxed);
                let _ = RemoveWindowSubclass(hwnd, Some(shell_proc), SHELL_SUBCLASS);
            }
            _ => {}
        }
        DefSubclassProc(hwnd, msg, wp, lp)
    }
}

unsafe fn is_borderless_fullscreen(hwnd: HWND, frame: &RECT) -> bool {
    if !unsafe { IsZoomed(hwnd) }.as_bool() {
        let style = unsafe { GetWindowLongPtrW(hwnd, GWL_STYLE) } as u32;
        if style & WS_POPUP.0 != 0 {
            return true;
        }
        let mon = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
        let mut mi = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if unsafe { GetMonitorInfoW(mon, &mut mi) }.as_bool() {
            let mh = mi.rcMonitor.bottom - mi.rcMonitor.top;
            let mw = mi.rcMonitor.right - mi.rcMonitor.left;
            let fh = frame.bottom - frame.top;
            let fw = frame.right - frame.left;
            if fh >= mh && fw >= mw {
                return true;
            }
        }
    }
    false
}

unsafe fn shell_hit_test(hwnd: HWND, lp: LPARAM, allow_caption: bool) -> Option<u32> {
    let mut frame = RECT::default();
    unsafe { GetWindowRect(hwnd, &mut frame) }.ok()?;
    let pt = POINT {
        x: (lp.0 & 0xFFFF) as i16 as i32,
        y: ((lp.0 >> 16) & 0xFFFF) as i16 as i32,
    };
    if !(frame.left..frame.right).contains(&pt.x) || !(frame.top..frame.bottom).contains(&pt.y) {
        return None;
    }

    let scale = (unsafe { GetDpiForWindow(hwnd) }.max(96) as f32) / 96.0;
    let fullscreen = unsafe { is_borderless_fullscreen(hwnd, &frame) };
    if !unsafe { IsZoomed(hwnd) }.as_bool() && !fullscreen {
        let edge = (8.0 * scale).round().max(1.0) as i32;
        let x_edge = if pt.x < frame.left + edge {
            -1
        } else if pt.x >= frame.right - edge {
            1
        } else {
            0
        };
        let y_edge = if pt.y < frame.top + edge {
            -1
        } else if pt.y >= frame.bottom - edge {
            1
        } else {
            0
        };
        let resize = match (x_edge, y_edge) {
            (-1, -1) => HTTOPLEFT,
            (1, -1) => HTTOPRIGHT,
            (-1, 1) => HTBOTTOMLEFT,
            (1, 1) => HTBOTTOMRIGHT,
            (-1, _) => HTLEFT,
            (1, _) => HTRIGHT,
            (_, -1) => HTTOP,
            (_, 1) => HTBOTTOM,
            _ => HTCLIENT,
        };
        if resize != HTCLIENT {
            return Some(resize);
        }
    }
    if !allow_caption {
        return Some(HTCLIENT);
    }
    let mut client = pt;
    let caption_width = f32::from_bits(CAPTION_WIDTH.load(Ordering::Relaxed));
    if caption_width > 0.0
        && unsafe { windows::Win32::Graphics::Gdi::ScreenToClient(hwnd, &mut client) }.as_bool()
        && client.x >= 0
        && client.y >= 0
        && (client.y as f32) < HEADER_HEIGHT * scale
    {
        let x_logical = client.x as f32 / scale;
        let in_main = x_logical < caption_width;
        let in_extra = EXTRA_BANDS
            .lock()
            .map(|b| {
                b.iter()
                    .any(|&(x0, x1)| x1 > x0 && x_logical >= x0 && x_logical < x1)
            })
            .unwrap_or(false);
        if in_main || in_extra {
            let in_hole = CAPTION_HOLES
                .lock()
                .map(|holes| {
                    holes
                        .iter()
                        .any(|&(x0, x1)| x1 > x0 && x_logical >= x0 && x_logical < x1)
                })
                .unwrap_or(false);
            if !in_hole {
                return Some(HTCAPTION);
            }
        }
    }
    Some(HTCLIENT)
}
/// 设置任务栏 / Alt+Tab / 窗口左上角图标（优先使用 exe 内嵌图标，其次外部 assets/kakaview.ico）。
fn set_window_icon(hwnd: HWND) {
    use windows::Win32::UI::WindowsAndMessaging::{
        GCLP_HICON, GCLP_HICONSM, HICON, ICON_BIG, ICON_SMALL, IMAGE_ICON, LR_LOADFROMFILE,
        LoadImageW, SendMessageW, SetClassLongPtrW, WM_SETICON,
    };
    unsafe {
        let mut large: HICON = HICON::default();
        let mut small: HICON = HICON::default();
        if let Ok(exe) = std::env::current_exe() {
            let wexe: Vec<u16> = exe
                .as_os_str()
                .encode_wide()
                .chain(std::iter::once(0))
                .collect();
            let got = windows::Win32::UI::Shell::ExtractIconExW(
                windows::core::PCWSTR(wexe.as_ptr()),
                0,
                Some(&mut large as *mut HICON),
                Some(&mut small as *mut HICON),
                1,
            );
            if got == 0 || large.is_invalid() {
                large = HICON::default();
                small = HICON::default();
                let ico = exe
                    .parent()
                    .map(|p| p.join("assets").join("kakaview-logo.ico"))
                    .filter(|p| p.is_file())
                    .or_else(|| {
                        let m = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                            .join("assets")
                            .join("kakaview-logo.ico");
                        if m.is_file() { Some(m) } else { None }
                    })
                    .or_else(|| {
                        exe.parent()
                            .map(|p| p.join("assets").join("kakaview-logo.ico"))
                            .filter(|p| p.is_file())
                    });
                if let Some(ico) = ico {
                    let wico: Vec<u16> = ico
                        .as_os_str()
                        .encode_wide()
                        .chain(std::iter::once(0))
                        .collect();
                    if let Ok(h) = LoadImageW(
                        None,
                        windows::core::PCWSTR(wico.as_ptr()),
                        IMAGE_ICON,
                        0,
                        0,
                        LR_LOADFROMFILE,
                    ) {
                        large = HICON(h.0);
                        small = HICON(h.0);
                    }
                }
            }
        }
        if !large.is_invalid() {
            let _ = SendMessageW(
                hwnd,
                WM_SETICON,
                Some(windows::Win32::Foundation::WPARAM(ICON_BIG as usize)),
                Some(windows::Win32::Foundation::LPARAM(large.0 as isize)),
            );
            let _ = SetClassLongPtrW(hwnd, GCLP_HICON, large.0 as isize);
        }
        if !small.is_invalid() {
            let _ = SendMessageW(
                hwnd,
                WM_SETICON,
                Some(windows::Win32::Foundation::WPARAM(ICON_SMALL as usize)),
                Some(windows::Win32::Foundation::LPARAM(small.0 as isize)),
            );
            let _ = SetClassLongPtrW(hwnd, GCLP_HICONSM, small.0 as isize);
        }
    }
}

/// 返回窗口外框矩形（物理像素）：(x, y, width, height)。
pub fn window_rect_physical(hwnd: HWND) -> Option<(i32, i32, i32, i32)> {
    let mut rect = RECT::default();
    if unsafe { GetWindowRect(hwnd, &mut rect) }.is_err() {
        return None;
    }
    Some((
        rect.left,
        rect.top,
        (rect.right - rect.left).max(0),
        (rect.bottom - rect.top).max(0),
    ))
}

/// 按物理像素设置窗口外框位置与尺寸（不改变 Z 序、不抢焦点）。
pub fn set_window_pos_physical(hwnd: HWND, x: i32, y: i32, w: i32, h: i32) {
    let _ = unsafe {
        SetWindowPos(
            hwnd,
            None,
            x,
            y,
            w.max(1),
            h.max(1),
            SWP_NOZORDER | SWP_NOACTIVATE,
        )
    };
}

unsafe extern "system" fn monitor_work_area_proc(
    monitor: windows::Win32::Graphics::Gdi::HMONITOR,
    _: windows::Win32::Graphics::Gdi::HDC,
    _: *mut RECT,
    lparam: LPARAM,
) -> BOOL {
    let mut mi = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        rcMonitor: RECT::default(),
        rcWork: RECT::default(),
        dwFlags: 0,
    };
    if unsafe { GetMonitorInfoW(monitor, &mut mi) }.as_bool() {
        let target = unsafe { &mut *(lparam.0 as *mut Vec<RECT>) };
        target.push(mi.rcWork);
    }
    BOOL(1)
}

/// 判断指定物理像素矩形是否与任一显示器工作区有足够可见交集（避免窗口恢复到已拔掉的屏幕外）。
pub fn rect_intersects_any_monitor(x: i32, y: i32, w: i32, h: i32) -> bool {
    if w <= 0 || h <= 0 {
        return false;
    }
    let mut areas: Vec<RECT> = Vec::new();
    unsafe {
        let _ = windows::Win32::Graphics::Gdi::EnumDisplayMonitors(
            None,
            None,
            Some(monitor_work_area_proc),
            LPARAM(&mut areas as *mut Vec<RECT> as isize),
        );
    }
    areas.iter().any(|r| {
        let iw = (x.saturating_add(w)).min(r.right) - x.max(r.left);
        let ih = (y.saturating_add(h)).min(r.bottom) - y.max(r.top);
        iw >= 64 && ih >= 32
    })
}

/// 按主显示器工作区把窗口居中（绕开跨 DPI 模式下 winit centered 坐标缩放误差导致窗口偏移出屏）。
pub fn center_on_work_area(hwnd: HWND) {
    unsafe {
        use windows::Win32::UI::WindowsAndMessaging::{SWP_NOSIZE, SetWindowPos};
        let mon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        let mut mi = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            rcMonitor: RECT::default(),
            rcWork: RECT::default(),
            dwFlags: 0,
        };
        if !GetMonitorInfoW(mon, &mut mi).as_bool() {
            return;
        }
        let mut wr = RECT::default();
        if GetWindowRect(hwnd, &mut wr).is_err() {
            return;
        }
        let ww = wr.right - wr.left;
        let wh = wr.bottom - wr.top;
        let mw = mi.rcWork.right - mi.rcWork.left;
        let mh = mi.rcWork.bottom - mi.rcWork.top;
        let x = mi.rcWork.left + ((mw - ww).max(0)) / 2;
        let y = mi.rcWork.top + ((mh - wh).max(0)) / 2;
        let _ = SetWindowPos(hwnd, None, x, y, 0, 0, SWP_NOSIZE);
    }
}
