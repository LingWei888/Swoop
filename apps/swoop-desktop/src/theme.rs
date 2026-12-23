//! Theme resolution (Soft Light / Quiet Dark / Follow System), Windows 11 DWM styling,
//! and embedded crystal-origami butterfly brand icon assets.

#![cfg(target_os = "windows")]
#![allow(unsafe_code)]

use std::sync::OnceLock;
use windows::Win32::Foundation::{COLORREF, HINSTANCE, HWND};
use windows::Win32::Graphics::Dwm::{
    DWM_WINDOW_CORNER_PREFERENCE, DWMWA_CAPTION_COLOR, DWMWA_USE_IMMERSIVE_DARK_MODE,
    DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND, DwmSetWindowAttribute,
};
use windows::Win32::System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_DWORD, RegGetValueW};
use windows::Win32::UI::HiDpi::GetDpiForSystem;
use windows::Win32::UI::WindowsAndMessaging::{
    GetSystemMetrics, HICON, IMAGE_ICON, LR_DEFAULTCOLOR, LoadImageW, SM_CXICON, SM_CXSMICON,
    SM_CYICON, SM_CYSMICON, SendMessageW, WM_SETICON,
};
use windows::core::{PCWSTR, w};

/// Embedded 256x256 transparent RGBA PNG for supersampled floating-ball rendering.
const BUTTERFLY_PNG_BYTES: &[u8] = include_bytes!("../assets/icons/swoop-butterfly.png");

/// Resolved visual appearance mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResolvedTheme {
    Light,
    Dark,
}

impl ResolvedTheme {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Light => "light",
            Self::Dark => "dark",
        }
    }
}

/// Resolve `"light"`, `"dark"`, or `"system"` against Windows `AppsUseLightTheme`.
pub fn resolve_theme(pref: &str) -> ResolvedTheme {
    match pref.trim().to_lowercase().as_str() {
        "light" => ResolvedTheme::Light,
        "dark" => ResolvedTheme::Dark,
        _ => detect_windows_theme(),
    }
}

fn detect_windows_theme() -> ResolvedTheme {
    let mut val: u32 = 1;
    let mut size: u32 = size_of::<u32>() as u32;
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            w!("Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize"),
            w!("AppsUseLightTheme"),
            RRF_RT_REG_DWORD,
            None,
            Some((&raw mut val).cast()),
            Some(&raw mut size),
        )
    };
    if status.is_ok() && val == 0 {
        ResolvedTheme::Dark
    } else {
        ResolvedTheme::Light
    }
}

/// Convert logical DIPs (at 96 DPI baseline) to physical screen pixels using system DPI.
/// Prevents Per-Monitor V2 windows from appearing tiny on 125% / 150% / 200% displays.
pub fn scale_dip(dip: i32) -> i32 {
    let dpi = unsafe { GetDpiForSystem() }.max(96) as i64;
    ((dip as i64 * dpi + 48) / 96) as i32
}

/// Apply Windows 11 rounded corners, immersive dark/light title bar, and canvas-matched caption color.
pub fn apply_window_dwm_theme(hwnd: HWND, theme: ResolvedTheme, rounded: bool) {
    unsafe {
        if rounded {
            let pref: DWM_WINDOW_CORNER_PREFERENCE = DWMWCP_ROUND;
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWA_WINDOW_CORNER_PREFERENCE,
                (&raw const pref).cast(),
                size_of::<DWM_WINDOW_CORNER_PREFERENCE>() as u32,
            );
        }
        let dark_flag: i32 = match theme {
            ResolvedTheme::Dark => 1,
            ResolvedTheme::Light => 0,
        };
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            (&raw const dark_flag).cast(),
            size_of::<i32>() as u32,
        );
        // COLORREF is 0x00BBGGRR: #FFFFFF (Neutral Light) vs #1A1A1A (Neutral Graphite Dark)
        let caption_color = match theme {
            ResolvedTheme::Light => COLORREF(0x00FF_FFFF),
            ResolvedTheme::Dark => COLORREF(0x001A_1A1A),
        };
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_CAPTION_COLOR,
            (&raw const caption_color).cast(),
            size_of::<COLORREF>() as u32,
        );
    }
}

/// Load the embedded crystal-origami butterfly `.ico` resource (compiled via `build.rs`)
/// at crisp system large (`ICON_BIG`) and small (`ICON_SMALL`) DPI dimensions.
pub fn load_butterfly_icons(hinstance: HINSTANCE) -> (HICON, HICON) {
    unsafe {
        let big_w = GetSystemMetrics(SM_CXICON).max(32);
        let big_h = GetSystemMetrics(SM_CYICON).max(32);
        let sm_w = GetSystemMetrics(SM_CXSMICON).max(16);
        let sm_h = GetSystemMetrics(SM_CYSMICON).max(16);

        // `winresource::set_icon` assigns numeric resource ID 1 (`MAKEINTRESOURCEW(1)`).
        let res_id = PCWSTR(std::ptr::without_provenance(1));

        let big = LoadImageW(
            Some(hinstance),
            res_id,
            IMAGE_ICON,
            big_w,
            big_h,
            LR_DEFAULTCOLOR,
        )
        .map(|h| HICON(h.0))
        .unwrap_or_default();
        let small = LoadImageW(
            Some(hinstance),
            res_id,
            IMAGE_ICON,
            sm_w,
            sm_h,
            LR_DEFAULTCOLOR,
        )
        .map(|h| HICON(h.0))
        .unwrap_or(big);
        (big, small)
    }
}

/// Assign both big (Alt+Tab / Taskbar) and small (caption / tray) butterfly icons to `hwnd`.
pub fn set_window_butterfly_icon(hwnd: HWND, hinstance: HINSTANCE) {
    let (big, small) = load_butterfly_icons(hinstance);
    unsafe {
        if !big.is_invalid() {
            SendMessageW(
                hwnd,
                WM_SETICON,
                Some(windows::Win32::Foundation::WPARAM(1)), // ICON_BIG
                Some(windows::Win32::Foundation::LPARAM(big.0 as isize)),
            );
        }
        if !small.is_invalid() {
            SendMessageW(
                hwnd,
                WM_SETICON,
                Some(windows::Win32::Foundation::WPARAM(0)), // ICON_SMALL
                Some(windows::Win32::Foundation::LPARAM(small.0 as isize)),
            );
        }
    }
}

/// Decoded 256x256 straight-RGBA butterfly image cached once for anti-aliased floating ball rendering.
pub fn butterfly_rgba_256() -> &'static (u32, u32, Vec<u8>) {
    static CACHE: OnceLock<(u32, u32, Vec<u8>)> = OnceLock::new();
    CACHE.get_or_init(|| {
        let img = image::load_from_memory_with_format(BUTTERFLY_PNG_BYTES, image::ImageFormat::Png)
            .expect("embedded swoop-butterfly.png must decode")
            .to_rgba8();
        let (w, h) = img.dimensions();
        (w, h, img.into_raw())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_butterfly_png_and_svg_are_valid() {
        let (w, h, raw) = butterfly_rgba_256();
        assert_eq!(*w, 256);
        assert_eq!(*h, 256);
        assert_eq!(raw.len(), 256 * 256 * 4);
        let svg = include_str!("../assets/icons/swoop-butterfly.svg");
        assert!(svg.contains("viewBox=\"0 0 128 128\""));
        assert!(svg.contains("Swoop"));
    }
}
