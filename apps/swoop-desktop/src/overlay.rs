//! Per-pixel alpha anti-aliased click-through annotation overlay (`UpdateLayeredWindow` + Direct2D + DirectWrite).
//!
//! Eliminates chroma-key fringing completely: draws soft butterfly cyan/teal concentric rings,
//! rounded translucent graphite callout pills, and crisp DirectWrite text while remaining
//! click-through (`WS_EX_TRANSPARENT`) and excluded from screen capture (`WDA_EXCLUDEFROMCAPTURE`).

#![cfg(target_os = "windows")]
#![allow(unsafe_code)]

use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use swoop_vision::NormalizedPoint;
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM};
use windows::Win32::Graphics::Direct2D::Common::{
    D2D_RECT_F, D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_COLOR_F, D2D1_PIXEL_FORMAT,
};
use windows::Win32::Graphics::Direct2D::{
    D2D1_DRAW_TEXT_OPTIONS_NONE, D2D1_ELLIPSE, D2D1_FACTORY_TYPE_SINGLE_THREADED,
    D2D1_RENDER_TARGET_PROPERTIES, D2D1_RENDER_TARGET_TYPE_DEFAULT, D2D1_ROUNDED_RECT,
    D2D1CreateFactory, ID2D1DCRenderTarget, ID2D1Factory,
};
use windows::Win32::Graphics::DirectWrite::{
    DWRITE_FACTORY_TYPE_SHARED, DWRITE_FONT_STRETCH_NORMAL, DWRITE_FONT_STYLE_NORMAL,
    DWRITE_FONT_WEIGHT_SEMI_BOLD, DWRITE_PARAGRAPH_ALIGNMENT_CENTER, DWRITE_TEXT_ALIGNMENT_CENTER,
    DWriteCreateFactory, IDWriteFactory,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Gdi::{
    AC_SRC_ALPHA, AC_SRC_OVER, BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BLENDFUNCTION,
    CreateCompatibleDC, CreateDIBSection, DIB_RGB_COLORS, DeleteDC, DeleteObject, GetDC, ReleaseDC,
    SelectObject,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, GetSystemMetrics, PostMessageW, RegisterClassExW, SM_CXSCREEN,
    SM_CYSCREEN, SW_HIDE, SW_SHOWNOACTIVATE, SetTimer, SetWindowDisplayAffinity, ShowWindow,
    ULW_ALPHA, UpdateLayeredWindow, WDA_EXCLUDEFROMCAPTURE, WM_APP, WM_TIMER, WNDCLASSEXW,
    WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};
use windows::core::w;

const WM_OVERLAY_REFRESH: u32 = WM_APP + 20;
const TIMER_EXPIRE_ID: usize = 77;

#[derive(Debug, Clone)]
struct ActiveMark {
    point: NormalizedPoint,
    label: Option<String>,
    expires_at: Instant,
}

#[derive(Debug, Clone)]
struct ActiveToast {
    text: String,
    is_error: bool,
    expires_at: Instant,
}

#[derive(Default)]
struct OverlayState {
    marks: Vec<ActiveMark>,
    toast: Option<ActiveToast>,
    screen_w: i32,
    screen_h: i32,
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
                    marks: Vec::new(),
                    toast: None,
                    screen_w,
                    screen_h,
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
                screen_w,
                screen_h,
                None,
                None,
                Some(hinstance),
                None,
            )
            .ok()?;

            let _ = SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE);
            let _ = SetTimer(Some(hwnd), TIMER_EXPIRE_ID, 250, None);

            Some(Self {
                hwnd_raw: hwnd.0 as isize,
                state,
            })
        }
    }

    /// Display a luminous target ring & optional rounded callout pill at `point`.
    pub fn show_mark(&self, point: NormalizedPoint, label: Option<String>, duration_ms: u64) {
        if let Ok(mut guard) = self.state.lock() {
            guard.marks.push(ActiveMark {
                point,
                label,
                expires_at: Instant::now() + Duration::from_millis(duration_ms.clamp(400, 30_000)),
            });
            if guard.marks.len() > 8 {
                let excess = guard.marks.len() - 8;
                guard.marks.drain(0..excess);
            }
        }
        self.notify_refresh();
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
                expires_at: Instant::now() + Duration::from_millis(duration_ms.clamp(800, 15_000)),
            });
        }
        self.notify_refresh();
    }

    /// Clear all active on-screen annotations immediately.
    pub fn clear(&self) {
        if let Ok(mut guard) = self.state.lock() {
            guard.marks.clear();
            guard.toast = None;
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
                .map(|mut guard| {
                    let now = Instant::now();
                    guard.marks.retain(|m| m.expires_at > now);
                    if guard.toast.as_ref().is_some_and(|t| t.expires_at <= now) {
                        guard.toast = None;
                    }
                    (
                        guard.screen_w,
                        guard.screen_h,
                        guard.marks.clone(),
                        guard.toast.clone(),
                    )
                });

            if let Some((sw, sh, marks, toast)) = snapshot {
                unsafe {
                    if marks.is_empty() && toast.is_none() {
                        let _ = ShowWindow(hwnd, SW_HIDE);
                    } else {
                        render_overlay_layered(hwnd, sw, sh, &marks, toast.as_ref());
                        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
                    }
                }
            }
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

unsafe fn render_overlay_layered(
    hwnd: HWND,
    sw: i32,
    sh: i32,
    marks: &[ActiveMark],
    toast: Option<&ActiveToast>,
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
            biWidth: sw,
            biHeight: -sh,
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
        let len = (sw.max(0) as usize) * (sh.max(0) as usize) * 4;
        unsafe { std::ptr::write_bytes(bits as *mut u8, 0, len) };
    }

    let prev = unsafe { SelectObject(mem_dc, dib.into()) };

    // Paint with Direct2D + DirectWrite onto the premultiplied-alpha DIB DC.
    unsafe { paint_marks_d2d(mem_dc, sw, sh, marks, toast) };

    let dst_pt = POINT { x: 0, y: 0 };
    let src_pt = POINT { x: 0, y: 0 };
    let sz = SIZE { cx: sw, cy: sh };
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

unsafe fn paint_marks_d2d(
    hdc: windows::Win32::Graphics::Gdi::HDC,
    sw: i32,
    sh: i32,
    marks: &[ActiveMark],
    toast: Option<&ActiveToast>,
) {
    let Ok(factory): Result<ID2D1Factory, _> =
        (unsafe { D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None) })
    else {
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
        right: sw,
        bottom: sh,
    };
    if unsafe { rt.BindDC(hdc, &bind_rect) }.is_err() {
        return;
    }

    let dwrite: Option<IDWriteFactory> =
        unsafe { DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED) }.ok();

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

    unsafe {
        rt.BeginDraw();
        rt.Clear(Some(&D2D1_COLOR_F {
            r: 0.0,
            g: 0.0,
            b: 0.0,
            a: 0.0,
        }));

        let halo_brush = rt
            .CreateSolidColorBrush(
                &D2D1_COLOR_F {
                    r: 0.055,
                    g: 0.647,
                    b: 0.914,
                    a: 0.18,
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
                    a: 0.95,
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
                    a: 0.98,
                },
                None,
            )
            .ok();
        let pill_bg = rt
            .CreateSolidColorBrush(
                &D2D1_COLOR_F {
                    r: 0.094,
                    g: 0.106,
                    b: 0.133,
                    a: 0.90,
                },
                None,
            )
            .ok();
        let pill_border = rt
            .CreateSolidColorBrush(
                &D2D1_COLOR_F {
                    r: 0.220,
                    g: 0.741,
                    b: 0.973,
                    a: 0.55,
                },
                None,
            )
            .ok();
        let text_brush = rt
            .CreateSolidColorBrush(
                &D2D1_COLOR_F {
                    r: 0.973,
                    g: 0.980,
                    b: 0.988,
                    a: 1.0,
                },
                None,
            )
            .ok();

        for mark in marks {
            let cx = mark.point.x.clamp(0.0, 1.0) * (sw - 1) as f32;
            let cy = mark.point.y.clamp(0.0, 1.0) * (sh - 1) as f32;
            let make_ellipse = |r: f32| {
                let mut e = D2D1_ELLIPSE {
                    radiusX: r,
                    radiusY: r,
                    ..Default::default()
                };
                e.point.x = cx;
                e.point.y = cy;
                e
            };

            if let Some(b) = &halo_brush {
                rt.FillEllipse(&make_ellipse(28.0), b);
            }
            if let Some(b) = &ring_brush {
                rt.DrawEllipse(&make_ellipse(20.0), b, 2.4, None);
            }
            if let Some(b) = &core_brush {
                rt.FillEllipse(&make_ellipse(4.5), b);
            }

            if let (Some(label), Some(bg), Some(border), Some(tb), Some(tf)) = (
                &mark.label,
                &pill_bg,
                &pill_border,
                &text_brush,
                &text_format,
            ) {
                let est_w = (label.chars().count() as f32 * 11.5 + 32.0).clamp(112.0, 380.0);
                let pill_h = 32.0_f32;
                let left = (cx + 28.0).min(sw as f32 - est_w - 14.0).max(14.0);
                let top = (cy - pill_h / 2.0).clamp(14.0, sh as f32 - pill_h - 14.0);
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
                rt.DrawRoundedRectangle(&rounded, border, 1.2, None);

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

        // Top-center sleek floating status/result toast pill
        if let (Some(t), Some(bg), Some(border), Some(tb), Some(tf)) =
            (toast, &pill_bg, &pill_border, &text_brush, &text_format)
        {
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
            let left = ((sw as f32) - est_w) * 0.5;
            let top = 26.0_f32;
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
                let mut dot = D2D1_ELLIPSE {
                    radiusX: 4.5,
                    radiusY: 4.5,
                    ..Default::default()
                };
                dot.point.x = left + 20.0;
                dot.point.y = top + pill_h * 0.5;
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

        let _ = rt.EndDraw(None, None);
    }
}
