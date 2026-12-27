//! Swoop Desktop application entrypoint.
//!
//! Runs with `windows_subsystem = "windows"` on Windows so double-clicking `swoop-desktop.exe`
//! never opens a black console window, writes redacted diagnostics to `logs/desktop.log`,
//! enforces single-instance activation, and hosts the native butterfly floating ball,
//! Raycast-style command palette, transparent annotation overlay, and WebView2 Control Center.

#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]

#[cfg(target_os = "windows")]
mod command_box;
#[cfg(target_os = "windows")]
mod control_center;
mod i18n;
#[cfg(target_os = "windows")]
mod live_collaboration;
#[cfg(target_os = "windows")]
mod overlay;
#[cfg(target_os = "windows")]
mod theme;
#[cfg(target_os = "windows")]
mod win_ui;

use anyhow::Result;
use swoop_storage::default_data_dir;
use swoop_telemetry::{init_desktop_tracing, install_crash_hook};
use tracing::info;

fn main() -> Result<()> {
    let want_console = std::env::args().any(|a| a == "--console")
        || std::env::var("SWOOP_CONSOLE").is_ok_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));

    #[cfg(target_os = "windows")]
    if want_console {
        attach_or_alloc_console();
    }

    let data_dir = default_data_dir();
    let log_dir = data_dir.join("logs");
    init_desktop_tracing(log_dir.join("desktop.log"), "info", want_console);
    install_crash_hook(&log_dir);

    #[cfg(target_os = "windows")]
    let _single_instance_guard = match acquire_single_instance() {
        Some(guard) => guard,
        None => {
            // Another Swoop instance is already running: wake & focus it, then exit cleanly.
            wake_existing_instance();
            return Ok(());
        }
    };

    info!(
        version = env!("CARGO_PKG_VERSION"),
        "starting Swoop Desktop (GUI subsystem)"
    );

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;

    #[cfg(target_os = "windows")]
    {
        win_ui::run_desktop_ui(runtime.handle().clone())?;
    }

    #[cfg(not(target_os = "windows"))]
    {
        let _ = runtime;
        info!(
            "Native desktop overlay currently targets Windows 10/11; use `swoop` CLI on this OS."
        );
    }

    Ok(())
}

#[cfg(target_os = "windows")]
#[allow(unsafe_code)]
fn attach_or_alloc_console() {
    use windows::Win32::System::Console::{ATTACH_PARENT_PROCESS, AllocConsole, AttachConsole};
    unsafe {
        if AttachConsole(ATTACH_PARENT_PROCESS).is_err() {
            let _ = AllocConsole();
        }
    }
}

#[cfg(target_os = "windows")]
#[allow(unsafe_code)]
struct SingleInstanceGuard(windows::Win32::Foundation::HANDLE);

#[cfg(target_os = "windows")]
#[allow(unsafe_code)]
impl Drop for SingleInstanceGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = windows::Win32::Foundation::CloseHandle(self.0);
        }
    }
}

#[cfg(target_os = "windows")]
#[allow(unsafe_code)]
fn acquire_single_instance() -> Option<SingleInstanceGuard> {
    use windows::Win32::Foundation::{ERROR_ALREADY_EXISTS, GetLastError};
    use windows::Win32::System::Threading::CreateMutexW;
    use windows::core::w;

    unsafe {
        let Ok(handle) = CreateMutexW(None, false, w!("Local\\SwoopDesktopSingleInstanceMutex"))
        else {
            return None;
        };
        if GetLastError() == ERROR_ALREADY_EXISTS {
            let _ = windows::Win32::Foundation::CloseHandle(handle);
            return None;
        }
        Some(SingleInstanceGuard(handle))
    }
}

#[cfg(target_os = "windows")]
#[allow(unsafe_code)]
fn wake_existing_instance() {
    use windows::Win32::Foundation::{LPARAM, WPARAM};
    use windows::Win32::UI::WindowsAndMessaging::{FindWindowW, PostMessageW};
    use windows::core::w;

    unsafe {
        if let Ok(hwnd) = FindWindowW(w!("SwoopFloatingBall"), None)
            && !hwnd.0.is_null()
        {
            let _ = PostMessageW(Some(hwnd), win_ui::WM_WAKE_INSTANCE, WPARAM(0), LPARAM(0));
        }
    }
}
