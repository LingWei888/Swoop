//! Raycast / Spotlight / ChatGPT Desktop-style floating Command Palette powered by WebView2.
//! Features: butterfly brand mark, active model pill, Live / Teach quick toggle,
//! Control Center shortcut, SQLite draft persistence on blur/Esc, Up/Down history recall,
//! mid-turn live steering, `WDA_EXCLUDEFROMCAPTURE` screenshot stealth, and live i18n/theme sync.

#![cfg(target_os = "windows")]
#![allow(unsafe_code)]

use crate::i18n::{native_strings, resolve_language};
use crate::theme::{ResolvedTheme, apply_window_dwm_theme, resolve_theme, scale_dip};
use crate::win_ui;
use serde::{Deserialize, Serialize};
use std::cell::RefCell;
use std::sync::Arc;
use swoop_models::chatgpt_oauth_status;
use swoop_storage::{
    DraftStore, InputDraft, SqliteStore, SwoopConfig, default_data_dir, default_secret_vault,
    resolve_secret,
};
use tracing::{debug, warn};
use webview2_com::Microsoft::Web::WebView2::Win32::{
    COREWEBVIEW2_COLOR, CreateCoreWebView2EnvironmentWithOptions, ICoreWebView2Controller,
    ICoreWebView2Controller2,
};
use webview2_com::{
    CreateCoreWebView2ControllerCompletedHandler, CreateCoreWebView2EnvironmentCompletedHandler,
    WebMessageReceivedEventHandler, take_pwstr,
};
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, GetClientRect, GetSystemMetrics, GetWindowRect, IDC_ARROW,
    IsWindowVisible, LoadCursorW, PostMessageW, RegisterClassExW, SM_CXVIRTUALSCREEN,
    SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, SW_HIDE, SW_SHOW, SWP_SHOWWINDOW,
    SetForegroundWindow, SetWindowDisplayAffinity, SetWindowPos, SetWindowTextW, ShowWindow,
    WA_INACTIVE, WDA_EXCLUDEFROMCAPTURE, WM_ACTIVATE, WM_APP, WM_DESTROY, WM_SIZE, WNDCLASSEXW,
    WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
};
use windows::core::{PCWSTR, w};
use windows62::Win32::Foundation::{HWND as HWND62, RECT as RECT62};
use windows62::core::{Interface as Interface62, PCWSTR as PCWSTR62, PWSTR as PWSTR62};

const PALETTE_W_DIP: i32 = 600;
const PALETTE_H_DIP: i32 = 104;
const WM_CMD_VOICE_STATE: u32 = WM_APP + 61;

fn palette_pixel_size() -> (i32, i32) {
    let vw = unsafe { GetSystemMetrics(SM_CXVIRTUALSCREEN) }.max(800);
    let w = scale_dip(PALETTE_W_DIP).min(vw - 32).max(440);
    let h = scale_dip(PALETTE_H_DIP).max(96);
    (w, h)
}

struct CommandBoxState {
    hwnd: HWND,
    store: Arc<SqliteStore>,
    ctrl: Option<ICoreWebView2Controller>,
    ready: bool,
}

thread_local! {
    static CMD_BOX: RefCell<Option<CommandBoxState>> = const { RefCell::new(None) };
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum CommandUiEvent {
    Ready,
    SaveDraft { text: String, cursor_pos: usize },
    Submit { text: String },
    ToggleVoice,
    Hide,
    ToggleTeachMode,
    OpenControlCenter,
}

#[derive(Debug, Serialize)]
struct PalettePayload {
    #[serde(rename = "type")]
    kind: &'static str,
    lang: &'static str,
    theme: &'static str,
    active_provider: String,
    active_model: String,
    key_ready: bool,
    teach_mode: bool,
    draft_text: String,
    cursor_pos: usize,
    history: Vec<String>,
    focus: bool,
}

/// Pre-create the hidden Command Palette window & mount WebView2 so opening feels instant.
pub fn init_command_box(hinstance: HINSTANCE, _ball_hwnd: HWND, store: Arc<SqliteStore>) {
    let cfg =
        SwoopConfig::load_or_default(default_data_dir().join("config.toml")).unwrap_or_default();
    let lang = resolve_language(&cfg.language);
    let theme = resolve_theme(&cfg.theme);

    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let wc = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(cmd_wnd_proc),
            hInstance: hinstance,
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            lpszClassName: w!("SwoopCommandPalette"),
            ..Default::default()
        };
        let _ = RegisterClassExW(&wc);

        let title_w: Vec<u16> = native_strings(lang)
            .command_box_title
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();

        let (pw, ph) = palette_pixel_size();
        let Ok(hwnd) = CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
            w!("SwoopCommandPalette"),
            PCWSTR(title_w.as_ptr()),
            WS_POPUP,
            0,
            0,
            pw,
            ph,
            None,
            None,
            Some(hinstance),
            None,
        ) else {
            warn!("failed to create Command Palette host window");
            return;
        };

        let _ = SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE);
        apply_window_dwm_theme(hwnd, theme, true);

        CMD_BOX.with(|c| {
            *c.borrow_mut() = Some(CommandBoxState {
                hwnd,
                store,
                ctrl: None,
                ready: false,
            });
        });

        mount_webview(hwnd, theme);
    }
}

/// Toggle visibility of the floating Command Palette anchored neatly beside the floating ball.
pub fn toggle_command_box(ball_hwnd: HWND) {
    let hwnd = CMD_BOX.with(|c| c.borrow().as_ref().map(|s| s.hwnd));
    let Some(hwnd) = hwnd else {
        return;
    };

    unsafe {
        if IsWindowVisible(hwnd).as_bool() {
            let _ = ShowWindow(hwnd, SW_HIDE);
            return;
        }

        let mut ball_rc = RECT::default();
        let _ = GetWindowRect(ball_hwnd, &mut ball_rc);

        let vx = GetSystemMetrics(SM_XVIRTUALSCREEN);
        let vy = GetSystemMetrics(SM_YVIRTUALSCREEN);
        let vw = GetSystemMetrics(SM_CXVIRTUALSCREEN).max(800);
        let vh = GetSystemMetrics(SM_CYVIRTUALSCREEN).max(600);

        let (pw, ph) = palette_pixel_size();
        let ball_center_x = (ball_rc.left + ball_rc.right) / 2;
        let desired_x = ball_center_x - pw / 2;
        let max_x = (vx + vw - pw - 16).max(vx + 16);
        let x = desired_x.clamp(vx + 16, max_x);

        let below_y = ball_rc.bottom + 10;
        let above_y = ball_rc.top - ph - 10;
        let y = if below_y + ph + 16 <= vy + vh {
            below_y
        } else {
            above_y.max(vy + 16)
        };

        let _ = SetWindowPos(
            hwnd,
            Some(windows::Win32::UI::WindowsAndMessaging::HWND_TOPMOST),
            x,
            y,
            pw,
            ph,
            SWP_SHOWWINDOW,
        );
        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = SetForegroundWindow(hwnd);
    }

    push_state_to_webview(true);
}

/// Synchronize language, theme, active model, and safety mode pills into the Command Palette.
pub fn sync_state() {
    let cfg =
        SwoopConfig::load_or_default(default_data_dir().join("config.toml")).unwrap_or_default();
    let lang = resolve_language(&cfg.language);
    let theme = resolve_theme(&cfg.theme);

    CMD_BOX.with(|c| {
        if let Some(state) = c.borrow().as_ref() {
            apply_window_dwm_theme(state.hwnd, theme, true);
            let title_w: Vec<u16> = native_strings(lang)
                .command_box_title
                .encode_utf16()
                .chain(std::iter::once(0))
                .collect();
            unsafe {
                let _ = SetWindowTextW(state.hwnd, PCWSTR(title_w.as_ptr()));
            }
            if let Some(ctrl) = state.ctrl.as_ref() {
                set_webview_bg_color(ctrl, theme);
            }
        }
    });

    push_state_to_webview(false);
}

fn set_webview_bg_color(ctrl: &ICoreWebView2Controller, theme: ResolvedTheme) {
    if let Ok(ctrl2) = ctrl.cast::<ICoreWebView2Controller2>() {
        let color = match theme {
            ResolvedTheme::Light => COREWEBVIEW2_COLOR {
                A: 255,
                R: 255,
                G: 255,
                B: 255,
            },
            ResolvedTheme::Dark => COREWEBVIEW2_COLOR {
                A: 255,
                R: 0x1C,
                G: 0x1C,
                B: 0x1E,
            },
        };
        unsafe {
            let _ = ctrl2.SetDefaultBackgroundColor(color);
        }
    }
}

unsafe fn mount_webview(hwnd: HWND, initial_theme: ResolvedTheme) {
    let hwnd62 = HWND62(hwnd.0);
    let data_dir = default_data_dir().join("webview2");
    let _ = std::fs::create_dir_all(&data_dir);
    let mut wide_dir: Vec<u16> = data_dir
        .to_string_lossy()
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();

    let env_handler =
        CreateCoreWebView2EnvironmentCompletedHandler::create(Box::new(move |res, env| {
            if let Err(err) = res {
                warn!(error = ?err, "Command Palette WebView2 environment failed");
                return Ok(());
            }
            let Some(env) = env else {
                return Ok(());
            };
            let ctrl_handler =
                CreateCoreWebView2ControllerCompletedHandler::create(Box::new(move |res, ctrl| {
                    if let Err(err) = res {
                        warn!(error = ?err, "Command Palette WebView2 controller failed");
                        return Ok(());
                    }
                    let Some(ctrl) = ctrl else {
                        return Ok(());
                    };
                    unsafe {
                        set_webview_bg_color(&ctrl, initial_theme);
                        let mut rc = RECT::default();
                        let _ = GetClientRect(hwnd, &mut rc);
                        let _ = ctrl.SetBounds(RECT62 {
                            left: rc.left,
                            top: rc.top,
                            right: rc.right,
                            bottom: rc.bottom,
                        });
                        let _ = ctrl.SetIsVisible(true);

                        if let Ok(wv) = ctrl.CoreWebView2() {
                            if let Ok(settings) = wv.Settings() {
                                let _ = settings.SetAreDefaultContextMenusEnabled(false);
                                let _ = settings.SetAreDevToolsEnabled(false);
                                let _ = settings.SetIsStatusBarEnabled(false);
                                let _ = settings.SetIsZoomControlEnabled(false);
                            }

                            let mut token = 0i64;
                            let msg_handler = WebMessageReceivedEventHandler::create(Box::new(
                                move |_sender, args| {
                                    if let Some(args) = args {
                                        let mut raw = PWSTR62::null();
                                        if args.TryGetWebMessageAsString(&mut raw).is_ok() {
                                            let json_str = take_pwstr(raw);
                                            handle_command_event(hwnd, &json_str);
                                        }
                                    }
                                    Ok(())
                                },
                            ));
                            let _ = wv.add_WebMessageReceived(&msg_handler, &mut token);

                            let html = command_palette_html();
                            let wide_html: Vec<u16> =
                                html.encode_utf16().chain(std::iter::once(0)).collect();
                            let _ = wv.NavigateToString(PCWSTR62(wide_html.as_ptr()));
                        }
                    }

                    CMD_BOX.with(|c| {
                        if let Some(state) = c.borrow_mut().as_mut() {
                            state.ctrl = Some(ctrl);
                        }
                    });
                    debug!("Swoop Command Palette WebView2 ready");
                    Ok(())
                }));
            unsafe {
                let _ = env.CreateCoreWebView2Controller(hwnd62, &ctrl_handler);
            }
            Ok(())
        }));

    let _ = unsafe {
        CreateCoreWebView2EnvironmentWithOptions(
            PCWSTR62::null(),
            PCWSTR62(wide_dir.as_mut_ptr()),
            None,
            &env_handler,
        )
    };
}

fn handle_command_event(hwnd: HWND, raw_json: &str) {
    let Ok(ev) = serde_json::from_str::<CommandUiEvent>(raw_json) else {
        return;
    };

    match ev {
        CommandUiEvent::Ready => {
            CMD_BOX.with(|c| {
                if let Some(s) = c.borrow_mut().as_mut() {
                    s.ready = true;
                }
            });
            let visible = unsafe { IsWindowVisible(hwnd).as_bool() };
            push_state_to_webview(visible);
        }
        CommandUiEvent::SaveDraft { text, cursor_pos } => {
            CMD_BOX.with(|c| {
                if let Some(s) = c.borrow().as_ref() {
                    if text.is_empty() {
                        let _ = s.store.clear_draft();
                    } else {
                        let _ = s.store.save_draft(InputDraft::new(text, cursor_pos));
                    }
                }
            });
        }
        CommandUiEvent::Submit { text } => {
            win_ui::stop_palette_voice_recording();
            CMD_BOX.with(|c| {
                if let Some(s) = c.borrow().as_ref() {
                    let _ = s.store.clear_draft();
                }
            });
            unsafe {
                let _ = ShowWindow(hwnd, SW_HIDE);
            }
            win_ui::submit_instruction_from_ui(&text);
        }
        CommandUiEvent::ToggleVoice => {
            let active = win_ui::toggle_palette_voice_recording();
            post_voice_state_to_webview(active);
            if !active {
                unsafe {
                    let _ = ShowWindow(hwnd, SW_HIDE);
                }
            }
        }
        CommandUiEvent::Hide => {
            win_ui::stop_palette_voice_recording();
            unsafe {
                let _ = ShowWindow(hwnd, SW_HIDE);
            }
        }
        CommandUiEvent::ToggleTeachMode => {
            win_ui::toggle_teach_mode_from_ui();
        }
        CommandUiEvent::OpenControlCenter => {
            unsafe {
                let _ = ShowWindow(hwnd, SW_HIDE);
            }
            win_ui::open_control_center_from_ui();
        }
    }
}

pub fn notify_voice_state(recording: bool) {
    let hwnd = CMD_BOX.with(|c| c.borrow().as_ref().map(|s| s.hwnd));
    if let Some(hwnd) = hwnd {
        unsafe {
            let _ = PostMessageW(
                Some(hwnd),
                WM_CMD_VOICE_STATE,
                WPARAM(usize::from(recording)),
                LPARAM(0),
            );
        }
    }
}

fn post_voice_state_to_webview(recording: bool) {
    CMD_BOX.with(|c| {
        let guard = c.borrow();
        let Some(state) = guard.as_ref() else {
            return;
        };
        let payload = serde_json::json!({
            "type": "voice_state",
            "recording": recording
        });
        if let Some(ctrl) = state.ctrl.as_ref()
            && let Ok(wv) = unsafe { ctrl.CoreWebView2() }
            && let Ok(json) = serde_json::to_string(&payload)
        {
            let wide: Vec<u16> = json.encode_utf16().chain(std::iter::once(0)).collect();
            unsafe {
                let _ = wv.PostWebMessageAsJson(PCWSTR62(wide.as_ptr()));
            }
        }
    });
}

fn push_state_to_webview(focus: bool) {
    let data_dir = default_data_dir();
    let cfg = SwoopConfig::load_or_default(data_dir.join("config.toml")).unwrap_or_default();
    let vault = default_secret_vault(&data_dir);
    let lang = resolve_language(&cfg.language);
    let theme = resolve_theme(&cfg.theme);

    let (active_provider, active_model, key_ready) = if let Some(entry) = cfg.find_provider(None) {
        let ready = if entry.protocol.eq_ignore_ascii_case("chatgpt_oauth") {
            chatgpt_oauth_status(vault.as_ref(), &entry.key_name).logged_in
        } else {
            entry.protocol.eq_ignore_ascii_case("ollama")
                || resolve_secret(vault.as_ref(), &entry.key_name).is_some()
        };
        (entry.name.clone(), entry.model_id.clone(), ready)
    } else {
        (cfg.active_provider.clone(), String::new(), false)
    };

    CMD_BOX.with(|c| {
        let guard = c.borrow();
        let Some(state) = guard.as_ref() else {
            return;
        };
        let (draft_text, cursor_pos) = state
            .store
            .load_draft()
            .ok()
            .flatten()
            .map(|d| (d.text, d.cursor_pos))
            .unwrap_or_default();
        let history = state.store.recent_commands(30).unwrap_or_default();

        let payload = PalettePayload {
            kind: "palette_sync",
            lang: lang.code(),
            theme: theme.as_str(),
            active_provider,
            active_model,
            key_ready,
            teach_mode: cfg.default_teach_mode,
            draft_text,
            cursor_pos,
            history,
            focus,
        };

        if let Some(ctrl) = state.ctrl.as_ref()
            && let Ok(wv) = unsafe { ctrl.CoreWebView2() }
            && let Ok(json) = serde_json::to_string(&payload)
        {
            let wide: Vec<u16> = json.encode_utf16().chain(std::iter::once(0)).collect();
            unsafe {
                if focus {
                    let _ = ctrl.MoveFocus(
                        webview2_com::Microsoft::Web::WebView2::Win32::COREWEBVIEW2_MOVE_FOCUS_REASON_PROGRAMMATIC,
                    );
                }
                let _ = wv.PostWebMessageAsJson(PCWSTR62(wide.as_ptr()));
            }
        }
    });
}

unsafe extern "system" fn cmd_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_SIZE => {
            CMD_BOX.with(|c| {
                if let Some(state) = c.borrow().as_ref()
                    && let Some(ctrl) = state.ctrl.as_ref()
                {
                    unsafe {
                        let mut rc = RECT::default();
                        let _ = GetClientRect(hwnd, &mut rc);
                        let _ = ctrl.SetBounds(RECT62 {
                            left: rc.left,
                            top: rc.top,
                            right: rc.right,
                            bottom: rc.bottom,
                        });
                    }
                }
            });
            LRESULT(0)
        }
        WM_ACTIVATE => {
            let active_state = (wparam.0 & 0xFFFF) as u32;
            if active_state == WA_INACTIVE {
                win_ui::stop_palette_voice_recording();
                unsafe {
                    let _ = ShowWindow(hwnd, SW_HIDE);
                }
            }
            LRESULT(0)
        }
        WM_CMD_VOICE_STATE => {
            post_voice_state_to_webview(wparam.0 != 0);
            LRESULT(0)
        }
        WM_DESTROY => {
            CMD_BOX.with(|c| *c.borrow_mut() = None);
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

fn command_palette_html() -> &'static str {
    r##"<!doctype html>
<html lang="zh-CN" data-theme="light">
<head>
<meta charset="utf-8" />
<style>
  :root {
    --bg: #FFFFFF;
    --border: rgba(0, 0, 0, 0.09);
    --text: #18181B;
    --muted: #71717A;
    --placeholder: #A1A1AA;
    --hover-bg: rgba(0, 0, 0, 0.05);
    --pill-on-bg: rgba(0, 0, 0, 0.07);
    --pill-on-text: #18181B;
    --cta-bg: #18181B;
    --cta-text: #FFFFFF;
    --ok: #22C55E;
    --warn: #F59E0B;
  }
  [data-theme="dark"] {
    --bg: #1C1C1E;
    --border: rgba(255, 255, 255, 0.09);
    --text: #F4F4F5;
    --muted: #71717A;
    --placeholder: #52525B;
    --hover-bg: rgba(255, 255, 255, 0.06);
    --pill-on-bg: rgba(255, 255, 255, 0.09);
    --pill-on-text: #F4F4F5;
    --cta-bg: #F4F4F5;
    --cta-text: #141414;
    --ok: #22C55E;
    --warn: #F59E0B;
  }
  * { box-sizing: border-box; }
  html, body {
    margin: 0; padding: 0; width: 100%; height: 100%; overflow: hidden;
    background: var(--bg); color: var(--text);
    font-family: 'Segoe UI Variable', 'Microsoft YaHei UI', 'Inter', system-ui, sans-serif;
    user-select: none;
    -webkit-font-smoothing: antialiased;
  }
  .shell {
    display: flex; flex-direction: column; width: 100%; height: 100%;
    background: var(--bg);
    border: 1px solid var(--border);
    border-radius: 8px;
  }
  .input-row {
    flex: 1; display: flex; align-items: center; gap: 11px;
    padding: 0 14px 0 15px;
    min-height: 0;
  }
  .logo {
    width: 22px; height: 22px; flex-shrink: 0;
    display: inline-flex; align-items: center; justify-content: center;
  }
  .logo svg { width: 100%; height: 100%; display: block; }
  #cmd {
    flex: 1; border: none; outline: none; background: transparent;
    color: var(--text); font-size: 14.5px; font-weight: 450;
    font-family: inherit; letter-spacing: -0.005em;
  }
  #cmd::placeholder { color: var(--placeholder); }
  .send-btn {
    width: 28px; height: 28px; border: none; border-radius: 99px;
    background: var(--cta-bg); color: var(--cta-text);
    cursor: pointer; flex-shrink: 0;
    display: inline-flex; align-items: center; justify-content: center;
    transition: opacity .15s ease, transform .1s ease;
  }
  .send-btn:hover:not(:disabled) { opacity: 0.88; }
  .send-btn:active:not(:disabled) { transform: scale(0.95); }
  .send-btn:disabled { opacity: 0.25; cursor: default; }
  .mic-btn {
    width: 28px; height: 28px; border: 1px solid var(--border); border-radius: 99px;
    background: transparent; color: var(--muted);
    cursor: pointer; flex-shrink: 0;
    display: inline-flex; align-items: center; justify-content: center;
    transition: background .15s ease, color .15s ease, border-color .15s ease;
  }
  .mic-btn:hover { background: var(--hover-bg); color: var(--text); }
  .mic-btn.recording {
    background: rgba(239, 68, 68, 0.14);
    border-color: rgba(239, 68, 68, 0.45);
    color: #ef4444;
    animation: micPulse 1.2s ease-in-out infinite;
  }
  @keyframes micPulse {
    0%, 100% { transform: scale(1); }
    50% { transform: scale(1.06); }
  }
  .status-bar {
    height: 34px; padding: 0 12px 0 15px;
    background: transparent;
    border-top: 1px solid var(--border);
    display: flex; align-items: center; justify-content: space-between;
    gap: 8px; font-size: 11px; color: var(--muted);
    flex-shrink: 0;
  }
  .left-meta {
    display: flex; align-items: center; gap: 7px; min-width: 0;
  }
  .dot {
    width: 6px; height: 6px; border-radius: 99px; flex-shrink: 0;
    background: var(--ok);
  }
  .dot.warn { background: var(--warn); }
  .model-name {
    font-family: 'Cascadia Mono', Consolas, monospace;
    font-size: 11px; color: var(--muted);
    white-space: nowrap; overflow: hidden; text-overflow: ellipsis;
    max-width: 240px;
  }
  .controls {
    display: flex; align-items: center; gap: 4px; flex-shrink: 0;
  }
  .pill {
    border: none; border-radius: 6px;
    background: transparent; color: var(--muted);
    height: 22px; padding: 0 8px; font-size: 11px; font-weight: 500;
    cursor: pointer; font-family: inherit;
    display: inline-flex; align-items: center; gap: 5px;
    transition: background .14s ease, color .14s ease;
  }
  .pill:hover { background: var(--hover-bg); color: var(--text); }
  .pill.on {
    background: var(--pill-on-bg);
    color: var(--pill-on-text);
  }
  .pill-dot {
    width: 5px; height: 5px; border-radius: 99px;
    background: var(--ok); display: none;
  }
  .pill.on .pill-dot { display: inline-block; }
  .pill.teach { color: #0ea5e9; }
  .pill.teach .pill-dot { background: #0ea5e9; display: inline-block; }
  .icon-btn {
    border: none; border-radius: 6px; width: 22px; height: 22px; padding: 0;
    background: transparent; color: var(--muted); cursor: pointer;
    display: inline-flex; align-items: center; justify-content: center;
    transition: background .14s ease, color .14s ease;
  }
  .icon-btn:hover { background: var(--hover-bg); color: var(--text); }
  .esc-hint {
    font-family: 'Cascadia Mono', Consolas, monospace;
    font-size: 10px; color: var(--muted); opacity: 0.65;
    padding-left: 3px;
  }
</style>
</head>
<body>
<div class="shell">
  <div class="input-row">
    <span class="logo" aria-hidden="true">
      <svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 128 128" fill="none">
        <defs>
          <linearGradient id="cb-f1" x1="14" y1="18" x2="54" y2="76" gradientUnits="userSpaceOnUse"><stop offset="0%" stop-color="#2EF5C6"/><stop offset="100%" stop-color="#0EA5E9"/></linearGradient>
          <linearGradient id="cb-f2" x1="22" y1="42" x2="56" y2="84" gradientUnits="userSpaceOnUse"><stop offset="0%" stop-color="#0284C7"/><stop offset="100%" stop-color="#1E3A8A"/></linearGradient>
          <linearGradient id="cb-r1" x1="114" y1="16" x2="66" y2="58" gradientUnits="userSpaceOnUse"><stop offset="0%" stop-color="#5EFFD5"/><stop offset="100%" stop-color="#06D6E8"/></linearGradient>
          <linearGradient id="cb-r2" x1="108" y1="36" x2="60" y2="82" gradientUnits="userSpaceOnUse"><stop offset="0%" stop-color="#08B6F0"/><stop offset="100%" stop-color="#2563EB"/></linearGradient>
          <linearGradient id="cb-r3" x1="94" y1="60" x2="58" y2="84" gradientUnits="userSpaceOnUse"><stop offset="0%" stop-color="#1D4ED8"/><stop offset="100%" stop-color="#172554"/></linearGradient>
          <linearGradient id="cb-h1" x1="106" y1="84" x2="64" y2="104" gradientUnits="userSpaceOnUse"><stop offset="0%" stop-color="#2DD4BF"/><stop offset="100%" stop-color="#0EA5E9"/></linearGradient>
          <linearGradient id="cb-h2" x1="96" y1="94" x2="58" y2="114" gradientUnits="userSpaceOnUse"><stop offset="0%" stop-color="#0284C7"/><stop offset="100%" stop-color="#1E3A8A"/></linearGradient>
          <linearGradient id="cb-bd" x1="42" y1="74" x2="64" y2="102" gradientUnits="userSpaceOnUse"><stop offset="0%" stop-color="#090F1E"/><stop offset="100%" stop-color="#1E3A8A"/></linearGradient>
        </defs>
        <path fill="url(#cb-f1)" d="M16.2 21.8C15.6 19.6 18 18.2 19.8 19.6L55.2 58.4L53.6 74.6L32.8 54.8L16.2 21.8Z"/>
        <path fill="url(#cb-f2)" d="M16.2 21.8L32.8 54.8L53.6 74.6L51.4 82.8C36.6 71.8 22.8 50.4 16.2 21.8Z"/>
        <path fill="url(#cb-r1)" d="M57.6 77.6C62.2 52.8 82.4 28.4 112.4 16.2C114.8 15.2 117 17.4 116.4 19.8L108.4 42.6L78.6 58.2L57.6 77.6Z"/>
        <path fill="url(#cb-r2)" d="M108.4 42.6L96.2 71.2L56.8 81.4L57.6 77.6L78.6 58.2L108.4 42.6Z"/>
        <path fill="url(#cb-r3)" d="M96.2 71.2C86.6 80.6 71.6 85.4 56.8 81.4L79.4 68.8L96.2 71.2Z"/>
        <path stroke="#E6FFF8" stroke-opacity="0.72" stroke-width="1.2" d="M57.6 77.6L78.6 58.2L108.4 42.6"/>
        <path fill="url(#cb-h1)" d="M58.8 86.2L104.4 83.2C106.8 83.4 108 85.8 107.2 88.2L94.8 101.6L57.8 94.4L58.8 86.2Z"/>
        <path fill="url(#cb-h2)" d="M57.8 94.4L94.8 101.6C88.6 108.6 80.2 112.6 71.2 112.4C61.6 112.2 56.4 104.8 57.8 94.4Z"/>
        <path fill="url(#cb-bd)" d="M43.6 76.2L50.8 77.2L62.6 97.6L58.2 100.4L44.2 85.2L43.6 76.2Z"/>
        <path fill="#5EEAD4" fill-opacity="0.55" d="M43.6 76.2L50.8 77.2L55.6 87.2L47.2 82.4L43.6 76.2Z"/>
      </svg>
    </span>
    <input id="cmd" type="text" autocomplete="off" spellcheck="false" />
    <button class="mic-btn" id="btnVoice" type="button" aria-label="Voice">
      <svg width="13.5" height="13.5" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M12 1a3 3 0 0 0-3 3v8a3 3 0 0 0 6 0V4a3 3 0 0 0-3-3z"/><path d="M19 10v2a7 7 0 0 1-14 0v-2"/><line x1="12" y1="19" x2="12" y2="23"/><line x1="8" y1="23" x2="16" y2="23"/></svg>
    </button>
    <button class="send-btn" id="btnSend" type="button" disabled aria-label="Run">
      <svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.4" stroke-linecap="round" stroke-linejoin="round"><line x1="12" y1="19" x2="12" y2="5"/><polyline points="5 12 12 5 19 12"/></svg>
    </button>
  </div>
  <div class="status-bar">
    <div class="left-meta">
      <span class="dot" id="keyDot"></span>
      <span class="model-name" id="modelText">openai · gpt-4.1</span>
    </div>
    <div class="controls">
      <button class="pill" id="btnTeachMode" type="button"><span class="pill-dot"></span><span id="lblTeachMode"></span></button>
      <button class="icon-btn" id="btnCenter" type="button" title="Control Center">
        <svg width="13" height="13" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.9" stroke-linecap="round" stroke-linejoin="round"><circle cx="12" cy="12" r="3"/><path d="M19.4 15a1.65 1.65 0 0 0 .33 1.82l.06.06a2 2 0 1 1-2.83 2.83l-.06-.06a1.65 1.65 0 0 0-1.82-.33 1.65 1.65 0 0 0-1 1.51V21a2 2 0 1 1-4 0v-.09A1.65 1.65 0 0 0 9 19.4a1.65 1.65 0 0 0-1.82.33l-.06.06a2 2 0 1 1-2.83-2.83l.06-.06a1.65 1.65 0 0 0 .33-1.82 1.65 1.65 0 0 0-1.51-1H3a2 2 0 1 1 0-4h.09A1.65 1.65 0 0 0 4.6 9a1.65 1.65 0 0 0-.33-1.82l-.06-.06a2 2 0 1 1 2.83-2.83l.06.06a1.65 1.65 0 0 0 1.82.33H9a1.65 1.65 0 0 0 1-1.51V3a2 2 0 1 1 4 0v.09a1.65 1.65 0 0 0 1 1.51 1.65 1.65 0 0 0 1.82-.33l.06-.06a2 2 0 1 1 2.83 2.83l-.06.06a1.65 1.65 0 0 0-.33 1.82V9c.26.6.85 1 1.51 1H21a2 2 0 1 1 0 4h-.09c-.66 0-1.25.4-1.51 1z"/></svg>
      </button>
      <span class="esc-hint">Esc</span>
    </div>
  </div>
</div>
<script>
const I18N = {
  'zh-CN': {
    placeholder: '给 Swoop 下达指令…',
    voiceListening: '正在聆听… 再次点击麦克风发送',
    voiceBtn: '语音输入',
    send: '执行',
    live: '实机操控',
    teach: '教学指路',
    center: '控制中心',
    noKey: '未配置密钥'
  },
  'zh-TW': {
    placeholder: '給 Swoop 下達指令…',
    voiceListening: '正在聆聽… 再次點擊麥克風傳送',
    voiceBtn: '語音輸入',
    send: '執行',
    live: '實機操控',
    teach: '教學指路',
    center: '控制中心',
    noKey: '未設定金鑰'
  },
  'ja-JP': {
    placeholder: 'Swoop への指示を入力…',
    voiceListening: '音声入力中… もう一度押して送信',
    voiceBtn: '音声入力',
    send: '実行',
    live: '実機操作',
    teach: 'ティーチ案内',
    center: '設定',
    noKey: 'キー未設定'
  },
  'en-US': {
    placeholder: 'Ask Swoop to do something…',
    voiceListening: 'Listening… click mic again to send',
    voiceBtn: 'Voice input',
    send: 'Run',
    live: 'Live',
    teach: 'Teach Guide',
    center: 'Control Center',
    noKey: 'Key missing'
  }
};

const input = document.getElementById('cmd');
const btnVoice = document.getElementById('btnVoice');
const btnSend = document.getElementById('btnSend');
const btnTeachMode = document.getElementById('btnTeachMode');
const lblTeachMode = document.getElementById('lblTeachMode');
const btnCenter = document.getElementById('btnCenter');
const keyDot = document.getElementById('keyDot');
const modelText = document.getElementById('modelText');

let historyList = [];
let historyIdx = -1;
let scratchDraft = '';
let saveTimer = null;

function post(obj) {
  if (window.chrome && window.chrome.webview) {
    window.chrome.webview.postMessage(JSON.stringify(obj));
  }
}

function syncSendState() {
  btnSend.disabled = input.value.trim().length === 0;
}

function flushDraft() {
  clearTimeout(saveTimer);
  post({ type: 'save_draft', text: input.value, cursor_pos: input.selectionStart || input.value.length });
}

function scheduleDraftSave() {
  clearTimeout(saveTimer);
  saveTimer = setTimeout(flushDraft, 160);
}

function submit() {
  const txt = input.value.trim();
  if (!txt) return;
  clearTimeout(saveTimer);
  input.value = '';
  syncSendState();
  historyIdx = -1;
  scratchDraft = '';
  post({ type: 'submit', text: txt });
}

input.addEventListener('input', () => {
  historyIdx = -1;
  scratchDraft = input.value;
  syncSendState();
  scheduleDraftSave();
});

input.addEventListener('blur', () => {
  flushDraft();
});

input.addEventListener('keydown', (e) => {
  if (e.key === 'Enter' && !e.isComposing) {
    e.preventDefault();
    submit();
  } else if (e.key === 'Escape') {
    e.preventDefault();
    flushDraft();
    post({ type: 'hide' });
  } else if (e.key === 'ArrowUp') {
    if (historyList.length === 0) return;
    e.preventDefault();
    if (historyIdx === -1) scratchDraft = input.value;
    historyIdx = Math.min(historyIdx + 1, historyList.length - 1);
    input.value = historyList[historyIdx] || '';
    syncSendState();
    input.setSelectionRange(input.value.length, input.value.length);
  } else if (e.key === 'ArrowDown') {
    if (historyIdx === -1) return;
    e.preventDefault();
    historyIdx -= 1;
    input.value = historyIdx < 0 ? scratchDraft : (historyList[historyIdx] || '');
    syncSendState();
    input.setSelectionRange(input.value.length, input.value.length);
  }
});

let currentDict = I18N['zh-CN'];
let isVoiceRecording = false;

btnVoice.addEventListener('click', () => post({ type: 'toggle_voice' }));
btnSend.addEventListener('click', submit);
btnTeachMode.addEventListener('click', () => post({ type: 'toggle_teach_mode' }));
btnCenter.addEventListener('click', () => {
  flushDraft();
  post({ type: 'open_control_center' });
});

if (window.chrome && window.chrome.webview) {
  window.chrome.webview.addEventListener('message', (ev) => {
    const msg = typeof ev.data === 'string' ? JSON.parse(ev.data) : ev.data;
    if (!msg) return;
    if (msg.type === 'voice_state') {
      isVoiceRecording = !!msg.recording;
      btnVoice.classList.toggle('recording', isVoiceRecording);
      input.placeholder = isVoiceRecording ? currentDict.voiceListening : currentDict.placeholder;
      return;
    }
    if (msg.type !== 'palette_sync') return;
    document.documentElement.setAttribute('data-theme', msg.theme || 'light');
    const dict = I18N[msg.lang] || I18N['en-US'];
    currentDict = dict;
    input.placeholder = isVoiceRecording ? dict.voiceListening : dict.placeholder;
    btnVoice.title = dict.voiceBtn;
    btnSend.title = dict.send;
    lblTeachMode.textContent = msg.teach_mode ? dict.teach : dict.live;
    btnTeachMode.classList.toggle('on', !msg.teach_mode);
    btnTeachMode.classList.toggle('teach', !!msg.teach_mode);
    btnCenter.title = dict.center;
    keyDot.classList.toggle('warn', !msg.key_ready);
    const label = msg.active_model
      ? `${msg.active_provider} · ${msg.active_model}`
      : msg.active_provider;
    modelText.textContent = msg.key_ready ? label : `${label} (${dict.noKey})`;
    historyList = Array.isArray(msg.history) ? msg.history : [];

    if (msg.focus) {
      historyIdx = -1;
      if (typeof msg.draft_text === 'string') {
        input.value = msg.draft_text;
        scratchDraft = msg.draft_text;
      }
      syncSendState();
      setTimeout(() => {
        input.focus();
        const pos = Math.min(msg.cursor_pos || input.value.length, input.value.length);
        input.setSelectionRange(pos, pos);
      }, 15);
    }
  });
}

post({ type: 'ready' });
</script>
</body>
</html>"##
}
