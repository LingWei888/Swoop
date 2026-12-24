//! Windows mouse/keyboard execution via SendInput, non-intrusive pointer lease,
//! and IME-safe clipboard text pasting.

#![allow(unsafe_code)]

use crate::{InputTarget, pointer_lease::PointerLease};
use anyhow::{Result, bail};
use std::thread;
use std::time::{Duration, Instant};
use swoop_tools::{AgentAction, MouseButton};
use swoop_vision::{DisplayInfo, PhysicalPoint};
use windows::Win32::Foundation::{HANDLE, HWND, LPARAM, POINT};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, GetClipboardData, OpenClipboard, SetClipboardData,
};
use windows::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock};
use windows::Win32::System::Threading::{
    OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBD_EVENT_FLAGS, KEYBDINPUT, KEYEVENTF_KEYUP,
    KEYEVENTF_UNICODE, MOUSE_EVENT_FLAGS, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_HWHEEL,
    MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP,
    MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_VIRTUALDESK,
    MOUSEEVENTF_WHEEL, MOUSEINPUT, SendInput, VIRTUAL_KEY, VK_BACK, VK_CONTROL, VK_DELETE, VK_DOWN,
    VK_END, VK_ESCAPE, VK_F1, VK_F2, VK_F3, VK_F4, VK_F5, VK_F6, VK_F7, VK_F8, VK_F9, VK_F10,
    VK_F11, VK_F12, VK_HOME, VK_LEFT, VK_LWIN, VK_MENU, VK_NEXT, VK_PRIOR, VK_RETURN, VK_RIGHT,
    VK_RWIN, VK_SHIFT, VK_SPACE, VK_TAB, VK_UP,
};
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetCursorPos, GetSystemMetrics, GetWindowTextW, GetWindowThreadProcessId,
    IsWindowVisible, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
    SW_RESTORE, SW_SHOW, SW_SHOWNORMAL, SetCursorPos, SetForegroundWindow, ShowWindow,
};
use windows::core::{BOOL, PCWSTR, PWSTR, w};

const CF_UNICODETEXT: u32 = 13;

/// Execute a single [`AgentAction`] against `display` using native Win32 input synthesis
/// and a non-intrusive [`PointerLease`] that borrows and restores the user's cursor.
pub fn execute_action(
    display: &DisplayInfo,
    action: &AgentAction,
    lease: &PointerLease,
    target: &InputTarget,
    check: &dyn Fn(&InputTarget) -> Result<()>,
) -> Result<()> {
    check(target)?;
    match action {
        AgentAction::Click {
            point,
            button,
            double,
        }
        | AgentAction::ZoomClick {
            point,
            button,
            double,
            ..
        } => {
            wait_for_cursor_settle(
                lease,
                Duration::from_millis(120),
                Duration::from_millis(600),
            );
            check(target)?;
            let home = current_cursor_pos();
            lease.begin_loan(home, Duration::from_millis(800));
            let pt = display.to_physical(*point);
            let res = (|| -> Result<()> {
                move_cursor_physical(pt)?;
                thread::sleep(Duration::from_millis(12));
                check(target)?;
                click_button(*button)?;
                if *double {
                    thread::sleep(Duration::from_millis(45));
                    // A first click may legitimately focus a child in the same window.
                    let focused = super::displays::input_target()?;
                    anyhow::ensure!(
                        focused.window_id == target.window_id && focused.window == target.window,
                        "Double click interrupted by a window change"
                    );
                    check(&focused)?;
                    click_button(*button)?;
                }
                Ok(())
            })();
            if let Some(restore) = lease.end_loan(false) {
                let _ = move_cursor_physical(restore);
            }
            res
        }
        AgentAction::Move { point } => {
            wait_for_cursor_settle(lease, Duration::from_millis(80), Duration::from_millis(400));
            check(target)?;
            let home = current_cursor_pos();
            lease.begin_loan(home, Duration::from_millis(600));
            let pt = display.to_physical(*point);
            let res = move_cursor_physical(pt);
            // Keep pointer parked on hover target briefly so hover-only menus/buttons appear.
            thread::sleep(Duration::from_millis(90));
            let _ = lease.end_loan(true);
            res
        }
        AgentAction::Drag { from, to } => {
            wait_for_cursor_settle(
                lease,
                Duration::from_millis(120),
                Duration::from_millis(600),
            );
            check(target)?;
            let home = current_cursor_pos();
            lease.begin_loan(home, Duration::from_millis(2000));
            let p1 = display.to_physical(*from);
            let p2 = display.to_physical(*to);
            let res = (|| -> Result<()> {
                move_cursor_physical(p1)?;
                check(target)?;
                send_mouse(MOUSEEVENTF_LEFTDOWN, 0, 0, 0)?;
                thread::sleep(Duration::from_millis(35));
                for step in 1..=10 {
                    let t = step as f32 / 10.0;
                    let x = p1.x + ((p2.x - p1.x) as f32 * t).round() as i32;
                    let y = p1.y + ((p2.y - p1.y) as f32 * t).round() as i32;
                    if let Err(err) =
                        check(target).and_then(|_| move_cursor_physical(PhysicalPoint { x, y }))
                    {
                        let _ = send_mouse(MOUSEEVENTF_LEFTUP, 0, 0, 0);
                        return Err(err);
                    }
                    thread::sleep(Duration::from_millis(12));
                }
                send_mouse(MOUSEEVENTF_LEFTUP, 0, 0, 0)
            })();
            if let Some(restore) = lease.end_loan(false) {
                let _ = move_cursor_physical(restore);
            }
            res
        }
        AgentAction::Scroll {
            point,
            delta_x,
            delta_y,
        } => {
            check(target)?;
            let home = current_cursor_pos();
            lease.begin_loan(home, Duration::from_millis(500));
            let pt = display.to_physical(*point);
            let res = (|| -> Result<()> {
                move_cursor_physical(pt)?;
                check(target)?;
                if *delta_y != 0 {
                    send_mouse(MOUSEEVENTF_WHEEL, 0, 0, *delta_y)?;
                }
                if *delta_x != 0 {
                    send_mouse(MOUSEEVENTF_HWHEEL, 0, 0, *delta_x)?;
                }
                Ok(())
            })();
            if let Some(restore) = lease.end_loan(false) {
                let _ = move_cursor_physical(restore);
            }
            res
        }
        AgentAction::TypeText { text } => type_text(text, &|| check(target)),
        AgentAction::PressHotkey { keys } => press_hotkey(keys),
        AgentAction::OpenApp { app_name } => open_app(app_name, target, check),
        AgentAction::Wait { millis } => {
            thread::sleep(Duration::from_millis((*millis).min(30_000)));
            Ok(())
        }
        AgentAction::Annotate { .. }
        | AgentAction::LookCloser
        | AgentAction::InvokeTool { .. }
        | AgentAction::TakeNote { .. }
        | AgentAction::Remember { .. }
        | AgentAction::Blocked { .. }
        | AgentAction::Finish { .. } => Ok(()),
    }
}

fn wait_for_cursor_settle(lease: &PointerLease, idle_gap: Duration, max_wait: Duration) {
    let start = Instant::now();
    while !lease.is_user_idle(idle_gap) && start.elapsed() < max_wait {
        thread::sleep(Duration::from_millis(15));
    }
}

fn current_cursor_pos() -> PhysicalPoint {
    let mut pt = POINT::default();
    // SAFETY: Standard Win32 cursor query.
    let _ = unsafe { GetCursorPos(&mut pt) };
    PhysicalPoint { x: pt.x, y: pt.y }
}

/// Immediately release all modifier keys and mouse buttons (called on emergency kill switch).
pub fn release_all_modifiers() {
    let vks = [VK_CONTROL, VK_MENU, VK_SHIFT, VK_LWIN, VK_RWIN];
    let mut inputs = Vec::with_capacity(vks.len() + 3);
    for vk in vks {
        inputs.push(make_key_input(vk, KEYEVENTF_KEYUP));
    }
    for flag in [
        MOUSEEVENTF_LEFTUP,
        MOUSEEVENTF_RIGHTUP,
        MOUSEEVENTF_MIDDLEUP,
    ] {
        inputs.push(INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dwFlags: flag,
                    ..Default::default()
                },
            },
        });
    }
    // SAFETY: Valid slice of Win32 INPUT structs.
    unsafe {
        let _ = SendInput(&inputs, size_of::<INPUT>() as i32);
    }
}

/// Move cursor to an exact physical pixel on the virtual multi-monitor desktop.
pub fn move_cursor_physical(pt: PhysicalPoint) -> Result<()> {
    // SAFETY: Reading virtual screen metrics for multi-monitor absolute mouse normalization.
    let (vx, vy, vw, vh) = unsafe {
        (
            GetSystemMetrics(SM_XVIRTUALSCREEN),
            GetSystemMetrics(SM_YVIRTUALSCREEN),
            GetSystemMetrics(SM_CXVIRTUALSCREEN).max(1),
            GetSystemMetrics(SM_CYVIRTUALSCREEN).max(1),
        )
    };
    let norm_x = (((pt.x - vx) as f64 / (vw - 1).max(1) as f64) * 65535.0)
        .round()
        .clamp(0.0, 65535.0) as i32;
    let norm_y = (((pt.y - vy) as f64 / (vh - 1).max(1) as f64) * 65535.0)
        .round()
        .clamp(0.0, 65535.0) as i32;
    // Sync physical pixel position directly and emit virtual-desktop absolute SendInput.
    let _ = unsafe { SetCursorPos(pt.x, pt.y) };
    send_mouse(
        MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
        norm_x,
        norm_y,
        0,
    )
}

/// Focus an already-running application window matching `app_name`, or launch it from
/// Windows Start Menu / Desktop shortcuts / Start Apps (with Win-key search fallback).
fn open_app(
    app_name: &str,
    target: &InputTarget,
    check: &dyn Fn(&InputTarget) -> Result<()>,
) -> Result<()> {
    let query = app_name.trim();
    if query.is_empty() {
        return Ok(());
    }
    let keywords = app_search_keywords(query);

    let is_matched_foreground = || -> bool {
        super::displays::foreground_window().ok().is_some_and(|fg| {
            window_matches_app_query(query, fg.process_name.as_deref(), fg.title.as_deref())
        })
    };

    // 1. Instant foreground switch if the real native app window is already open (even if minimized).
    if try_focus_existing_window(query, &keywords) {
        let start = Instant::now();
        while start.elapsed() < Duration::from_millis(320) {
            if is_matched_foreground() {
                thread::sleep(Duration::from_millis(30));
                break;
            }
            thread::sleep(Duration::from_millis(25));
        }
        return Ok(());
    }

    // 2. Pure-Rust Start Menu / Desktop shortcut launch (<15ms, zero PowerShell cold-start!)
    //    with UWP `Get-StartApps` fallback when no `.lnk` shortcut matches.
    if try_launch_shortcut_fast(&keywords) || try_launch_uwp_fallback(&keywords) {
        let start = Instant::now();
        while start.elapsed() < Duration::from_millis(1400) {
            if is_matched_foreground() {
                thread::sleep(Duration::from_millis(50));
                return Ok(());
            }
            if check(target).is_ok() && try_focus_existing_window(query, &keywords) {
                thread::sleep(Duration::from_millis(50));
                return Ok(());
            }
            thread::sleep(Duration::from_millis(50));
        }
        return Ok(());
    }

    // 3. No matching running window, shortcut, or Start app exists locally.
    //    Return a clear actionable error so the model immediately pivots (e.g. open_url / browser)
    //    instead of blindly retrying `open_app` in a loop.
    let _ = check(target);
    bail!(
        "Application '{query}' is not installed locally (no matching running window, Start Menu/Desktop shortcut, or Start app found). Do NOT retry open_app for '{query}'; if it is a website or web service, open its URL with browser__open_url or use a browser instead."
    )
}

pub(super) fn app_search_keywords(query: &str) -> Vec<String> {
    let lower = query.trim().to_lowercase();
    if lower.is_empty() {
        return Vec::new();
    }
    let mut keys = vec![lower.clone()];
    // Generic executable-suffix normalization (e.g. "notepad.exe" <-> "notepad").
    if let Some(stem) = lower.strip_suffix(".exe")
        && !stem.is_empty()
        && !keys.iter().any(|k| k == stem)
    {
        keys.push(stem.to_string());
    }
    // Generic whitespace-stripped form (e.g. "visual studio code" -> "visualstudiocode").
    if lower.contains(char::is_whitespace) {
        let compact: String = lower.chars().filter(|c| !c.is_whitespace()).collect();
        if !compact.is_empty() && !keys.iter().any(|k| k == &compact) {
            keys.push(compact);
        }
    }
    keys
}

/// Extract the trailing application-name segment of a standard Windows title
/// (`"<Document or Tab> - <Application Name>"`). Returns `None` if the title has no separator.
fn title_app_suffix(title_lower: &str) -> Option<&str> {
    for sep in [" - ", " — ", " – ", " | "] {
        if let Some((_, suffix)) = title_lower.rsplit_once(sep) {
            let trimmed = suffix.trim();
            if !trimmed.is_empty() {
                return Some(trimmed);
            }
        }
    }
    None
}

/// Strictly check whether a window genuinely belongs to `app_query` using OS-level semantics
/// (process stem match, exact title match, single-segment title match, or trailing app-name
/// segment match), without hardcoding any brand names, browser lists, or search-engine titles.
pub(super) fn window_matches_app_query(
    app_query: &str,
    process_name: Option<&str>,
    title: Option<&str>,
) -> bool {
    let keywords = app_search_keywords(app_query);
    if keywords.is_empty() {
        return false;
    }
    let proc_lower = process_name.unwrap_or("").trim().to_lowercase();
    let proc_stem = proc_lower.strip_suffix(".exe").unwrap_or(&proc_lower);
    let title_lower = title.unwrap_or("").trim().to_lowercase();

    // Tier 0: Process name or executable stem matches the requested app.
    if !proc_stem.is_empty()
        && keywords
            .iter()
            .any(|k| proc_lower == *k || proc_stem == *k || proc_stem.contains(k.as_str()))
    {
        return true;
    }

    if title_lower.is_empty() {
        return false;
    }

    // Tier 1: Exact window title match.
    if keywords.contains(&title_lower) {
        return true;
    }

    // Tier 2: Multi-segment title ("<Document/Tab> - <App>") must match the trailing app segment,
    // so a document or browser tab titled "<Query> - Search - <Browser>" never falsely matches.
    if let Some(suffix) = title_app_suffix(&title_lower) {
        return keywords
            .iter()
            .any(|k| suffix == *k || suffix.contains(k.as_str()));
    }

    // Tier 3: Single-segment title (no separator) containing the query.
    keywords.iter().any(|k| title_lower.contains(k.as_str()))
}

struct WindowMatchCtx {
    query: String,
    keywords: Vec<String>,
    self_pid: u32,
    /// Best match: `(priority_tier, hwnd)` where tier 0 = process match, tier 1 = title match.
    best: Option<(u8, HWND)>,
}

unsafe extern "system" fn find_app_window_cb(hwnd: HWND, lparam: LPARAM) -> BOOL {
    let ctx = unsafe { &mut *(lparam.0 as *mut WindowMatchCtx) };
    unsafe {
        if !IsWindowVisible(hwnd).as_bool() {
            return BOOL(1);
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid == 0 || pid == ctx.self_pid {
            return BOOL(1);
        }

        let mut title_buf = [0u16; 256];
        let len = GetWindowTextW(hwnd, &mut title_buf);
        let title = String::from_utf16_lossy(&title_buf[..len as usize]);
        let proc_name = query_proc_name(pid).unwrap_or_default();
        if title.is_empty() && proc_name.is_empty() {
            return BOOL(1);
        }

        let proc_lower = proc_name.to_lowercase();
        let proc_stem = proc_lower.strip_suffix(".exe").unwrap_or(&proc_lower);
        let proc_hit = !proc_stem.is_empty()
            && ctx
                .keywords
                .iter()
                .any(|k| proc_lower == *k || proc_stem == *k || proc_stem.contains(k.as_str()));
        if proc_hit {
            ctx.best = Some((0, hwnd));
            return BOOL(0);
        }

        if window_matches_app_query(&ctx.query, Some(&proc_name), Some(&title))
            && ctx.best.as_ref().is_none_or(|(tier, _)| *tier > 1)
        {
            ctx.best = Some((1, hwnd));
        }
    }
    BOOL(1)
}

fn query_proc_name(pid: u32) -> Option<String> {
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
        let _ = windows::Win32::Foundation::CloseHandle(handle);
        if !ok || len == 0 {
            return None;
        }
        let full = String::from_utf16_lossy(&buf[..len as usize]);
        Some(full.rsplit(['\\', '/']).next().unwrap_or(&full).to_string())
    }
}

fn try_focus_existing_window(query: &str, keywords: &[String]) -> bool {
    let mut ctx = WindowMatchCtx {
        query: query.to_string(),
        keywords: keywords.to_vec(),
        self_pid: std::process::id(),
        best: None,
    };
    unsafe {
        let _ = EnumWindows(Some(find_app_window_cb), LPARAM(&raw mut ctx as isize));
        if let Some((_, hwnd)) = ctx.best {
            let _ = ShowWindow(hwnd, SW_RESTORE);
            let _ = ShowWindow(hwnd, SW_SHOW);
            let _ = SetForegroundWindow(hwnd);
            return true;
        }
    }
    false
}

fn try_launch_shortcut_fast(keywords: &[String]) -> bool {
    let mut dirs: Vec<(std::path::PathBuf, u8)> = Vec::new();
    if let Ok(appdata) = std::env::var("APPDATA") {
        dirs.push((
            std::path::PathBuf::from(appdata).join(r"Microsoft\Windows\Start Menu\Programs"),
            3,
        ));
    }
    if let Ok(progdata) = std::env::var("PROGRAMDATA") {
        dirs.push((
            std::path::PathBuf::from(progdata).join(r"Microsoft\Windows\Start Menu\Programs"),
            3,
        ));
    }
    // Scan Desktop roots at depth 1 only so user project folders (e.g. node_modules) on Desktop
    // are never walked recursively.
    if let Ok(profile) = std::env::var("USERPROFILE") {
        dirs.push((std::path::PathBuf::from(profile).join("Desktop"), 1));
    }
    dirs.push((std::path::PathBuf::from(r"C:\Users\Public\Desktop"), 1));

    for kw in keywords {
        let single = std::slice::from_ref(kw);
        for (root, max_depth) in &dirs {
            if let Some(found) = find_shortcut_recursive(root, single, *max_depth) {
                let wide: Vec<u16> = found
                    .to_string_lossy()
                    .encode_utf16()
                    .chain(std::iter::once(0))
                    .collect();
                let res = unsafe {
                    ShellExecuteW(
                        None,
                        w!("open"),
                        PCWSTR(wide.as_ptr()),
                        PCWSTR::null(),
                        PCWSTR::null(),
                        SW_SHOWNORMAL,
                    )
                };
                if (res.0 as isize) > 32 {
                    return true;
                }
            }
        }
    }
    false
}

fn find_shortcut_recursive(
    dir: &std::path::Path,
    keywords: &[String],
    depth: u8,
) -> Option<std::path::PathBuf> {
    if depth == 0 || !dir.exists() {
        return None;
    }
    let entries = std::fs::read_dir(dir).ok()?;
    let mut subdirs = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            let dir_name = entry.file_name().to_string_lossy().to_lowercase();
            if !matches!(
                dir_name.as_str(),
                "node_modules" | ".git" | "target" | ".venv" | "dist" | "build"
            ) {
                subdirs.push(path);
            }
            continue;
        }
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .map(|s| s.to_lowercase());
        if !matches!(ext.as_deref(), Some("lnk" | "url" | "appref-ms")) {
            continue;
        }
        let stem = path
            .file_stem()
            .and_then(|s| s.to_str())
            .map(|s| s.to_lowercase())
            .unwrap_or_default();
        if keywords.iter().any(|k| stem.contains(k.as_str())) {
            return Some(path);
        }
    }
    for sub in subdirs {
        if let Some(found) = find_shortcut_recursive(&sub, keywords, depth - 1) {
            return Some(found);
        }
    }
    None
}

fn try_launch_uwp_fallback(keywords: &[String]) -> bool {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    let escaped_list: Vec<String> = keywords
        .iter()
        .map(|k| format!("'{}'", k.replace('\'', "''")))
        .collect();
    let arr = escaped_list.join(",");

    let script = format!(
        r#"
$keys = @({arr})
$apps = Get-StartApps -ErrorAction SilentlyContinue
foreach ($a in $apps) {{
  $n = $a.Name.ToLowerInvariant()
  foreach ($k in $keys) {{
    if ($n -like "*$k*") {{
      Start-Process "explorer.exe" "shell:AppsFolder\$($a.AppID)"
      Write-Output "LAUNCHED"
      exit 0
    }}
  }}
}}
"#
    );

    std::process::Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", &script])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .ok()
        .is_some_and(|o| {
            o.status.success() && String::from_utf8_lossy(&o.stdout).contains("LAUNCHED")
        })
}

fn click_button(button: MouseButton) -> Result<()> {
    let (down, up) = match button {
        MouseButton::Left => (MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP),
        MouseButton::Right => (MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP),
        MouseButton::Middle => (MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP),
    };
    send_mouse(down, 0, 0, 0)?;
    thread::sleep(Duration::from_millis(12));
    send_mouse(up, 0, 0, 0)
}

fn send_mouse(flags: MOUSE_EVENT_FLAGS, dx: i32, dy: i32, mouse_data: i32) -> Result<()> {
    let input = INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx,
                dy,
                mouseData: mouse_data as u32,
                dwFlags: flags,
                ..Default::default()
            },
        },
    };
    // SAFETY: Single valid INPUT struct.
    let sent = unsafe { SendInput(&[input], size_of::<INPUT>() as i32) };
    if sent == 0 {
        bail!("SendInput mouse event was blocked (target window may be elevated)");
    }
    Ok(())
}

fn type_text(text: &str, check: &dyn Fn() -> Result<()>) -> Result<()> {
    if text.is_empty() {
        return Ok(());
    }
    let is_simple_ascii =
        text.len() <= 48 && text.chars().all(|c| c.is_ascii() && c != '\n' && c != '\r');
    if is_simple_ascii {
        for unit in text.encode_utf16() {
            let down = INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT {
                        wScan: unit,
                        dwFlags: KEYEVENTF_UNICODE,
                        ..Default::default()
                    },
                },
            };
            let up = INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT {
                        wScan: unit,
                        dwFlags: KEYEVENTF_UNICODE | KEYEVENTF_KEYUP,
                        ..Default::default()
                    },
                },
            };
            check()?;
            // SAFETY: Valid 2-element INPUT slice.
            unsafe {
                anyhow::ensure!(
                    SendInput(&[down, up], size_of::<INPUT>() as i32) == 2,
                    "Text input incomplete"
                );
            }
            thread::sleep(Duration::from_millis(12));
        }
        return Ok(());
    }

    // For CJK, emoji, multi-line, or long text: save clipboard -> paste via Ctrl+V -> restore.
    let previous = read_clipboard_text();
    set_clipboard_text(text)?;
    thread::sleep(Duration::from_millis(25));
    let paste = check().and_then(|_| press_hotkey(&["ctrl".into(), "v".into()]));
    thread::sleep(Duration::from_millis(90));
    if let Some(prev) = previous {
        let _ = set_clipboard_text(&prev);
    }
    paste
}

fn press_hotkey(keys: &[String]) -> Result<()> {
    if keys.is_empty() {
        return Ok(());
    }
    let mut vks = Vec::with_capacity(keys.len());
    for k in keys {
        let vk = parse_virtual_key(k)
            .ok_or_else(|| anyhow::anyhow!("unsupported hotkey token '{k}'"))?;
        vks.push(vk);
    }

    let mut inputs = Vec::with_capacity(vks.len() * 2);
    for &vk in &vks {
        inputs.push(make_key_input(vk, KEYBD_EVENT_FLAGS(0)));
    }
    for &vk in vks.iter().rev() {
        inputs.push(make_key_input(vk, KEYEVENTF_KEYUP));
    }

    // SAFETY: Valid INPUT slice.
    let sent = unsafe { SendInput(&inputs, size_of::<INPUT>() as i32) };
    if sent as usize != inputs.len() {
        release_all_modifiers();
        bail!("SendInput hotkey was blocked (target window may be elevated)");
    }
    Ok(())
}

fn make_key_input(vk: VIRTUAL_KEY, flags: KEYBD_EVENT_FLAGS) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: vk,
                dwFlags: flags,
                ..Default::default()
            },
        },
    }
}

fn parse_virtual_key(token: &str) -> Option<VIRTUAL_KEY> {
    let lower = token.trim().to_lowercase();
    match lower.as_str() {
        "ctrl" | "control" => Some(VK_CONTROL),
        "alt" | "menu" => Some(VK_MENU),
        "shift" => Some(VK_SHIFT),
        "win" | "meta" | "super" | "cmd" => Some(VK_LWIN),
        "enter" | "return" => Some(VK_RETURN),
        "esc" | "escape" => Some(VK_ESCAPE),
        "tab" => Some(VK_TAB),
        "backspace" | "bs" => Some(VK_BACK),
        "delete" | "del" => Some(VK_DELETE),
        "space" => Some(VK_SPACE),
        "up" => Some(VK_UP),
        "down" => Some(VK_DOWN),
        "left" => Some(VK_LEFT),
        "right" => Some(VK_RIGHT),
        "home" => Some(VK_HOME),
        "end" => Some(VK_END),
        "pageup" | "pgup" => Some(VK_PRIOR),
        "pagedown" | "pgdn" => Some(VK_NEXT),
        "f1" => Some(VK_F1),
        "f2" => Some(VK_F2),
        "f3" => Some(VK_F3),
        "f4" => Some(VK_F4),
        "f5" => Some(VK_F5),
        "f6" => Some(VK_F6),
        "f7" => Some(VK_F7),
        "f8" => Some(VK_F8),
        "f9" => Some(VK_F9),
        "f10" => Some(VK_F10),
        "f11" => Some(VK_F11),
        "f12" => Some(VK_F12),
        s if s.len() == 1 => {
            let b = s.as_bytes()[0];
            if b.is_ascii_alphabetic() {
                Some(VIRTUAL_KEY(b.to_ascii_uppercase() as u16))
            } else if b.is_ascii_digit() {
                Some(VIRTUAL_KEY(b as u16))
            } else {
                None
            }
        }
        _ => None,
    }
}

fn read_clipboard_text() -> Option<String> {
    // SAFETY: Standard Win32 clipboard lock/read/close sequence.
    unsafe {
        if OpenClipboard(None).is_err() {
            return None;
        }
        let result = (|| -> Option<String> {
            let handle = GetClipboardData(CF_UNICODETEXT).ok()?;
            let ptr = GlobalLock(windows::Win32::Foundation::HGLOBAL(handle.0)) as *const u16;
            if ptr.is_null() {
                return None;
            }
            let mut len = 0usize;
            while *ptr.add(len) != 0 {
                len += 1;
                if len > 1_000_000 {
                    break;
                }
            }
            let slice = std::slice::from_raw_parts(ptr, len);
            let text = String::from_utf16_lossy(slice);
            let _ = GlobalUnlock(windows::Win32::Foundation::HGLOBAL(handle.0));
            Some(text)
        })();
        let _ = CloseClipboard();
        result
    }
}

fn set_clipboard_text(text: &str) -> Result<()> {
    let mut wide: Vec<u16> = text.encode_utf16().collect();
    wide.push(0);
    let byte_len = wide.len() * size_of::<u16>();

    // SAFETY: Allocates movable global memory, copies NUL-terminated UTF-16, transfers ownership
    // to Windows clipboard on success.
    unsafe {
        OpenClipboard(None).map_err(|e| anyhow::anyhow!("OpenClipboard failed: {e}"))?;
        let res = (|| -> Result<()> {
            EmptyClipboard().map_err(|e| anyhow::anyhow!("EmptyClipboard failed: {e}"))?;
            let hglobal = GlobalAlloc(GMEM_MOVEABLE, byte_len)
                .map_err(|e| anyhow::anyhow!("GlobalAlloc failed: {e}"))?;
            let dst = GlobalLock(hglobal) as *mut u16;
            if dst.is_null() {
                bail!("GlobalLock returned null");
            }
            std::ptr::copy_nonoverlapping(wide.as_ptr(), dst, wide.len());
            let _ = GlobalUnlock(hglobal);
            SetClipboardData(CF_UNICODETEXT, Some(HANDLE(hglobal.0)))
                .map_err(|e| anyhow::anyhow!("SetClipboardData failed: {e}"))?;
            Ok(())
        })();
        let _ = CloseClipboard();
        res
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generic_window_matching_distinguishes_app_from_document_or_tab_prefix() {
        // A browser tab whose leading title contains the query must not match the app itself.
        assert!(!window_matches_app_query(
            "MyApp",
            Some("browser.exe"),
            Some("MyApp - Search - Browser")
        ));
        // Exact process or window title matches cleanly.
        assert!(window_matches_app_query(
            "MyApp",
            Some("MyApp.exe"),
            Some("MyApp")
        ));
        // Trailing "<Document> - <App>" segment matches generically in any language.
        assert!(window_matches_app_query(
            "记事本",
            Some("notepad.exe"),
            Some("无标题 - 记事本")
        ));
        assert!(window_matches_app_query(
            "Browser",
            Some("browser.exe"),
            Some("New Tab - Browser")
        ));
        assert!(window_matches_app_query(
            "notepad.exe",
            Some("notepad.exe"),
            Some("Untitled - Notepad")
        ));
    }
}
