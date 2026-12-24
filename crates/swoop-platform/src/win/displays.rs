//! Windows display enumeration, per-monitor DPI discovery, and foreground window inspection.

#![allow(unsafe_code)]

use crate::{ForegroundWindow, InputTarget};
use anyhow::Result;
use swoop_vision::{DisplayInfo, PhysicalPoint, ScreenRect, WindowRegion};
use windows::Win32::Foundation::{CloseHandle, HANDLE, HWND, LPARAM, POINT, RECT};
use windows::Win32::Graphics::Gdi::{
    ClientToScreen, EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFO,
};
use windows::Win32::Security::{GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation};
use windows::Win32::System::Threading::{
    GetCurrentProcess, OpenProcess, OpenProcessToken, PROCESS_NAME_WIN32,
    PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, GetDpiForMonitor, MDT_EFFECTIVE_DPI,
    SetProcessDpiAwarenessContext,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GUITHREADINFO, GetForegroundWindow, GetGUIThreadInfo, GetWindowRect,
    GetWindowTextW, GetWindowThreadProcessId, IsIconic, IsWindowVisible, MONITORINFOF_PRIMARY,
};
use windows::core::{BOOL, PWSTR};

/// Enable Per-Monitor v2 DPI awareness so all Win32 screen coordinates are physical pixels.
pub fn enable_per_monitor_dpi() {
    // SAFETY: Process-wide DPI awareness configuration; safe to call once or repeatedly.
    let _ = unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
}

unsafe extern "system" fn enum_monitor_cb(
    monitor: HMONITOR,
    _hdc: HDC,
    _rect: *mut RECT,
    lparam: LPARAM,
) -> BOOL {
    // SAFETY: `lparam` points to the `Vec<DisplayInfo>` allocated on the stack in `list_displays`.
    let out = unsafe { &mut *(lparam.0 as *mut Vec<DisplayInfo>) };
    let mut info = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: `monitor` is a valid HMONITOR provided by Windows; `info.cbSize` is initialized.
    if unsafe { GetMonitorInfoW(monitor, &mut info) }.as_bool() {
        let r = info.rcMonitor;
        let (mut dpi_x, mut dpi_y) = (96u32, 96u32);
        let _ = unsafe { GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y) };
        let scale = (dpi_x as f32 / 96.0).max(0.5);
        let is_primary = (info.dwFlags & MONITORINFOF_PRIMARY) != 0;
        let width = (r.right - r.left).max(1) as u32;
        let height = (r.bottom - r.top).max(1) as u32;
        out.push(DisplayInfo {
            id: format!("display-{}-{}-{}x{}", r.left, r.top, width, height),
            name: if is_primary {
                format!("Primary ({width}x{height})")
            } else {
                format!("Display ({width}x{height} @ {},{})", r.left, r.top)
            },
            bounds: ScreenRect {
                x: r.left,
                y: r.top,
                width,
                height,
            },
            scale_factor: scale,
            is_primary,
        });
    }
    BOOL(1)
}

/// Enumerate all attached displays sorted with the primary monitor first, then left-to-right.
pub fn list_displays() -> Result<Vec<DisplayInfo>> {
    enable_per_monitor_dpi();
    let mut displays: Vec<DisplayInfo> = Vec::new();
    // SAFETY: Callback writes only into `displays` while `EnumDisplayMonitors` executes synchronously.
    let _ = unsafe {
        EnumDisplayMonitors(
            None,
            None,
            Some(enum_monitor_cb),
            LPARAM(&raw mut displays as isize),
        )
    };
    displays.sort_by_key(|d| (!d.is_primary, d.bounds.x, d.bounds.y));
    Ok(displays)
}

/// Inspect the currently active foreground window (title, process basename, and UIPI elevation).
pub fn foreground_window() -> Result<ForegroundWindow> {
    Ok(input_target()?.window)
}

pub fn input_target() -> Result<InputTarget> {
    // SAFETY: Standard Win32 foreground window inspection.
    unsafe {
        let hwnd = GetForegroundWindow();
        if hwnd == HWND::default() {
            return Ok(InputTarget {
                window_id: Some(0),
                focus_id: Some(0),
                ..Default::default()
            });
        }

        let mut title_buf = [0u16; 512];
        let title_len = GetWindowTextW(hwnd, &mut title_buf);
        let title = if title_len > 0 {
            Some(String::from_utf16_lossy(&title_buf[..title_len as usize]))
        } else {
            None
        };

        let mut pid = 0u32;
        let thread = GetWindowThreadProcessId(hwnd, Some(&mut pid));
        let process_name = if pid != 0 {
            query_process_basename(pid)
        } else {
            None
        };
        let is_elevated = pid != 0 && is_process_elevated(pid);

        let mut info = GUITHREADINFO {
            cbSize: size_of::<GUITHREADINFO>() as u32,
            ..Default::default()
        };
        let available = thread != 0 && GetGUIThreadInfo(thread, &mut info).is_ok();
        let mut pt = POINT {
            x: info.rcCaret.left,
            y: info.rcCaret.top,
        };
        let caret = (available
            && !info.hwndCaret.0.is_null()
            && ClientToScreen(info.hwndCaret, &mut pt).as_bool())
        .then_some(PhysicalPoint { x: pt.x, y: pt.y });
        anyhow::ensure!(
            hwnd == GetForegroundWindow(),
            "Foreground changed during inspection"
        );
        Ok(InputTarget {
            window: ForegroundWindow {
                process_name,
                title,
                is_elevated,
            },
            window_id: Some(hwnd.0 as isize),
            focus_id: Some(if available {
                info.hwndFocus.0 as isize
            } else {
                0
            }),
            caret,
        })
    }
}

unsafe extern "system" fn enum_window_cb(hwnd: HWND, lparam: LPARAM) -> BOOL {
    // SAFETY: `lparam` points to the `Vec<WindowRegion>` allocated on the stack in `list_visible_windows`.
    let out = unsafe { &mut *(lparam.0 as *mut Vec<WindowRegion>) };
    unsafe {
        if !IsWindowVisible(hwnd).as_bool() || IsIconic(hwnd).as_bool() {
            return BOOL(1);
        }
        let mut rect = RECT::default();
        if GetWindowRect(hwnd, &mut rect).is_err() {
            return BOOL(1);
        }
        let width = rect.right - rect.left;
        let height = rect.bottom - rect.top;
        if width < 24 || height < 24 {
            return BOOL(1);
        }

        let mut title_buf = [0u16; 256];
        let len = GetWindowTextW(hwnd, &mut title_buf);
        let title = if len > 0 {
            String::from_utf16_lossy(&title_buf[..len as usize])
        } else {
            String::new()
        };

        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid == std::process::id() {
            return BOOL(1);
        }
        let process_name = if pid != 0 {
            query_process_basename(pid).unwrap_or_default()
        } else {
            String::new()
        };
        if !title.is_empty() || !process_name.is_empty() {
            out.push(WindowRegion {
                process_name,
                title,
                bounds: ScreenRect {
                    x: rect.left,
                    y: rect.top,
                    width: width as u32,
                    height: height as u32,
                },
            });
        }
    }
    BOOL(1)
}

/// Enumerate all visible, non-minimized top-level windows for pre-upload privacy masking.
pub fn list_visible_windows() -> Result<Vec<WindowRegion>> {
    let mut windows = Vec::new();
    // SAFETY: Synchronous EnumWindows call writing into stack-owned `windows`.
    let _ = unsafe { EnumWindows(Some(enum_window_cb), LPARAM(&raw mut windows as isize)) };
    Ok(windows)
}

/// Return true if the current Swoop process runs with administrator privileges.
pub fn current_process_elevated() -> bool {
    // SAFETY: Reading token elevation for current process handle.
    unsafe { handle_elevated(GetCurrentProcess()) }
}

fn query_process_basename(pid: u32) -> Option<String> {
    // SAFETY: Opens process with limited query permission and closes handle before returning.
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut buf = [0u16; 512];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(
            handle,
            PROCESS_NAME_WIN32,
            PWSTR(buf.as_mut_ptr()),
            &mut len,
        )
        .is_ok();
        let _ = CloseHandle(handle);
        if !ok || len == 0 {
            return None;
        }
        let full = String::from_utf16_lossy(&buf[..len as usize]);
        let basename = full.rsplit(['\\', '/']).next().unwrap_or(&full);
        Some(basename.to_string())
    }
}

fn is_process_elevated(pid: u32) -> bool {
    // SAFETY: Opens target process with limited query permission and closes handle.
    unsafe {
        let Ok(handle) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
            return false;
        };
        let elevated = handle_elevated(handle);
        let _ = CloseHandle(handle);
        elevated
    }
}

unsafe fn handle_elevated(process: HANDLE) -> bool {
    let mut token = HANDLE::default();
    if unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut token) }.is_err() {
        return false;
    }
    let mut elevation = TOKEN_ELEVATION::default();
    let mut out_len = 0u32;
    let ok = unsafe {
        GetTokenInformation(
            token,
            TokenElevation,
            Some((&raw mut elevation).cast()),
            size_of::<TOKEN_ELEVATION>() as u32,
            &mut out_len,
        )
    }
    .is_ok();
    let _ = unsafe { CloseHandle(token) };
    ok && elevation.TokenIsElevated != 0
}
