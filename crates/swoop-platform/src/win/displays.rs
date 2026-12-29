//! Windows display enumeration, per-monitor DPI discovery, and foreground window inspection.

#![allow(unsafe_code)]

use crate::{ForegroundWindow, InputTarget};
use anyhow::{Context, Result};
use swoop_vision::{DisplayInfo, PhysicalPoint, ScreenRect, WindowRegion};
use windows::Win32::Foundation::{CloseHandle, HANDLE, HWND, LPARAM, POINT, RECT};
use windows::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute};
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
    EnumWindows, GUITHREADINFO, GetCursorPos, GetForegroundWindow, GetGUIThreadInfo, GetWindowRect,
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

/// Resolve the active display from an enumerated display list, falling back to the primary
/// display or first entry when `active_id` is `None` or no longer attached.
pub fn resolve_active_display(
    displays: &[DisplayInfo],
    active_id: Option<&str>,
) -> Option<DisplayInfo> {
    if let Some(id) = active_id
        && let Some(found) = displays.iter().find(|d| d.id == id)
    {
        return Some(found.clone());
    }
    displays
        .iter()
        .find(|d| d.is_primary)
        .or_else(|| displays.first())
        .cloned()
}

/// Return true if `pt` (in virtual desktop physical pixels) lies within `bounds`.
pub fn rect_contains_point(bounds: ScreenRect, pt: PhysicalPoint) -> bool {
    let right = bounds.x.saturating_add(bounds.width as i32);
    let bottom = bounds.y.saturating_add(bounds.height as i32);
    pt.x >= bounds.x && pt.x < right && pt.y >= bounds.y && pt.y < bottom
}

/// Resolve which display contains `pt`, or the geometrically nearest display if `pt` falls
/// outside all monitor rectangles (supports negative offsets and heterogeneous resolutions).
pub fn resolve_display_for_point(
    displays: &[DisplayInfo],
    pt: PhysicalPoint,
) -> Option<DisplayInfo> {
    if let Some(exact) = displays.iter().find(|d| rect_contains_point(d.bounds, pt)) {
        return Some(exact.clone());
    }
    displays
        .iter()
        .min_by_key(|d| {
            let max_x = d
                .bounds
                .x
                .saturating_add(d.bounds.width.saturating_sub(1) as i32);
            let max_y = d
                .bounds
                .y
                .saturating_add(d.bounds.height.saturating_sub(1) as i32);
            let cx = pt.x.clamp(d.bounds.x, max_x);
            let cy = pt.y.clamp(d.bounds.y, max_y);
            let dx = i64::from(pt.x) - i64::from(cx);
            let dy = i64::from(pt.y) - i64::from(cy);
            dx * dx + dy * dy
        })
        .cloned()
}

/// Return the display currently containing the Windows mouse cursor.
pub fn display_at_cursor() -> Result<DisplayInfo> {
    let displays = list_displays()?;
    let mut pt = POINT::default();
    // SAFETY: Standard Win32 cursor query under Per-Monitor v2 DPI awareness.
    let ok = unsafe { GetCursorPos(&mut pt) }.is_ok();
    if ok
        && let Some(found) =
            resolve_display_for_point(&displays, PhysicalPoint { x: pt.x, y: pt.y })
    {
        return Ok(found);
    }
    resolve_active_display(&displays, None).context("no active display detected on Windows")
}

/// Clip a virtual-desktop physical rectangle into `display`'s local coordinate space
/// (`[0, width) x [0, height)`). Returns `None` if there is no overlap.
pub fn clip_rect_to_display_local(rect: ScreenRect, display: &DisplayInfo) -> Option<ScreenRect> {
    let disp = display.bounds;
    let dw = disp.width as i32;
    let dh = disp.height as i32;
    let left = rect.x.saturating_sub(disp.x).clamp(0, dw);
    let top = rect.y.saturating_sub(disp.y).clamp(0, dh);
    let right = rect
        .x
        .saturating_add(rect.width as i32)
        .saturating_sub(disp.x)
        .clamp(0, dw);
    let bottom = rect
        .y
        .saturating_add(rect.height as i32)
        .saturating_sub(disp.y)
        .clamp(0, dh);
    if right <= left || bottom <= top {
        return None;
    }
    Some(ScreenRect {
        x: left,
        y: top,
        width: (right - left) as u32,
        height: (bottom - top) as u32,
    })
}

/// Project visible windows onto `display`'s local coordinate space, dropping non-overlapping
/// windows and clipping partially overlapping windows to `[0, width) x [0, height)`.
pub fn project_windows_to_display_local(
    windows: &[WindowRegion],
    display: &DisplayInfo,
) -> Vec<WindowRegion> {
    windows
        .iter()
        .filter_map(|w| {
            let local = clip_rect_to_display_local(w.bounds, display)?;
            Some(WindowRegion {
                process_name: w.process_name.clone(),
                title: w.title.clone(),
                bounds: local,
            })
        })
        .collect()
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
        // Exclude DWM-cloaked windows (invisible UWP frames or windows on other virtual desktops).
        let mut cloaked: u32 = 0;
        if DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            (&raw mut cloaked).cast(),
            size_of::<u32>() as u32,
        )
        .is_ok()
            && cloaked != 0
        {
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
/// Window rectangles are reported in Per-Monitor v2 virtual desktop physical coordinates so
/// `swoop_vision::apply_privacy_masks` aligns them accurately to any active display's local frame.
pub fn list_visible_windows() -> Result<Vec<WindowRegion>> {
    enable_per_monitor_dpi();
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

#[cfg(test)]
mod tests {
    use super::*;
    use swoop_vision::{FrameFormat, PrivacyMaskConfig, ScreenFrame, apply_privacy_masks};

    fn sample_displays() -> Vec<DisplayInfo> {
        vec![
            DisplayInfo {
                id: "display-0-0-1920x1080".into(),
                name: "Primary (1920x1080)".into(),
                bounds: ScreenRect {
                    x: 0,
                    y: 0,
                    width: 1920,
                    height: 1080,
                },
                scale_factor: 1.0,
                is_primary: true,
            },
            DisplayInfo {
                id: "display--2560--200-2560x1440".into(),
                name: "Left Secondary (2560x1440 @ -2560,-200)".into(),
                bounds: ScreenRect {
                    x: -2560,
                    y: -200,
                    width: 2560,
                    height: 1440,
                },
                scale_factor: 1.5,
                is_primary: false,
            },
        ]
    }

    #[test]
    fn resolves_active_and_cursor_displays_with_negative_offsets() {
        let displays = sample_displays();

        // Default follows primary.
        let primary = resolve_active_display(&displays, None).unwrap();
        assert_eq!(primary.id, "display-0-0-1920x1080");

        // Explicit secondary selection.
        let secondary =
            resolve_active_display(&displays, Some("display--2560--200-2560x1440")).unwrap();
        assert_eq!(secondary.bounds.x, -2560);
        assert_eq!(secondary.bounds.y, -200);

        // Disconnected display ID gracefully falls back to primary.
        let fallback = resolve_active_display(&displays, Some("missing-display")).unwrap();
        assert!(fallback.is_primary);

        // Cursor on negative-offset secondary display.
        let at_left =
            resolve_display_for_point(&displays, PhysicalPoint { x: -1200, y: 300 }).unwrap();
        assert_eq!(at_left.id, "display--2560--200-2560x1440");

        // Cursor on primary display.
        let at_primary =
            resolve_display_for_point(&displays, PhysicalPoint { x: 500, y: 500 }).unwrap();
        assert_eq!(at_primary.id, "display-0-0-1920x1080");
    }

    #[test]
    fn privacy_mask_and_local_projection_align_on_negative_offset_secondary_display() {
        let secondary = DisplayInfo {
            id: "display--1920--120-200x160".into(),
            name: "Left Secondary".into(),
            bounds: ScreenRect {
                x: -1920,
                y: -120,
                width: 200,
                height: 160,
            },
            scale_factor: 1.5,
            is_primary: false,
        };

        let windows = vec![
            // Fully inside negative-offset secondary display -> local (20, 30, 60, 40).
            WindowRegion {
                process_name: "1Password.exe".into(),
                title: "Vault".into(),
                bounds: ScreenRect {
                    x: -1900,
                    y: -90,
                    width: 60,
                    height: 40,
                },
            },
            // Partially spans secondary right edge into primary -> clipped local (180, 0, 20, 50).
            WindowRegion {
                process_name: "Bitwarden.exe".into(),
                title: "Secrets".into(),
                bounds: ScreenRect {
                    x: -1740,
                    y: -150,
                    width: 100,
                    height: 80,
                },
            },
            // Exclusively on primary display -> must be excluded from secondary display.
            WindowRegion {
                process_name: "KeePass.exe".into(),
                title: "Primary Vault".into(),
                bounds: ScreenRect {
                    x: 100,
                    y: 100,
                    width: 200,
                    height: 150,
                },
            },
        ];

        let local = project_windows_to_display_local(&windows, &secondary);
        assert_eq!(local.len(), 2);
        assert_eq!(
            local[0].bounds,
            ScreenRect {
                x: 20,
                y: 30,
                width: 60,
                height: 40,
            }
        );
        assert_eq!(
            local[1].bounds,
            ScreenRect {
                x: 180,
                y: 0,
                width: 20,
                height: 50,
            }
        );

        let (w, h) = (secondary.bounds.width, secondary.bounds.height);
        let mut frame = ScreenFrame {
            display: secondary.clone(),
            width: w,
            height: h,
            bytes: vec![200u8; (w * h * 4) as usize],
            format: FrameFormat::RawBgra,
        };
        let report = apply_privacy_masks(&mut frame, &windows, &PrivacyMaskConfig::default());
        assert_eq!(report.masked_windows.len(), 2);
        assert_eq!(report.masked_pixels, 60 * 40 + 20 * 50);

        let inside_vault = ((40 * w + 30) * 4) as usize;
        assert_eq!(
            &frame.bytes[inside_vault..inside_vault + 4],
            &[16, 12, 12, 255]
        );

        let inside_clipped = ((10 * w + 190) * 4) as usize;
        assert_eq!(
            &frame.bytes[inside_clipped..inside_clipped + 4],
            &[16, 12, 12, 255]
        );

        let outside = ((120 * w + 100) * 4) as usize;
        assert_eq!(&frame.bytes[outside..outside + 4], &[200, 200, 200, 200]);
    }
}
