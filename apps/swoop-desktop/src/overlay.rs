//! Per-pixel alpha anti-aliased click-through annotation overlay (`UpdateLayeredWindow` + Direct2D + DirectWrite)
//! and compact non-activating high-risk confirmation prompt card.
//!
//! Renders luminous anti-aliased `ring`, `box`, `arrow`, and `line` highlights with DirectWrite
//! callout pills while remaining click-through (`WS_EX_TRANSPARENT`) and excluded from screen
//! capture (`WDA_EXCLUDEFROMCAPTURE`).

#![cfg(target_os = "windows")]
#![allow(unsafe_code)]

use crate::i18n::{Lang, native_strings};
use crate::theme::ResolvedTheme;
use std::cell::RefCell;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use swoop_vision::{NormalizedPoint, ScreenRect};
use tokio::sync::oneshot;
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM};
use windows::Win32::Graphics::Direct2D::Common::{
    D2D_RECT_F, D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_COLOR_F, D2D1_FIGURE_BEGIN_FILLED,
    D2D1_FIGURE_END_CLOSED, D2D1_PIXEL_FORMAT,
};
use windows::Win32::Graphics::Direct2D::{
    D2D1_ANTIALIAS_MODE_PER_PRIMITIVE, D2D1_DRAW_TEXT_OPTIONS_NONE, D2D1_ELLIPSE,
    D2D1_FACTORY_TYPE_SINGLE_THREADED, D2D1_RENDER_TARGET_PROPERTIES,
    D2D1_RENDER_TARGET_TYPE_DEFAULT, D2D1_ROUNDED_RECT, D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE,
    D2D1CreateFactory, ID2D1DCRenderTarget, ID2D1Factory,
};
use windows::Win32::Graphics::DirectWrite::{
    DWRITE_FACTORY_TYPE_SHARED, DWRITE_FONT_STRETCH_NORMAL, DWRITE_FONT_STYLE_NORMAL,
    DWRITE_FONT_WEIGHT_BOLD, DWRITE_FONT_WEIGHT_SEMI_BOLD, DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
    DWRITE_TEXT_ALIGNMENT_CENTER, DWRITE_TEXT_ALIGNMENT_LEADING, DWRITE_WORD_WRAPPING_WRAP,
    DWriteCreateFactory, IDWriteFactory,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Gdi::{
    AC_SRC_ALPHA, AC_SRC_OVER, BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BLENDFUNCTION,
    CreateCompatibleDC, CreateDIBSection, DIB_RGB_COLORS, DeleteDC, DeleteObject, GetDC, ReleaseDC,
    SelectObject,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, GetSystemMetrics, IDC_HAND, LoadCursorW, MA_NOACTIVATE,
    PostMessageW, RegisterClassExW, SM_CXSCREEN, SM_CYSCREEN, SW_HIDE, SW_SHOWNOACTIVATE, SetTimer,
    SetWindowDisplayAffinity, ShowWindow, ULW_ALPHA, UpdateLayeredWindow, WDA_EXCLUDEFROMCAPTURE,
    WM_APP, WM_LBUTTONUP, WM_MOUSEACTIVATE, WM_MOUSEMOVE, WM_TIMER, WNDCLASSEXW, WS_EX_LAYERED,
    WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};
use windows::core::w;

const WM_OVERLAY_REFRESH: u32 = WM_APP + 20;
const WM_CONFIRM_REFRESH: u32 = WM_APP + 21;
const WM_MOUSELEAVE: u32 = 0x02A3;
const TIMER_EXPIRE_ID: usize = 77;

/// Visual primitive rendered for an active on-screen annotation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MarkShape {
    /// Concentric glowing cyan/teal target ring.
    Ring,
    /// Rounded highlight bounding frame with inner reticle.
    Box,
    /// Anti-aliased diagonal pointing arrow aimed at the target point.
    Arrow,
    /// Crisp leader pointer line anchored to the target point.
    Line,
}

/// Decode an optional `[ring]` / `[box]` / `[arrow]` / `[line]` shape tag from a label.
pub fn parse_mark_shape_and_label(raw: &str, default_shape: MarkShape) -> (MarkShape, String) {
    let trimmed = raw.trim();
    for (prefix, shape) in [
        ("[ring]", MarkShape::Ring),
        ("[box]", MarkShape::Box),
        ("[arrow]", MarkShape::Arrow),
        ("[line]", MarkShape::Line),
    ] {
        if let Some(rest) = trimmed
            .get(..prefix.len())
            .filter(|head| head.eq_ignore_ascii_case(prefix))
            .map(|_| trimmed[prefix.len()..].trim_start())
        {
            return (shape, rest.to_string());
        }
    }
    (default_shape, trimmed.to_string())
}

#[derive(Debug, Clone)]
struct ActiveMark {
    id: u64,
    point: NormalizedPoint,
    shape: MarkShape,
    label: Option<String>,
    is_teach: bool,
    alpha: f32,
    fade_out: Option<(Instant, Duration)>,
    expires_at: Instant,
}

#[derive(Debug, Clone)]
struct ActiveToast {
    text: String,
    is_error: bool,
    expires_at: Instant,
}

struct OverlayState {
    next_mark_id: u64,
    marks: Vec<ActiveMark>,
    toast: Option<ActiveToast>,
    theme: ResolvedTheme,
    screen_x: i32,
    screen_y: i32,
    screen_w: i32,
    screen_h: i32,
    dirty: bool,
    visible: bool,
    fast_timer: bool,
}

impl Default for OverlayState {
    fn default() -> Self {
        Self {
            next_mark_id: 1,
            marks: Vec::new(),
            toast: None,
            theme: ResolvedTheme::Dark,
            screen_x: 0,
            screen_y: 0,
            screen_w: 1920,
            screen_h: 1080,
            dirty: false,
            visible: false,
            fast_timer: false,
        }
    }
}

thread_local! {
    static D2D_FACTORY: RefCell<Option<ID2D1Factory>> = const { RefCell::new(None) };
    static DWRITE_FACTORY: RefCell<Option<IDWriteFactory>> = const { RefCell::new(None) };
}

static OVERLAY_STATE: OnceLock<Arc<Mutex<OverlayState>>> = OnceLock::new();

/// Thread-safe handle allowing background Agent tasks to push smooth anti-aliased annotations.
#[derive(Clone)]
pub struct OverlayHandle {
    hwnd_raw: isize,
    state: Arc<Mutex<OverlayState>>,
}

impl OverlayHandle {
    /// Create the click-through per-pixel-alpha overlay window on the UI thread.
    pub fn create(hinstance: HINSTANCE) -> Option<Self> {
        let screen_w = unsafe { GetSystemMetrics(SM_CXSCREEN) }.max(800);
        let screen_h = unsafe { GetSystemMetrics(SM_CYSCREEN) }.max(600);

        let state = OVERLAY_STATE
            .get_or_init(|| {
                Arc::new(Mutex::new(OverlayState {
                    next_mark_id: 1,
                    marks: Vec::new(),
                    toast: None,
                    theme: ResolvedTheme::Dark,
                    screen_x: 0,
                    screen_y: 0,
                    screen_w,
                    screen_h,
                    dirty: false,
                    visible: false,
                    fast_timer: false,
                }))
            })
            .clone();

        unsafe {
            let wc = WNDCLASSEXW {
                cbSize: size_of::<WNDCLASSEXW>() as u32,
                lpfnWndProc: Some(overlay_wnd_proc),
                hInstance: hinstance,
                lpszClassName: w!("SwoopAnnotationOverlay"),
                ..Default::default()
            };
            let _ = RegisterClassExW(&wc);

            let hwnd = CreateWindowExW(
                WS_EX_TOPMOST
                    | WS_EX_TOOLWINDOW
                    | WS_EX_LAYERED
                    | WS_EX_TRANSPARENT
                    | WS_EX_NOACTIVATE,
                w!("SwoopAnnotationOverlay"),
                w!("Swoop Overlay"),
                WS_POPUP,
                0,
                0,
                1,
                1,
                None,
                None,
                Some(hinstance),
                None,
            )
            .ok()?;

            let _ = SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE);
            // Pre-initialize a 1x1 fully transparent layered surface so showing never flashes gray.
            render_overlay_region(
                hwnd,
                0,
                0,
                1,
                1,
                0,
                0,
                screen_w,
                screen_h,
                &[],
                None,
                ResolvedTheme::Dark,
            );
            let _ = SetTimer(Some(hwnd), TIMER_EXPIRE_ID, 250, None);

            Some(Self {
                hwnd_raw: hwnd.0 as isize,
                state,
            })
        }
    }

    /// Synchronize light/dark theme for callout pills and status toasts.
    pub fn set_theme(&self, theme: ResolvedTheme) {
        let mut changed = false;
        if let Ok(mut guard) = self.state.lock()
            && guard.theme != theme
        {
            guard.theme = theme;
            if !guard.marks.is_empty() || guard.toast.is_some() {
                guard.dirty = true;
                changed = true;
            }
        }
        if changed {
            self.notify_refresh();
        }
    }

    /// Align overlay coordinates to the currently active monitor's virtual desktop bounds.
    pub fn set_display_bounds(&self, bounds: ScreenRect) {
        let mut changed = false;
        let nw = (bounds.width as i32).max(320);
        let nh = (bounds.height as i32).max(240);
        if let Ok(mut guard) = self.state.lock()
            && (guard.screen_x != bounds.x
                || guard.screen_y != bounds.y
                || guard.screen_w != nw
                || guard.screen_h != nh)
        {
            guard.screen_x = bounds.x;
            guard.screen_y = bounds.y;
            guard.screen_w = nw;
            guard.screen_h = nh;
            guard.dirty = true;
            changed = true;
        }
        if changed {
            self.notify_refresh();
        }
    }

    /// Display a luminous target ring & optional rounded callout pill at `point`, returning its unique mark ID.
    pub fn show_mark(
        &self,
        point: NormalizedPoint,
        label: Option<String>,
        duration_ms: u64,
    ) -> u64 {
        self.show_shaped_mark(point, MarkShape::Ring, label, duration_ms)
    }

    /// Display an anti-aliased annotation with an explicit [`MarkShape`] (`ring`/`box`/`arrow`/`line`),
    /// returning its unique mark ID for scroll tracking or updates.
    pub fn show_shaped_mark(
        &self,
        point: NormalizedPoint,
        shape: MarkShape,
        label: Option<String>,
        duration_ms: u64,
    ) -> u64 {
        let mut assigned_id = 0u64;
        if let Ok(mut guard) = self.state.lock() {
            assigned_id = guard.next_mark_id;
            guard.next_mark_id = guard.next_mark_id.wrapping_add(1).max(1);
            guard.marks.push(ActiveMark {
                id: assigned_id,
                point,
                shape,
                label,
                is_teach: false,
                alpha: 1.0,
                fade_out: None,
                expires_at: Instant::now() + Duration::from_millis(duration_ms.clamp(400, 30_000)),
            });
            if guard.marks.len() > 8 {
                let excess = guard.marks.len() - 8;
                guard.marks.drain(0..excess);
            }
            guard.dirty = true;
        }
        self.notify_refresh();
        assigned_id
    }

    /// Display a persistent, high-clarity Teach / Guide highlight & step instruction card,
    /// returning its unique mark ID.
    pub fn show_teach_mark(&self, point: NormalizedPoint, label: String, duration_ms: u64) -> u64 {
        let (shape, clean_label) = parse_mark_shape_and_label(&label, MarkShape::Box);
        let mut assigned_id = 0u64;
        if let Ok(mut guard) = self.state.lock() {
            assigned_id = guard.next_mark_id;
            guard.next_mark_id = guard.next_mark_id.wrapping_add(1).max(1);
            guard.marks.clear();
            guard.marks.push(ActiveMark {
                id: assigned_id,
                point,
                shape,
                label: Some(clean_label),
                is_teach: true,
                alpha: 1.0,
                fade_out: None,
                expires_at: Instant::now()
                    + Duration::from_millis(duration_ms.clamp(1_000, 180_000)),
            });
            guard.dirty = true;
        }
        self.notify_refresh();
        assigned_id
    }

    /// Smoothly update an active mark's position by ID (driven by local scroll/drag tracking).
    /// Returns `true` if the mark exists and is still active.
    pub fn update_mark_point(&self, id: u64, target: NormalizedPoint) -> bool {
        let mut updated = false;
        let mut found = false;
        if let Ok(mut guard) = self.state.lock()
            && let Some(mark) = guard.marks.iter_mut().find(|m| m.id == id)
        {
            found = true;
            let dx = target.x - mark.point.x;
            let dy = target.y - mark.point.y;
            let dist = (dx * dx + dy * dy).sqrt();
            if dist > 0.0004 {
                // Blend minor tracking jitter smoothly while following large scroll jumps crisply.
                let factor = if dist < 0.012 { 0.68 } else { 0.90 };
                mark.point.x = (mark.point.x + dx * factor).clamp(0.0, 1.0);
                mark.point.y = (mark.point.y + dy * factor).clamp(0.0, 1.0);
                guard.dirty = true;
                updated = true;
            }
        }
        if updated {
            self.notify_refresh();
        }
        found
    }

    /// Smoothly fade out and remove an active mark by ID (used when a tracked target scrolls out of view).
    pub fn fade_out_mark(&self, id: u64, fade_ms: u64) {
        let mut changed = false;
        if let Ok(mut guard) = self.state.lock()
            && let Some(mark) = guard.marks.iter_mut().find(|m| m.id == id)
            && mark.fade_out.is_none()
        {
            let dur = Duration::from_millis(fade_ms.clamp(80, 1_500));
            mark.fade_out = Some((Instant::now(), dur));
            let fade_end = Instant::now() + dur;
            if fade_end < mark.expires_at {
                mark.expires_at = fade_end;
            }
            guard.dirty = true;
            changed = true;
        }
        if changed {
            self.notify_refresh();
        }
    }

    /// Return true when at least one non-expired mark is currently active on screen.
    pub fn has_active_marks(&self) -> bool {
        let now = Instant::now();
        self.state
            .lock()
            .map(|g| g.marks.iter().any(|m| m.expires_at > now))
            .unwrap_or(false)
    }

    /// Show a sleek top-center floating status/result pill (auto-dismisses after `duration_ms`).
    pub fn show_toast(&self, text: impl Into<String>, is_error: bool, duration_ms: u64) {
        let msg = text.into();
        if msg.trim().is_empty() {
            return;
        }
        if let Ok(mut guard) = self.state.lock() {
            guard.toast = Some(ActiveToast {
                text: msg,
                is_error,
                expires_at: Instant::now() + Duration::from_millis(duration_ms.clamp(800, 180_000)),
            });
            guard.dirty = true;
        }
        self.notify_refresh();
    }

    /// Clear all active on-screen annotations immediately.
    pub fn clear(&self) {
        if let Ok(mut guard) = self.state.lock()
            && (!guard.marks.is_empty() || guard.toast.is_some())
        {
            guard.marks.clear();
            guard.toast = None;
            guard.dirty = true;
        }
        self.notify_refresh();
    }

    fn notify_refresh(&self) {
        unsafe {
            let _ = PostMessageW(
                Some(HWND(self.hwnd_raw as *mut core::ffi::c_void)),
                WM_OVERLAY_REFRESH,
                WPARAM(0),
                LPARAM(0),
            );
        }
    }
}

unsafe extern "system" fn overlay_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_OVERLAY_REFRESH | WM_TIMER => {
            let snapshot = OVERLAY_STATE
                .get()
                .and_then(|s| s.lock().ok())
                .and_then(|mut guard| {
                    let now = Instant::now();
                    let prev_marks = guard.marks.len();
                    let mut any_fading = false;
                    for mark in &mut guard.marks {
                        if let Some((started, dur)) = mark.fade_out {
                            let frac = (started.elapsed().as_secs_f32()
                                / dur.as_secs_f32().max(0.01))
                            .clamp(0.0, 1.0);
                            mark.alpha = (1.0 - frac).clamp(0.0, 1.0);
                            any_fading = true;
                        }
                    }
                    if any_fading {
                        guard.dirty = true;
                    }
                    guard.marks.retain(|m| m.expires_at > now && m.alpha > 0.02);
                    if guard.marks.len() != prev_marks {
                        guard.dirty = true;
                    }
                    if guard.toast.as_ref().is_some_and(|t| t.expires_at <= now) {
                        guard.toast = None;
                        guard.dirty = true;
                    }
                    let desired_fast = any_fading && !guard.marks.is_empty();
                    let timer_change = if desired_fast != guard.fast_timer {
                        guard.fast_timer = desired_fast;
                        Some(if desired_fast { 33u32 } else { 250u32 })
                    } else {
                        None
                    };
                    if !guard.dirty {
                        return timer_change.map(|ms| {
                            (
                                guard.screen_x,
                                guard.screen_y,
                                guard.screen_w,
                                guard.screen_h,
                                Vec::new(),
                                None,
                                guard.theme,
                                guard.visible,
                                guard.visible,
                                Some(ms),
                                false,
                            )
                        });
                    }
                    guard.dirty = false;
                    let was_visible = guard.visible;
                    let now_visible = !guard.marks.is_empty() || guard.toast.is_some();
                    guard.visible = now_visible;
                    Some((
                        guard.screen_x,
                        guard.screen_y,
                        guard.screen_w,
                        guard.screen_h,
                        guard.marks.clone(),
                        guard.toast.clone(),
                        guard.theme,
                        was_visible,
                        now_visible,
                        timer_change,
                        true,
                    ))
                });

            if let Some((
                sx,
                sy,
                sw,
                sh,
                marks,
                toast,
                theme,
                was_visible,
                now_visible,
                timer_change,
                should_render,
            )) = snapshot
            {
                unsafe {
                    if let Some(ms) = timer_change {
                        let _ = SetTimer(Some(hwnd), TIMER_EXPIRE_ID, ms, None);
                    }
                    if should_render {
                        if !now_visible {
                            if was_visible {
                                let _ = ShowWindow(hwnd, SW_HIDE);
                            }
                        } else {
                            // Compute tight bounding region so simple marks/toasts NEVER cover the
                            // entire 2K/4K screen (eliminating fullscreen DWM gray flashes completely).
                            let (rx, ry, rw, rh) =
                                compute_overlay_bounds(sw, sh, &marks, toast.as_ref());
                            render_overlay_region(
                                hwnd,
                                rx,
                                ry,
                                rw,
                                rh,
                                sx,
                                sy,
                                sw,
                                sh,
                                &marks,
                                toast.as_ref(),
                                theme,
                            );
                            if !was_visible {
                                let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
                            }
                        }
                    }
                }
            }
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

/// Compute a minimal pixel rectangle covering all active marks and/or top toast pill.
fn compute_overlay_bounds(
    sw: i32,
    sh: i32,
    marks: &[ActiveMark],
    toast: Option<&ActiveToast>,
) -> (i32, i32, i32, i32) {
    let mut min_x = sw;
    let mut min_y = sh;
    let mut max_x = 0i32;
    let mut max_y = 0i32;

    if let Some(t) = toast {
        let chars = t.text.chars().count().min(64);
        let est_w = (chars as f32 * 11.5 + 72.0).clamp(188.0, (sw as f32 * 0.68).max(328.0)) as i32;
        let left = ((sw - est_w) / 2 - 8).max(0);
        min_x = min_x.min(left);
        min_y = min_y.min(18);
        max_x = max_x.max((left + est_w + 16).min(sw));
        max_y = max_y.max(76.min(sh));
    }

    for m in marks {
        let cx = (m.point.x.clamp(0.0, 1.0) * (sw - 1) as f32).round() as i32;
        let cy = (m.point.y.clamp(0.0, 1.0) * (sh - 1) as f32).round() as i32;
        let shape_pad = match m.shape {
            MarkShape::Ring => 44,
            MarkShape::Box => 56,
            MarkShape::Arrow | MarkShape::Line => 72,
        };
        let (pad_l, pad_r, pad_v) = if m.label.is_some() {
            (430, 430, 130)
        } else {
            (shape_pad, shape_pad, shape_pad)
        };
        min_x = min_x.min((cx - pad_l).max(0));
        min_y = min_y.min((cy - pad_v).max(0));
        max_x = max_x.max((cx + pad_r).min(sw));
        max_y = max_y.max((cy + pad_v).min(sh));
    }

    let rw = (max_x - min_x).max(1);
    let rh = (max_y - min_y).max(1);
    (min_x, min_y, rw, rh)
}

#[allow(clippy::too_many_arguments)]
unsafe fn render_overlay_region(
    hwnd: HWND,
    rx: i32,
    ry: i32,
    rw: i32,
    rh: i32,
    sx: i32,
    sy: i32,
    sw: i32,
    sh: i32,
    marks: &[ActiveMark],
    toast: Option<&ActiveToast>,
    theme: ResolvedTheme,
) {
    let screen_dc = unsafe { GetDC(None) };
    if screen_dc.is_invalid() {
        return;
    }
    let mem_dc = unsafe { CreateCompatibleDC(Some(screen_dc)) };
    if mem_dc.is_invalid() {
        unsafe { ReleaseDC(None, screen_dc) };
        return;
    }

    let bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: rw,
            biHeight: -rh,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };

    let mut bits: *mut core::ffi::c_void = std::ptr::null_mut();
    let Ok(dib) =
        (unsafe { CreateDIBSection(Some(mem_dc), &bmi, DIB_RGB_COLORS, &mut bits, None, 0) })
    else {
        unsafe {
            let _ = DeleteDC(mem_dc);
            ReleaseDC(None, screen_dc);
        }
        return;
    };

    if !bits.is_null() {
        let len = (rw.max(0) as usize) * (rh.max(0) as usize) * 4;
        unsafe { std::ptr::write_bytes(bits as *mut u8, 0, len) };
    }

    let prev = unsafe { SelectObject(mem_dc, dib.into()) };

    if !marks.is_empty() || toast.is_some() {
        unsafe { paint_marks_d2d(mem_dc, rx, ry, rw, rh, sw, sh, marks, toast, theme) };
    }

    let dst_pt = POINT {
        x: sx + rx,
        y: sy + ry,
    };
    let src_pt = POINT { x: 0, y: 0 };
    let sz = SIZE { cx: rw, cy: rh };
    let blend = BLENDFUNCTION {
        BlendOp: AC_SRC_OVER as u8,
        BlendFlags: 0,
        SourceConstantAlpha: 255,
        AlphaFormat: AC_SRC_ALPHA as u8,
    };

    unsafe {
        let _ = UpdateLayeredWindow(
            hwnd,
            Some(screen_dc),
            Some(&dst_pt),
            Some(&sz),
            Some(mem_dc),
            Some(&src_pt),
            Default::default(),
            Some(&blend),
            ULW_ALPHA,
        );
        SelectObject(mem_dc, prev);
        let _ = DeleteObject(dib.into());
        let _ = DeleteDC(mem_dc);
        ReleaseDC(None, screen_dc);
    }
}

fn ensure_d2d_factory() -> Option<ID2D1Factory> {
    D2D_FACTORY.with(|cell| {
        if cell.borrow().is_none()
            && let Ok(f) = unsafe { D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None) }
        {
            *cell.borrow_mut() = Some(f);
        }
        cell.borrow().clone()
    })
}

fn ensure_dwrite_factory() -> Option<IDWriteFactory> {
    DWRITE_FACTORY.with(|cell| {
        if cell.borrow().is_none()
            && let Ok(dw) = unsafe { DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED) }
        {
            *cell.borrow_mut() = Some(dw);
        }
        cell.borrow().clone()
    })
}

#[allow(clippy::too_many_arguments)]
unsafe fn paint_marks_d2d(
    hdc: windows::Win32::Graphics::Gdi::HDC,
    rx: i32,
    ry: i32,
    rw: i32,
    rh: i32,
    sw: i32,
    sh: i32,
    marks: &[ActiveMark],
    toast: Option<&ActiveToast>,
    theme: ResolvedTheme,
) {
    let Some(factory) = ensure_d2d_factory() else {
        return;
    };

    let props = D2D1_RENDER_TARGET_PROPERTIES {
        r#type: D2D1_RENDER_TARGET_TYPE_DEFAULT,
        pixelFormat: D2D1_PIXEL_FORMAT {
            format: DXGI_FORMAT_B8G8R8A8_UNORM,
            alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
        },
        dpiX: 96.0,
        dpiY: 96.0,
        ..Default::default()
    };

    let Ok(rt): Result<ID2D1DCRenderTarget, _> = (unsafe { factory.CreateDCRenderTarget(&props) })
    else {
        return;
    };

    let bind_rect = RECT {
        left: 0,
        top: 0,
        right: rw,
        bottom: rh,
    };
    if unsafe { rt.BindDC(hdc, &bind_rect) }.is_err() {
        return;
    }

    let dwrite = ensure_dwrite_factory();
    let text_format = dwrite.as_ref().and_then(|dw| {
        let fmt = unsafe {
            dw.CreateTextFormat(
                w!("Segoe UI Variable"),
                None,
                DWRITE_FONT_WEIGHT_SEMI_BOLD,
                DWRITE_FONT_STYLE_NORMAL,
                DWRITE_FONT_STRETCH_NORMAL,
                13.5,
                w!(""),
            )
            .or_else(|_| {
                dw.CreateTextFormat(
                    w!("Microsoft YaHei UI"),
                    None,
                    DWRITE_FONT_WEIGHT_SEMI_BOLD,
                    DWRITE_FONT_STYLE_NORMAL,
                    DWRITE_FONT_STRETCH_NORMAL,
                    13.5,
                    w!(""),
                )
            })
        }
        .ok()?;
        unsafe {
            let _ = fmt.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER);
            let _ = fmt.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER);
        }
        Some(fmt)
    });

    let make_pt = |x: f32, y: f32| {
        let mut e = D2D1_ELLIPSE::default();
        e.point.x = x;
        e.point.y = y;
        e.point
    };

    unsafe {
        rt.SetAntialiasMode(D2D1_ANTIALIAS_MODE_PER_PRIMITIVE);
        rt.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
        rt.BeginDraw();
        rt.Clear(Some(&D2D1_COLOR_F {
            r: 0.0,
            g: 0.0,
            b: 0.0,
            a: 0.0,
        }));

        let ox = rx as f32;
        let oy = ry as f32;

        for mark in marks {
            let a = mark.alpha.clamp(0.0, 1.0);
            let halo_brush = rt
                .CreateSolidColorBrush(
                    &D2D1_COLOR_F {
                        r: 0.055,
                        g: 0.647,
                        b: 0.914,
                        a: 0.20 * a,
                    },
                    None,
                )
                .ok();
            let ring_brush = rt
                .CreateSolidColorBrush(
                    &D2D1_COLOR_F {
                        r: 0.078,
                        g: 0.722,
                        b: 0.651,
                        a: 0.95 * a,
                    },
                    None,
                )
                .ok();
            let core_brush = rt
                .CreateSolidColorBrush(
                    &D2D1_COLOR_F {
                        r: 0.055,
                        g: 0.647,
                        b: 0.914,
                        a: 0.98 * a,
                    },
                    None,
                )
                .ok();
            let (pill_bg_c, pill_border_c, text_c) = match theme {
                ResolvedTheme::Light => (
                    D2D1_COLOR_F {
                        r: 0.985,
                        g: 0.988,
                        b: 0.996,
                        a: 0.95 * a,
                    },
                    D2D1_COLOR_F {
                        r: 0.008,
                        g: 0.518,
                        b: 0.780,
                        a: 0.45 * a,
                    },
                    D2D1_COLOR_F {
                        r: 0.094,
                        g: 0.094,
                        b: 0.106,
                        a,
                    },
                ),
                ResolvedTheme::Dark => (
                    D2D1_COLOR_F {
                        r: 0.094,
                        g: 0.106,
                        b: 0.133,
                        a: 0.92 * a,
                    },
                    D2D1_COLOR_F {
                        r: 0.220,
                        g: 0.741,
                        b: 0.973,
                        a: 0.60 * a,
                    },
                    D2D1_COLOR_F {
                        r: 0.973,
                        g: 0.980,
                        b: 0.988,
                        a,
                    },
                ),
            };
            let pill_bg = rt.CreateSolidColorBrush(&pill_bg_c, None).ok();
            let pill_border = rt.CreateSolidColorBrush(&pill_border_c, None).ok();
            let text_brush = rt.CreateSolidColorBrush(&text_c, None).ok();

            let cx = mark.point.x.clamp(0.0, 1.0) * (sw - 1) as f32 - ox;
            let cy = mark.point.y.clamp(0.0, 1.0) * (sh - 1) as f32 - oy;
            let make_ellipse = |ex: f32, ey: f32, r: f32| D2D1_ELLIPSE {
                point: make_pt(ex, ey),
                radiusX: r,
                radiusY: r,
            };

            let mut callout_anchor_x = cx;
            let mut callout_anchor_y = cy;

            match mark.shape {
                MarkShape::Ring => {
                    if let Some(b) = &halo_brush {
                        rt.FillEllipse(&make_ellipse(cx, cy, 28.0), b);
                    }
                    if let Some(b) = &ring_brush {
                        rt.DrawEllipse(&make_ellipse(cx, cy, 20.0), b, 2.5, None);
                    }
                    if let Some(b) = &core_brush {
                        rt.FillEllipse(&make_ellipse(cx, cy, 4.5), b);
                    }
                }
                MarkShape::Box => {
                    let box_w = if mark.is_teach { 78.0_f32 } else { 72.0_f32 };
                    let box_h = if mark.is_teach { 46.0_f32 } else { 42.0_f32 };
                    let bx = (cx - box_w * 0.5).clamp(8.0 - ox, sw as f32 - box_w - 8.0 - ox);
                    let by = (cy - box_h * 0.5).clamp(8.0 - oy, sh as f32 - box_h - 8.0 - oy);
                    let outer_rect = D2D1_ROUNDED_RECT {
                        rect: D2D_RECT_F {
                            left: bx - 3.0,
                            top: by - 3.0,
                            right: bx + box_w + 3.0,
                            bottom: by + box_h + 3.0,
                        },
                        radiusX: 13.0,
                        radiusY: 13.0,
                    };
                    let target_rounded = D2D1_ROUNDED_RECT {
                        rect: D2D_RECT_F {
                            left: bx,
                            top: by,
                            right: bx + box_w,
                            bottom: by + box_h,
                        },
                        radiusX: 11.0,
                        radiusY: 11.0,
                    };
                    if let Some(b) = &halo_brush {
                        rt.FillRoundedRectangle(&outer_rect, b);
                    }
                    if let Some(b) = &ring_brush {
                        rt.DrawRoundedRectangle(&target_rounded, b, 2.8, None);
                    }
                    if let Some(b) = &core_brush {
                        rt.FillEllipse(&make_ellipse(cx, cy, 4.0), b);
                    }
                }
                MarkShape::Arrow => {
                    // Point from a clean 45° diagonal tail toward the target tip `(cx, cy)`,
                    // flipping away from viewport edges so the arrow never clips.
                    let abs_x = cx + ox;
                    let abs_y = cy + oy;
                    let dir_x = if abs_x > sw as f32 - 110.0 { -1.0 } else { 1.0 };
                    let dir_y = if abs_y < 110.0 { 1.0 } else { -1.0 };
                    let tail_x = cx + dir_x * 46.0;
                    let tail_y = cy + dir_y * 46.0;
                    let tip_x = cx + dir_x * 6.0;
                    let tip_y = cy + dir_y * 6.0;

                    // Target ripple at the destination point
                    if let Some(b) = &halo_brush {
                        rt.FillEllipse(&make_ellipse(cx, cy, 13.0), b);
                    }
                    if let Some(b) = &core_brush {
                        rt.FillEllipse(&make_ellipse(cx, cy, 3.8), b);
                    }

                    // Anti-aliased glow + crisp shaft line
                    let vx = tip_x - tail_x;
                    let vy = tip_y - tail_y;
                    let len = (vx * vx + vy * vy).sqrt().max(1.0);
                    let ux = vx / len;
                    let uy = vy / len;
                    let shaft_end_x = tip_x - ux * 11.0;
                    let shaft_end_y = tip_y - uy * 11.0;

                    if let Some(b) = &halo_brush {
                        rt.DrawLine(
                            make_pt(tail_x, tail_y),
                            make_pt(shaft_end_x, shaft_end_y),
                            b,
                            8.0,
                            None,
                        );
                    }
                    if let Some(b) = &ring_brush {
                        rt.DrawLine(
                            make_pt(tail_x, tail_y),
                            make_pt(shaft_end_x, shaft_end_y),
                            b,
                            3.2,
                            None,
                        );
                    }

                    // Filled triangular arrowhead via ID2D1PathGeometry
                    let px = -uy;
                    let py = ux;
                    let base_x = tip_x - ux * 14.0;
                    let base_y = tip_y - uy * 14.0;
                    let wing1 = make_pt(base_x + px * 7.5, base_y + py * 7.5);
                    let wing2 = make_pt(base_x - px * 7.5, base_y - py * 7.5);
                    if let (Ok(path), Some(b)) = (factory.CreatePathGeometry(), &core_brush)
                        && let Ok(sink) = path.Open()
                    {
                        sink.BeginFigure(make_pt(tip_x, tip_y), D2D1_FIGURE_BEGIN_FILLED);
                        sink.AddLine(wing1);
                        sink.AddLine(wing2);
                        sink.EndFigure(D2D1_FIGURE_END_CLOSED);
                        if sink.Close().is_ok() {
                            rt.FillGeometry(&path, b, None);
                        }
                    }

                    callout_anchor_x = tail_x;
                    callout_anchor_y = tail_y;
                }
                MarkShape::Line => {
                    let abs_x = cx + ox;
                    let abs_y = cy + oy;
                    let dir_x = if abs_x > sw as f32 - 120.0 { -1.0 } else { 1.0 };
                    let dir_y = if abs_y < 90.0 { 1.0 } else { -1.0 };
                    let end_x = cx + dir_x * 42.0;
                    let end_y = cy + dir_y * 28.0;

                    if let Some(b) = &halo_brush {
                        rt.DrawLine(make_pt(cx, cy), make_pt(end_x, end_y), b, 7.0, None);
                        rt.FillEllipse(&make_ellipse(cx, cy, 11.0), b);
                    }
                    if let Some(b) = &ring_brush {
                        rt.DrawLine(make_pt(cx, cy), make_pt(end_x, end_y), b, 2.6, None);
                    }
                    if let Some(b) = &core_brush {
                        rt.FillEllipse(&make_ellipse(cx, cy, 5.0), b);
                        rt.FillEllipse(&make_ellipse(end_x, end_y, 3.0), b);
                    }

                    callout_anchor_x = end_x;
                    callout_anchor_y = end_y;
                }
            }

            if let (Some(label), Some(bg), Some(border), Some(tb), Some(tf)) = (
                &mark.label,
                &pill_bg,
                &pill_border,
                &text_brush,
                &text_format,
            ) && !label.trim().is_empty()
            {
                if mark.is_teach || label.chars().count() > 18 {
                    let _ = tf.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_LEADING);
                    let _ = tf.SetWordWrapping(DWRITE_WORD_WRAPPING_WRAP);
                    let chars = label.chars().count();
                    let est_w = (chars as f32 * 13.0 + 34.0).clamp(160.0, 340.0);
                    let lines = ((chars as f32 * 13.0) / (est_w - 28.0)).ceil().max(1.0);
                    let pill_h = (lines * 20.0 + 18.0).clamp(36.0, 96.0);
                    let gap = match mark.shape {
                        MarkShape::Box => 46.0,
                        MarkShape::Arrow | MarkShape::Line => 12.0,
                        MarkShape::Ring => 30.0,
                    };
                    let prefer_right = callout_anchor_x + ox + gap + est_w <= sw as f32 - 14.0;
                    let left = if prefer_right {
                        callout_anchor_x + gap
                    } else {
                        (callout_anchor_x - gap - est_w).max(14.0 - ox)
                    };
                    let top = (callout_anchor_y - pill_h * 0.5)
                        .clamp(14.0 - oy, sh as f32 - pill_h - 14.0 - oy);
                    let rect = D2D_RECT_F {
                        left,
                        top,
                        right: left + est_w,
                        bottom: top + pill_h,
                    };
                    let rounded = D2D1_ROUNDED_RECT {
                        rect,
                        radiusX: 12.0,
                        radiusY: 12.0,
                    };
                    rt.FillRoundedRectangle(&rounded, bg);
                    rt.DrawRoundedRectangle(&rounded, border, 1.5, None);

                    let pad_rect = D2D_RECT_F {
                        left: rect.left + 12.0,
                        top: rect.top + 6.0,
                        right: rect.right - 12.0,
                        bottom: rect.bottom - 6.0,
                    };
                    let wide: Vec<u16> = label.encode_utf16().collect();
                    rt.DrawText(
                        &wide,
                        tf,
                        &pad_rect,
                        tb,
                        D2D1_DRAW_TEXT_OPTIONS_NONE,
                        Default::default(),
                    );
                    let _ = tf.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER);
                } else {
                    let est_w = (label.chars().count() as f32 * 12.5 + 32.0).clamp(108.0, 360.0);
                    let pill_h = 32.0_f32;
                    let gap = match mark.shape {
                        MarkShape::Box => 44.0,
                        MarkShape::Arrow | MarkShape::Line => 10.0,
                        MarkShape::Ring => 28.0,
                    };
                    let prefer_right = callout_anchor_x + ox + gap + est_w <= sw as f32 - 14.0;
                    let left = if prefer_right {
                        callout_anchor_x + gap
                    } else {
                        (callout_anchor_x - gap - est_w).max(14.0 - ox)
                    };
                    let top = (callout_anchor_y - pill_h / 2.0)
                        .clamp(14.0 - oy, sh as f32 - pill_h - 14.0 - oy);
                    let rect = D2D_RECT_F {
                        left,
                        top,
                        right: left + est_w,
                        bottom: top + pill_h,
                    };
                    let rounded = D2D1_ROUNDED_RECT {
                        rect,
                        radiusX: 10.0,
                        radiusY: 10.0,
                    };
                    rt.FillRoundedRectangle(&rounded, bg);
                    rt.DrawRoundedRectangle(&rounded, border, 1.3, None);

                    let wide: Vec<u16> = label.encode_utf16().collect();
                    rt.DrawText(
                        &wide,
                        tf,
                        &rect,
                        tb,
                        D2D1_DRAW_TEXT_OPTIONS_NONE,
                        Default::default(),
                    );
                }
            }
        }

        // Top-center sleek floating status/result toast pill
        if let (Some(t), Some(tf)) = (toast, &text_format) {
            let (toast_bg_c, toast_border_c, toast_text_c) = match theme {
                ResolvedTheme::Light => (
                    D2D1_COLOR_F {
                        r: 0.985,
                        g: 0.988,
                        b: 0.996,
                        a: 0.95,
                    },
                    D2D1_COLOR_F {
                        r: 0.008,
                        g: 0.518,
                        b: 0.780,
                        a: 0.42,
                    },
                    D2D1_COLOR_F {
                        r: 0.094,
                        g: 0.094,
                        b: 0.106,
                        a: 1.0,
                    },
                ),
                ResolvedTheme::Dark => (
                    D2D1_COLOR_F {
                        r: 0.094,
                        g: 0.106,
                        b: 0.133,
                        a: 0.90,
                    },
                    D2D1_COLOR_F {
                        r: 0.220,
                        g: 0.741,
                        b: 0.973,
                        a: 0.55,
                    },
                    D2D1_COLOR_F {
                        r: 0.973,
                        g: 0.980,
                        b: 0.988,
                        a: 1.0,
                    },
                ),
            };
            let pill_bg = rt.CreateSolidColorBrush(&toast_bg_c, None).ok();
            let pill_border = rt.CreateSolidColorBrush(&toast_border_c, None).ok();
            let text_brush = rt.CreateSolidColorBrush(&toast_text_c, None).ok();
            if let (Some(bg), Some(border), Some(tb)) = (&pill_bg, &pill_border, &text_brush) {
                let display_text: String = if t.text.chars().count() > 64 {
                    let mut s: String = t.text.chars().take(63).collect();
                    s.push('…');
                    s
                } else {
                    t.text.clone()
                };
                let est_w = (display_text.chars().count() as f32 * 11.5 + 64.0)
                    .clamp(180.0, (sw as f32 * 0.65).max(320.0));
                let pill_h = 40.0_f32;
                let left = ((sw as f32) - est_w) * 0.5 - ox;
                let top = 26.0_f32 - oy;
                let pill_rect = D2D_RECT_F {
                    left,
                    top,
                    right: left + est_w,
                    bottom: top + pill_h,
                };
                let rounded = D2D1_ROUNDED_RECT {
                    rect: pill_rect,
                    radiusX: 20.0,
                    radiusY: 20.0,
                };
                rt.FillRoundedRectangle(&rounded, bg);
                rt.DrawRoundedRectangle(&rounded, border, 1.3, None);

                let dot_color = if t.is_error {
                    D2D1_COLOR_F {
                        r: 0.937,
                        g: 0.267,
                        b: 0.267,
                        a: 1.0,
                    }
                } else {
                    D2D1_COLOR_F {
                        r: 0.133,
                        g: 0.773,
                        b: 0.369,
                        a: 1.0,
                    }
                };
                if let Ok(dot_brush) = rt.CreateSolidColorBrush(&dot_color, None) {
                    let dot = D2D1_ELLIPSE {
                        point: make_pt(left + 20.0, top + pill_h * 0.5),
                        radiusX: 4.5,
                        radiusY: 4.5,
                    };
                    rt.FillEllipse(&dot, &dot_brush);
                }

                let text_rect = D2D_RECT_F {
                    left: left + 30.0,
                    top,
                    right: left + est_w - 14.0,
                    bottom: top + pill_h,
                };
                let wide: Vec<u16> = display_text.encode_utf16().collect();
                rt.DrawText(
                    &wide,
                    tf,
                    &text_rect,
                    tb,
                    D2D1_DRAW_TEXT_OPTIONS_NONE,
                    Default::default(),
                );
            }
        }

        let _ = rt.EndDraw(None, None);
    }
}

// ============================================================================
// Compact non-activating confirmation card rendered beside the floating orb
// ============================================================================

const CONFIRM_CARD_W: i32 = 324;
const CONFIRM_CARD_H: i32 = 128;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ConfirmHover {
    None,
    Approve,
    Cancel,
}

struct ActiveConfirmPrompt {
    anchor: RECT,
    risk_label: String,
    title: String,
    reason: String,
    is_critical: bool,
    responder: Option<oneshot::Sender<bool>>,
}

struct ConfirmCardState {
    active: Option<ActiveConfirmPrompt>,
    hover: ConfirmHover,
    theme: ResolvedTheme,
    lang: Lang,
    visible: bool,
    screen_x: i32,
    screen_y: i32,
    screen_w: i32,
    screen_h: i32,
}

static CONFIRM_STATE: OnceLock<Arc<Mutex<ConfirmCardState>>> = OnceLock::new();

/// Thread-safe handle to the compact clickable confirmation prompt positioned next to the
/// floating butterfly orb. Uses `WS_EX_NOACTIVATE` + `MA_NOACTIVATE` so clicking Confirm/Cancel
/// never steals foreground focus from the target application window.
#[derive(Clone)]
pub struct ConfirmPromptHandle {
    hwnd_raw: isize,
    state: Arc<Mutex<ConfirmCardState>>,
}

impl ConfirmPromptHandle {
    pub fn create(hinstance: HINSTANCE) -> Option<Self> {
        let screen_w = unsafe { GetSystemMetrics(SM_CXSCREEN) }.max(800);
        let screen_h = unsafe { GetSystemMetrics(SM_CYSCREEN) }.max(600);

        let state = CONFIRM_STATE
            .get_or_init(|| {
                Arc::new(Mutex::new(ConfirmCardState {
                    active: None,
                    hover: ConfirmHover::None,
                    theme: ResolvedTheme::Dark,
                    lang: Lang::ZhCn,
                    visible: false,
                    screen_x: 0,
                    screen_y: 0,
                    screen_w,
                    screen_h,
                }))
            })
            .clone();

        unsafe {
            let wc = WNDCLASSEXW {
                cbSize: size_of::<WNDCLASSEXW>() as u32,
                lpfnWndProc: Some(confirm_wnd_proc),
                hInstance: hinstance,
                hCursor: LoadCursorW(None, IDC_HAND).unwrap_or_default(),
                lpszClassName: w!("SwoopConfirmCard"),
                ..Default::default()
            };
            let _ = RegisterClassExW(&wc);

            let hwnd = CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_LAYERED | WS_EX_NOACTIVATE,
                w!("SwoopConfirmCard"),
                w!("Swoop Confirm"),
                WS_POPUP,
                0,
                0,
                CONFIRM_CARD_W,
                CONFIRM_CARD_H,
                None,
                None,
                Some(hinstance),
                None,
            )
            .ok()?;

            let _ = SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE);
            Some(Self {
                hwnd_raw: hwnd.0 as isize,
                state,
            })
        }
    }

    /// Synchronize light/dark theme and language for the confirmation card.
    pub fn set_theme_and_lang(&self, theme: ResolvedTheme, lang: Lang) {
        let mut need_refresh = false;
        if let Ok(mut guard) = self.state.lock()
            && (guard.theme != theme || guard.lang != lang)
        {
            guard.theme = theme;
            guard.lang = lang;
            need_refresh = guard.active.is_some();
        }
        if need_refresh {
            self.notify_refresh();
        }
    }

    /// Align confirmation card clamping bounds to the active display.
    pub fn set_display_bounds(&self, bounds: ScreenRect) {
        if let Ok(mut guard) = self.state.lock() {
            guard.screen_x = bounds.x;
            guard.screen_y = bounds.y;
            guard.screen_w = (bounds.width as i32).max(320);
            guard.screen_h = (bounds.height as i32).max(240);
        }
    }

    /// Display the confirmation prompt next to `anchor` (the floating ball rect).
    pub fn show(
        &self,
        anchor: RECT,
        risk_label: String,
        title: String,
        reason: String,
        is_critical: bool,
        responder: oneshot::Sender<bool>,
    ) {
        if let Ok(mut guard) = self.state.lock() {
            guard.active = Some(ActiveConfirmPrompt {
                anchor,
                risk_label,
                title,
                reason,
                is_critical,
                responder: Some(responder),
            });
            guard.hover = ConfirmHover::None;
        }
        self.notify_refresh();
    }

    /// Resolve the currently displayed confirmation prompt (from button click or voice response).
    /// Returns `true` if a pending confirmation was active and resolved.
    pub fn resolve(&self, approved: bool) -> bool {
        let sender = self
            .state
            .lock()
            .ok()
            .and_then(|mut g| g.active.take().and_then(|mut a| a.responder.take()));
        if let Some(tx) = sender {
            let _ = tx.send(approved);
            self.notify_refresh();
            true
        } else {
            false
        }
    }

    /// Dismiss the confirmation prompt without resolving (e.g. on timeout, steering, or double-Esc).
    pub fn dismiss(&self) {
        let mut had_active = false;
        if let Ok(mut guard) = self.state.lock()
            && guard.active.is_some()
        {
            guard.active = None;
            guard.hover = ConfirmHover::None;
            had_active = true;
        }
        if had_active {
            self.notify_refresh();
        }
    }

    /// Returns true while a confirmation prompt is awaiting user response.
    pub fn is_active(&self) -> bool {
        self.state
            .lock()
            .map(|g| g.active.is_some())
            .unwrap_or(false)
    }

    fn notify_refresh(&self) {
        unsafe {
            let _ = PostMessageW(
                Some(HWND(self.hwnd_raw as *mut core::ffi::c_void)),
                WM_CONFIRM_REFRESH,
                WPARAM(0),
                LPARAM(0),
            );
        }
    }
}

fn confirm_button_rects() -> (D2D_RECT_F, D2D_RECT_F) {
    let w = CONFIRM_CARD_W as f32;
    let h = CONFIRM_CARD_H as f32;
    let btn_h = 30.0_f32;
    let top = h - btn_h - 12.0;
    let approve = D2D_RECT_F {
        left: 14.0,
        top,
        right: w * 0.56,
        bottom: top + btn_h,
    };
    let cancel = D2D_RECT_F {
        left: w * 0.56 + 10.0,
        top,
        right: w - 14.0,
        bottom: top + btn_h,
    };
    (approve, cancel)
}

fn hit_test_confirm(x: f32, y: f32) -> ConfirmHover {
    let (approve, cancel) = confirm_button_rects();
    if x >= approve.left && x <= approve.right && y >= approve.top && y <= approve.bottom {
        ConfirmHover::Approve
    } else if x >= cancel.left && x <= cancel.right && y >= cancel.top && y <= cancel.bottom {
        ConfirmHover::Cancel
    } else {
        ConfirmHover::None
    }
}

fn compute_confirm_card_pos(anchor: RECT, sx: i32, sy: i32, sw: i32, sh: i32) -> (i32, i32) {
    let gap = 10;
    let cx = (anchor.left + anchor.right) / 2;
    let min_x = sx + 12;
    let max_x = (sx + sw - CONFIRM_CARD_W - 12).max(min_x);
    let min_y = sy + 12;
    let max_y = (sy + sh - CONFIRM_CARD_H - 12).max(min_y);
    // Prefer placing right beside the floating butterfly (right, then left, then below).
    let x = if anchor.right + gap + CONFIRM_CARD_W <= sx + sw - 12 {
        anchor.right + gap
    } else if anchor.left - gap - CONFIRM_CARD_W >= min_x {
        anchor.left - gap - CONFIRM_CARD_W
    } else {
        (cx - CONFIRM_CARD_W / 2).clamp(min_x, max_x)
    };
    let y = if x == anchor.right + gap || x == anchor.left - gap - CONFIRM_CARD_W {
        (anchor.top - 10).clamp(min_y, max_y)
    } else if anchor.bottom + gap + CONFIRM_CARD_H <= sy + sh - 12 {
        anchor.bottom + gap
    } else {
        (anchor.top - gap - CONFIRM_CARD_H).clamp(min_y, max_y)
    };
    (x, y)
}

unsafe extern "system" fn confirm_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        WM_CONFIRM_REFRESH => {
            let snapshot = CONFIRM_STATE
                .get()
                .and_then(|s| s.lock().ok())
                .map(|mut g| {
                    let was_visible = g.visible;
                    let now_visible = g.active.is_some();
                    g.visible = now_visible;
                    let data = g.active.as_ref().map(|a| {
                        (
                            a.anchor,
                            a.risk_label.clone(),
                            a.title.clone(),
                            a.reason.clone(),
                            a.is_critical,
                            g.hover,
                            g.theme,
                            g.lang,
                        )
                    });
                    (
                        g.screen_x,
                        g.screen_y,
                        g.screen_w,
                        g.screen_h,
                        was_visible,
                        now_visible,
                        data,
                    )
                });

            if let Some((sx, sy, sw, sh, was_visible, now_visible, data)) = snapshot {
                unsafe {
                    if !now_visible {
                        if was_visible {
                            let _ = ShowWindow(hwnd, SW_HIDE);
                        }
                    } else if let Some((
                        anchor,
                        risk_label,
                        title,
                        reason,
                        is_critical,
                        hover,
                        theme,
                        lang,
                    )) = data
                    {
                        let (x, y) = compute_confirm_card_pos(anchor, sx, sy, sw, sh);
                        render_confirm_card(
                            hwnd,
                            x,
                            y,
                            &risk_label,
                            &title,
                            &reason,
                            is_critical,
                            hover,
                            theme,
                            lang,
                        );
                        if !was_visible {
                            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
                        }
                    }
                }
            }
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            let mx = (lparam.0 & 0xFFFF) as i16 as f32;
            let my = ((lparam.0 >> 16) & 0xFFFF) as i16 as f32;
            let next_hover = hit_test_confirm(mx, my);
            let mut changed = false;
            if let Some(st) = CONFIRM_STATE.get()
                && let Ok(mut g) = st.lock()
                && g.hover != next_hover
            {
                g.hover = next_hover;
                changed = true;
            }
            unsafe {
                let mut tme = TRACKMOUSEEVENT {
                    cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                    dwFlags: TME_LEAVE,
                    hwndTrack: hwnd,
                    dwHoverTime: 0,
                };
                let _ = TrackMouseEvent(&mut tme);
            }
            if changed {
                unsafe {
                    let _ = PostMessageW(Some(hwnd), WM_CONFIRM_REFRESH, WPARAM(0), LPARAM(0));
                }
            }
            LRESULT(0)
        }
        WM_MOUSELEAVE => {
            let mut changed = false;
            if let Some(st) = CONFIRM_STATE.get()
                && let Ok(mut g) = st.lock()
                && g.hover != ConfirmHover::None
            {
                g.hover = ConfirmHover::None;
                changed = true;
            }
            if changed {
                unsafe {
                    let _ = PostMessageW(Some(hwnd), WM_CONFIRM_REFRESH, WPARAM(0), LPARAM(0));
                }
            }
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            let mx = (lparam.0 & 0xFFFF) as i16 as f32;
            let my = ((lparam.0 >> 16) & 0xFFFF) as i16 as f32;
            let hit = hit_test_confirm(mx, my);
            if matches!(hit, ConfirmHover::Approve | ConfirmHover::Cancel) {
                let approved = hit == ConfirmHover::Approve;
                let sender = CONFIRM_STATE.get().and_then(|st| {
                    st.lock()
                        .ok()
                        .and_then(|mut g| g.active.take().and_then(|mut a| a.responder.take()))
                });
                if let Some(tx) = sender {
                    let _ = tx.send(approved);
                }
                unsafe {
                    let _ = PostMessageW(Some(hwnd), WM_CONFIRM_REFRESH, WPARAM(0), LPARAM(0));
                }
            }
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

#[allow(clippy::too_many_arguments)]
unsafe fn render_confirm_card(
    hwnd: HWND,
    rx: i32,
    ry: i32,
    risk_label: &str,
    title: &str,
    reason: &str,
    is_critical: bool,
    hover: ConfirmHover,
    theme: ResolvedTheme,
    lang: Lang,
) {
    let screen_dc = unsafe { GetDC(None) };
    if screen_dc.is_invalid() {
        return;
    }
    let mem_dc = unsafe { CreateCompatibleDC(Some(screen_dc)) };
    if mem_dc.is_invalid() {
        unsafe { ReleaseDC(None, screen_dc) };
        return;
    }

    let rw = CONFIRM_CARD_W;
    let rh = CONFIRM_CARD_H;
    let bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: rw,
            biHeight: -rh,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };

    let mut bits: *mut core::ffi::c_void = std::ptr::null_mut();
    let Ok(dib) =
        (unsafe { CreateDIBSection(Some(mem_dc), &bmi, DIB_RGB_COLORS, &mut bits, None, 0) })
    else {
        unsafe {
            let _ = DeleteDC(mem_dc);
            ReleaseDC(None, screen_dc);
        }
        return;
    };
    if !bits.is_null() {
        unsafe { std::ptr::write_bytes(bits as *mut u8, 0, (rw * rh * 4) as usize) };
    }

    let prev = unsafe { SelectObject(mem_dc, dib.into()) };
    unsafe {
        paint_confirm_card_d2d(
            mem_dc,
            rw,
            rh,
            risk_label,
            title,
            reason,
            is_critical,
            hover,
            theme,
            lang,
        );
    }

    let dst_pt = POINT { x: rx, y: ry };
    let src_pt = POINT { x: 0, y: 0 };
    let sz = SIZE { cx: rw, cy: rh };
    let blend = BLENDFUNCTION {
        BlendOp: AC_SRC_OVER as u8,
        BlendFlags: 0,
        SourceConstantAlpha: 255,
        AlphaFormat: AC_SRC_ALPHA as u8,
    };

    unsafe {
        let _ = UpdateLayeredWindow(
            hwnd,
            Some(screen_dc),
            Some(&dst_pt),
            Some(&sz),
            Some(mem_dc),
            Some(&src_pt),
            Default::default(),
            Some(&blend),
            ULW_ALPHA,
        );
        SelectObject(mem_dc, prev);
        let _ = DeleteObject(dib.into());
        let _ = DeleteDC(mem_dc);
        ReleaseDC(None, screen_dc);
    }
}

#[allow(clippy::too_many_arguments)]
unsafe fn paint_confirm_card_d2d(
    hdc: windows::Win32::Graphics::Gdi::HDC,
    rw: i32,
    rh: i32,
    risk_label: &str,
    title: &str,
    reason: &str,
    is_critical: bool,
    hover: ConfirmHover,
    theme: ResolvedTheme,
    lang: Lang,
) {
    let Some(factory) = ensure_d2d_factory() else {
        return;
    };
    let props = D2D1_RENDER_TARGET_PROPERTIES {
        r#type: D2D1_RENDER_TARGET_TYPE_DEFAULT,
        pixelFormat: D2D1_PIXEL_FORMAT {
            format: DXGI_FORMAT_B8G8R8A8_UNORM,
            alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
        },
        dpiX: 96.0,
        dpiY: 96.0,
        ..Default::default()
    };
    let Ok(rt): Result<ID2D1DCRenderTarget, _> = (unsafe { factory.CreateDCRenderTarget(&props) })
    else {
        return;
    };
    let bind_rect = RECT {
        left: 0,
        top: 0,
        right: rw,
        bottom: rh,
    };
    if unsafe { rt.BindDC(hdc, &bind_rect) }.is_err() {
        return;
    }

    let dwrite = ensure_dwrite_factory();
    let make_fmt = |size: f32, bold: bool, centered: bool| {
        let dw = dwrite.as_ref()?;
        let weight = if bold {
            DWRITE_FONT_WEIGHT_BOLD
        } else {
            DWRITE_FONT_WEIGHT_SEMI_BOLD
        };
        let fmt = unsafe {
            dw.CreateTextFormat(
                w!("Segoe UI Variable"),
                None,
                weight,
                DWRITE_FONT_STYLE_NORMAL,
                DWRITE_FONT_STRETCH_NORMAL,
                size,
                w!(""),
            )
            .or_else(|_| {
                dw.CreateTextFormat(
                    w!("Microsoft YaHei UI"),
                    None,
                    weight,
                    DWRITE_FONT_STYLE_NORMAL,
                    DWRITE_FONT_STRETCH_NORMAL,
                    size,
                    w!(""),
                )
            })
        }
        .ok()?;
        unsafe {
            let _ = fmt.SetTextAlignment(if centered {
                DWRITE_TEXT_ALIGNMENT_CENTER
            } else {
                DWRITE_TEXT_ALIGNMENT_LEADING
            });
            let _ = fmt.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER);
            let _ = fmt.SetWordWrapping(DWRITE_WORD_WRAPPING_WRAP);
        }
        Some(fmt)
    };

    let title_fmt = make_fmt(13.0, true, false);
    let body_fmt = make_fmt(11.5, false, false);
    let btn_fmt = make_fmt(12.5, true, true);
    let badge_fmt = make_fmt(10.5, true, true);

    unsafe {
        rt.SetAntialiasMode(D2D1_ANTIALIAS_MODE_PER_PRIMITIVE);
        rt.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
        rt.BeginDraw();
        rt.Clear(Some(&D2D1_COLOR_F {
            r: 0.0,
            g: 0.0,
            b: 0.0,
            a: 0.0,
        }));

        let accent = if is_critical {
            D2D1_COLOR_F {
                r: 0.937,
                g: 0.267,
                b: 0.267,
                a: 0.95,
            }
        } else {
            D2D1_COLOR_F {
                r: 0.961,
                g: 0.620,
                b: 0.043,
                a: 0.95,
            }
        };

        let (card_bg_c, text_primary_c, text_muted_c, cancel_bg_c, cancel_text_c) = match theme {
            ResolvedTheme::Light => (
                D2D1_COLOR_F {
                    r: 0.985,
                    g: 0.988,
                    b: 0.996,
                    a: 0.97,
                },
                D2D1_COLOR_F {
                    r: 0.094,
                    g: 0.094,
                    b: 0.106,
                    a: 1.0,
                },
                D2D1_COLOR_F {
                    r: 0.36,
                    g: 0.40,
                    b: 0.47,
                    a: 0.96,
                },
                if hover == ConfirmHover::Cancel {
                    D2D1_COLOR_F {
                        r: 0.97,
                        g: 0.87,
                        b: 0.89,
                        a: 0.98,
                    }
                } else {
                    D2D1_COLOR_F {
                        r: 0.91,
                        g: 0.92,
                        b: 0.95,
                        a: 0.96,
                    }
                },
                D2D1_COLOR_F {
                    r: 0.15,
                    g: 0.17,
                    b: 0.21,
                    a: 1.0,
                },
            ),
            ResolvedTheme::Dark => (
                D2D1_COLOR_F {
                    r: 0.090,
                    g: 0.102,
                    b: 0.130,
                    a: 0.95,
                },
                D2D1_COLOR_F {
                    r: 0.973,
                    g: 0.980,
                    b: 0.988,
                    a: 1.0,
                },
                D2D1_COLOR_F {
                    r: 0.72,
                    g: 0.77,
                    b: 0.84,
                    a: 0.95,
                },
                if hover == ConfirmHover::Cancel {
                    D2D1_COLOR_F {
                        r: 0.34,
                        g: 0.18,
                        b: 0.22,
                        a: 0.96,
                    }
                } else {
                    D2D1_COLOR_F {
                        r: 0.20,
                        g: 0.22,
                        b: 0.27,
                        a: 0.92,
                    }
                },
                D2D1_COLOR_F {
                    r: 0.973,
                    g: 0.980,
                    b: 0.988,
                    a: 1.0,
                },
            ),
        };
        let card_bg = rt.CreateSolidColorBrush(&card_bg_c, None).ok();
        let card_border = rt.CreateSolidColorBrush(&accent, None).ok();
        let badge_bg = rt
            .CreateSolidColorBrush(
                &D2D1_COLOR_F {
                    r: accent.r,
                    g: accent.g,
                    b: accent.b,
                    a: match theme {
                        ResolvedTheme::Light => 0.14,
                        ResolvedTheme::Dark => 0.22,
                    },
                },
                None,
            )
            .ok();
        let text_primary = rt.CreateSolidColorBrush(&text_primary_c, None).ok();
        let text_muted = rt.CreateSolidColorBrush(&text_muted_c, None).ok();
        let approve_text = rt
            .CreateSolidColorBrush(
                &D2D1_COLOR_F {
                    r: 1.0,
                    g: 1.0,
                    b: 1.0,
                    a: 1.0,
                },
                None,
            )
            .ok();
        let cancel_text = rt.CreateSolidColorBrush(&cancel_text_c, None).ok();
        let approve_bg = rt
            .CreateSolidColorBrush(
                &if hover == ConfirmHover::Approve {
                    D2D1_COLOR_F {
                        r: 0.086,
                        g: 0.780,
                        b: 0.560,
                        a: 1.0,
                    }
                } else {
                    D2D1_COLOR_F {
                        r: 0.063,
                        g: 0.680,
                        b: 0.490,
                        a: 0.96,
                    }
                },
                None,
            )
            .ok();
        let cancel_bg = rt.CreateSolidColorBrush(&cancel_bg_c, None).ok();

        let card_rect = D2D1_ROUNDED_RECT {
            rect: D2D_RECT_F {
                left: 2.0,
                top: 2.0,
                right: rw as f32 - 2.0,
                bottom: rh as f32 - 2.0,
            },
            radiusX: 14.0,
            radiusY: 14.0,
        };
        if let Some(bg) = &card_bg {
            rt.FillRoundedRectangle(&card_rect, bg);
        }
        if let Some(border) = &card_border {
            rt.DrawRoundedRectangle(&card_rect, border, 1.6, None);
        }

        // Risk badge
        let badge_rect = D2D_RECT_F {
            left: 14.0,
            top: 12.0,
            right: 78.0,
            bottom: 31.0,
        };
        let badge_rr = D2D1_ROUNDED_RECT {
            rect: badge_rect,
            radiusX: 6.0,
            radiusY: 6.0,
        };
        if let Some(bg) = &badge_bg {
            rt.FillRoundedRectangle(&badge_rr, bg);
        }
        if let (Some(b), Some(tf)) = (&card_border, &badge_fmt) {
            let wide: Vec<u16> = risk_label.encode_utf16().collect();
            rt.DrawText(
                &wide,
                tf,
                &badge_rect,
                b,
                D2D1_DRAW_TEXT_OPTIONS_NONE,
                Default::default(),
            );
        }

        // Header title
        if let (Some(tb), Some(tf)) = (&text_primary, &title_fmt) {
            let rect = D2D_RECT_F {
                left: 86.0,
                top: 10.0,
                right: rw as f32 - 14.0,
                bottom: 33.0,
            };
            let wide: Vec<u16> = title.encode_utf16().collect();
            rt.DrawText(
                &wide,
                tf,
                &rect,
                tb,
                D2D1_DRAW_TEXT_OPTIONS_NONE,
                Default::default(),
            );
        }

        let copy = native_strings(lang);

        // Reason & voice hint
        if let (Some(tb), Some(tf)) = (&text_muted, &body_fmt) {
            let clipped_reason: String = if reason.chars().count() > 52 {
                let mut s: String = reason.chars().take(51).collect();
                s.push('…');
                s
            } else {
                reason.to_string()
            };
            let body = format!("{clipped_reason}\n{}", copy.confirm_hint);
            let rect = D2D_RECT_F {
                left: 14.0,
                top: 36.0,
                right: rw as f32 - 14.0,
                bottom: 80.0,
            };
            let wide: Vec<u16> = body.encode_utf16().collect();
            rt.DrawText(
                &wide,
                tf,
                &rect,
                tb,
                D2D1_DRAW_TEXT_OPTIONS_NONE,
                Default::default(),
            );
        }

        // Approve & Cancel pill buttons
        let (approve_rect, cancel_rect) = confirm_button_rects();
        if let (Some(bg), Some(tb), Some(tf)) = (&approve_bg, &approve_text, &btn_fmt) {
            let rr = D2D1_ROUNDED_RECT {
                rect: approve_rect,
                radiusX: 8.0,
                radiusY: 8.0,
            };
            rt.FillRoundedRectangle(&rr, bg);
            let wide: Vec<u16> = copy.confirm_approve.encode_utf16().collect();
            rt.DrawText(
                &wide,
                tf,
                &approve_rect,
                tb,
                D2D1_DRAW_TEXT_OPTIONS_NONE,
                Default::default(),
            );
        }
        if let (Some(bg), Some(tb), Some(tf)) = (&cancel_bg, &cancel_text, &btn_fmt) {
            let rr = D2D1_ROUNDED_RECT {
                rect: cancel_rect,
                radiusX: 8.0,
                radiusY: 8.0,
            };
            rt.FillRoundedRectangle(&rr, bg);
            let wide: Vec<u16> = copy.confirm_cancel.encode_utf16().collect();
            rt.DrawText(
                &wide,
                tf,
                &cancel_rect,
                tb,
                D2D1_DRAW_TEXT_OPTIONS_NONE,
                Default::default(),
            );
        }

        let _ = rt.EndDraw(None, None);
    }
}
