//! Enterprise WebView2 Control Center with persistent SPA state, zero-flicker JSON IPC
//! (`PostWebMessageAsJson` / `postMessage`), DPI-aware window sizing, Windows 11 DWM theme sync,
//! embedded butterfly window icons, and full live provider / voice / policy / preference editing.

#![cfg(target_os = "windows")]
#![allow(unsafe_code)]

use crate::command_box;
use crate::i18n::{Lang, native_strings, resolve_language};
use crate::theme::{
    ResolvedTheme, apply_window_dwm_theme, load_butterfly_icons, resolve_theme, scale_dip,
    set_window_butterfly_icon,
};
use crate::win_ui;
use serde::{Deserialize, Serialize};
use std::cell::RefCell;
use std::collections::VecDeque;
use std::sync::{Mutex, OnceLock};
use swoop_models::probe_provider;
use swoop_storage::{
    ProviderEntry, SqliteStore, StoredPolicyConfig, SwoopConfig, VoiceProviderEntry,
    default_data_dir, default_secret_vault, resolve_secret,
};
use swoop_telemetry::read_recent_audit_events;
use swoop_tools::load_skills;
use swoop_voice::{
    SystemSpeechStatus, VoiceProtocol, list_microphones, measure_default_mic_rms,
    probe_voice_provider, system_speech_status,
};
use tracing::{info, warn};
use webview2_com::Microsoft::Web::WebView2::Win32::{
    COREWEBVIEW2_COLOR, CreateCoreWebView2EnvironmentWithOptions, ICoreWebView2Controller,
    ICoreWebView2Controller2,
};
use webview2_com::{
    CreateCoreWebView2ControllerCompletedHandler, CreateCoreWebView2EnvironmentCompletedHandler,
    WebMessageReceivedEventHandler, take_pwstr,
};
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::DwmExtendFrameIntoClientArea;
use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx};
use windows::Win32::UI::Controls::MARGINS;
use windows::Win32::UI::Input::KeyboardAndMouse::ReleaseCapture;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, GetClientRect, GetCursorPos, GetSystemMetrics, HTBOTTOM,
    HTBOTTOMLEFT, HTBOTTOMRIGHT, HTCAPTION, HTLEFT, HTRIGHT, HTTOP, HTTOPLEFT, HTTOPRIGHT,
    IDC_ARROW, IsZoomed, LoadCursorW, MINMAXINFO, NCCALCSIZE_PARAMS, PostMessageW,
    RegisterClassExW, SM_CXFRAME, SM_CXPADDEDBORDER, SM_CXSCREEN, SM_CYFRAME, SM_CYSCREEN, SW_HIDE,
    SW_MAXIMIZE, SW_MINIMIZE, SW_RESTORE, SW_SHOW, SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE,
    SWP_NOSIZE, SWP_NOZORDER, SendMessageW, SetForegroundWindow, SetWindowPos, SetWindowTextW,
    ShowWindow, WM_APP, WM_CLOSE, WM_DESTROY, WM_GETMINMAXINFO, WM_NCCALCSIZE, WM_NCLBUTTONDOWN,
    WM_SIZE, WNDCLASSEXW, WS_OVERLAPPEDWINDOW, WS_VISIBLE,
};
use windows::core::{PCWSTR, w};
use windows62::Win32::Foundation::{HWND as HWND62, RECT as RECT62};
use windows62::core::{Interface as Interface62, PCWSTR as PCWSTR62, PWSTR as PWSTR62};

const CONTROL_CENTER_HTML: &str = include_str!("../assets/ui/control_center.html");

// Logical DIP sizes aligned with compact desktop utility proportions (CC Switch style).
const DEFAULT_W_DIP: i32 = 1040;
const DEFAULT_H_DIP: i32 = 680;
const MIN_W_DIP: i32 = 860;
const MIN_H_DIP: i32 = 560;

const WM_FLUSH_OUTBOX: u32 = WM_APP + 32;

static ASYNC_OUTBOX: OnceLock<Mutex<VecDeque<String>>> = OnceLock::new();
static SYSTEM_SPEECH_CACHE: OnceLock<SystemSpeechStatus> = OnceLock::new();

thread_local! {
    static CONTROL_HWND: RefCell<Option<HWND>> = const { RefCell::new(None) };
    static BALL_HWND: RefCell<Option<HWND>> = const { RefCell::new(None) };
    static WEBVIEW_CTRL: RefCell<Option<ICoreWebView2Controller>> = const { RefCell::new(None) };
    static RUNTIME_HANDLE: RefCell<Option<tokio::runtime::Handle>> = const { RefCell::new(None) };
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum UiMessage {
    Ready,
    Refresh,
    SetActive {
        name: String,
    },
    SaveProvider {
        name: String,
        protocol: String,
        base_url: String,
        model_id: String,
        key_name: String,
        api_key: Option<String>,
    },
    DeleteProvider {
        name: String,
    },
    ProbeProvider {
        name: String,
    },
    SaveVoiceSettings {
        engine: Option<String>,
        mode: Option<String>,
        language: Option<String>,
        microphone: Option<String>,
    },
    SetActiveVoiceProvider {
        name: String,
    },
    SaveVoiceProvider {
        name: String,
        protocol: String,
        base_url: String,
        model_id: String,
        key_name: String,
        api_key: Option<String>,
    },
    DeleteVoiceProvider {
        name: String,
    },
    ProbeVoiceProvider {
        name: String,
    },
    TestMicrophone,
    SavePolicy {
        denied_processes: Vec<String>,
        confirm_title_keywords: Vec<String>,
        confirm_tool_patterns: Vec<String>,
        max_steps_per_task: u32,
        max_session_cost_usd: Option<f64>,
    },
    SavePreferences {
        language: Option<String>,
        theme: Option<String>,
        default_dry_run: Option<bool>,
        jpeg_quality: Option<u8>,
    },
    OpenDir {
        target: String,
    },
    OpenCommandPalette,
    ResetBallPosition,
    WindowDrag,
    WindowResize {
        edge: String,
    },
    WindowMinimize,
    WindowToggleMaximize,
    WindowClose,
}

#[derive(Debug, Serialize)]
struct StateSyncPayload {
    #[serde(rename = "type")]
    kind: &'static str,
    version: &'static str,
    language_pref: String,
    resolved_lang: &'static str,
    theme_pref: String,
    resolved_theme: &'static str,
    active_provider: String,
    default_dry_run: bool,
    jpeg_quality: u8,
    data_dir: String,
    log_dir: String,
    today_cost_usd: f64,
    total_cost_usd: f64,
    providers: Vec<ProviderView>,
    voice: VoiceStateView,
    skills: Vec<SkillView>,
    policy: StoredPolicyConfig,
    sessions: Vec<SessionView>,
    audit_events: Vec<AuditView>,
}

#[derive(Debug, Serialize)]
struct ProviderView {
    name: String,
    protocol: String,
    base_url: String,
    model_id: String,
    key_name: String,
    is_active: bool,
    is_local: bool,
    key_ready: bool,
}

#[derive(Debug, Serialize)]
struct VoiceStateView {
    engine: String,
    mode: String,
    language: String,
    microphone: String,
    active_provider: String,
    system_speech_available: bool,
    system_speech_summary: String,
    microphones: Vec<String>,
    providers: Vec<VoiceProviderView>,
}

#[derive(Debug, Serialize)]
struct VoiceProviderView {
    name: String,
    protocol: String,
    base_url: String,
    model_id: String,
    key_name: String,
    detected_protocol: Option<String>,
    detected_endpoint: Option<String>,
    is_active: bool,
    is_local: bool,
    key_ready: bool,
}

#[derive(Debug, Serialize)]
struct SkillView {
    id: String,
    name: String,
    description: String,
    triggers: Vec<String>,
    steps: Vec<String>,
    require_confirmation: bool,
}

#[derive(Debug, Serialize)]
struct SessionView {
    created_at: String,
    instruction: String,
    final_state: String,
    steps_taken: u32,
    total_cost_usd: f64,
}

#[derive(Debug, Serialize)]
struct AuditView {
    timestamp: String,
    category: String,
    summary: String,
}

#[derive(Debug, Serialize)]
struct ToastPayload {
    #[serde(rename = "type")]
    kind: &'static str,
    level: &'static str,
    message: String,
}

#[derive(Debug, Serialize)]
struct ProbeResultPayload {
    #[serde(rename = "type")]
    kind: &'static str,
    name: String,
    ok: bool,
    latency_ms: u64,
    detected_protocol: String,
    supports_vision: bool,
    supports_tools: bool,
    summary: String,
}

#[derive(Debug, Serialize)]
struct VoiceProbeResultPayload {
    #[serde(rename = "type")]
    kind: &'static str,
    name: String,
    ok: bool,
    latency_ms: u64,
    detected_protocol: String,
    endpoint: String,
    summary: String,
}

#[derive(Debug, Serialize)]
struct MicTestResultPayload {
    #[serde(rename = "type")]
    kind: &'static str,
    ok: bool,
    rms: f32,
    summary: String,
}

fn is_local_url(url: &str) -> bool {
    let lower = url.trim().to_lowercase();
    lower.starts_with("http://127.0.0.1")
        || lower.starts_with("http://localhost")
        || lower.starts_with("http://[::1]")
}

fn enqueue_async_json(hwnd_raw: isize, json: String) {
    let queue = ASYNC_OUTBOX.get_or_init(|| Mutex::new(VecDeque::new()));
    if let Ok(mut guard) = queue.lock() {
        guard.push_back(json);
    }
    unsafe {
        let _ = PostMessageW(
            Some(HWND(hwnd_raw as *mut core::ffi::c_void)),
            WM_FLUSH_OUTBOX,
            WPARAM(0),
            LPARAM(0),
        );
    }
}

fn flush_async_outbox() {
    let Some(queue) = ASYNC_OUTBOX.get() else {
        return;
    };
    let mut batch = Vec::new();
    if let Ok(mut guard) = queue.lock() {
        while let Some(item) = guard.pop_front() {
            batch.push(item);
        }
    }
    for json in batch {
        post_json_to_webview(&json);
    }
}

fn post_json_to_webview(json: &str) {
    WEBVIEW_CTRL.with(|c| {
        if let Some(ctrl) = c.borrow().as_ref()
            && let Ok(wv) = unsafe { ctrl.CoreWebView2() }
        {
            let wide: Vec<u16> = json.encode_utf16().chain(std::iter::once(0)).collect();
            unsafe {
                let _ = wv.PostWebMessageAsJson(PCWSTR62(wide.as_ptr()));
            }
        }
    });
}

fn send_toast(level: &'static str, message: impl Into<String>) {
    let payload = ToastPayload {
        kind: "toast",
        level,
        message: message.into(),
    };
    if let Ok(json) = serde_json::to_string(&payload) {
        post_json_to_webview(&json);
    }
}

fn set_webview_bg_color(ctrl: &ICoreWebView2Controller, theme: ResolvedTheme) {
    if let Ok(ctrl2) = ctrl.cast::<ICoreWebView2Controller2>() {
        // Canvas-matched color: #FFFFFF (Neutral Light) vs #1A1A1A (Neutral Graphite Dark) — zero flash.
        let color = match theme {
            ResolvedTheme::Light => COREWEBVIEW2_COLOR {
                A: 255,
                R: 0xFF,
                G: 0xFF,
                B: 0xFF,
            },
            ResolvedTheme::Dark => COREWEBVIEW2_COLOR {
                A: 255,
                R: 0x1A,
                G: 0x1A,
                B: 0x1A,
            },
        };
        unsafe {
            let _ = ctrl2.SetDefaultBackgroundColor(color);
        }
    }
}

/// Open (or restore & focus) the persistent Enterprise WebView2 Control Center window.
pub fn open_control_center(hinstance: HINSTANCE, ball_hwnd: HWND, runtime: tokio::runtime::Handle) {
    RUNTIME_HANDLE.with(|r| *r.borrow_mut() = Some(runtime));
    BALL_HWND.with(|b| *b.borrow_mut() = Some(ball_hwnd));

    let existing = CONTROL_HWND.with(|c| *c.borrow());
    if let Some(hwnd) = existing {
        unsafe {
            let _ = ShowWindow(hwnd, SW_RESTORE);
            let _ = ShowWindow(hwnd, SW_SHOW);
            let _ = SetForegroundWindow(hwnd);
        }
        push_state_sync();
        return;
    }

    let cfg =
        SwoopConfig::load_or_default(default_data_dir().join("config.toml")).unwrap_or_default();
    let lang = resolve_language(&cfg.language);
    let theme = resolve_theme(&cfg.theme);

    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let (big_icon, small_icon) = load_butterfly_icons(hinstance);

        let wc = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(control_wnd_proc),
            hInstance: hinstance,
            hIcon: big_icon,
            hIconSm: small_icon,
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            lpszClassName: w!("SwoopControlCenter"),
            ..Default::default()
        };
        let _ = RegisterClassExW(&wc);

        let screen_w = GetSystemMetrics(SM_CXSCREEN).max(1024);
        let screen_h = GetSystemMetrics(SM_CYSCREEN).max(720);
        let win_w = scale_dip(DEFAULT_W_DIP).min((screen_w * 92) / 100).max(860);
        let win_h = scale_dip(DEFAULT_H_DIP).min((screen_h * 90) / 100).max(560);
        let pos_x = ((screen_w - win_w) / 2).max(16);
        let pos_y = ((screen_h - win_h) / 2).max(16);

        let title_w: Vec<u16> = native_strings(lang)
            .control_center_title
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();

        let Ok(hwnd) = CreateWindowExW(
            Default::default(),
            w!("SwoopControlCenter"),
            PCWSTR(title_w.as_ptr()),
            WS_OVERLAPPEDWINDOW | WS_VISIBLE,
            pos_x,
            pos_y,
            win_w,
            win_h,
            None,
            None,
            Some(hinstance),
            None,
        ) else {
            warn!("failed to create Control Center host window");
            return;
        };

        set_window_butterfly_icon(hwnd, hinstance);
        apply_window_dwm_theme(hwnd, theme, true);
        let margins = MARGINS {
            cxLeftWidth: 0,
            cxRightWidth: 0,
            cyTopHeight: 1,
            cyBottomHeight: 0,
        };
        let _ = DwmExtendFrameIntoClientArea(hwnd, &margins);
        let _ = SetWindowPos(
            hwnd,
            None,
            0,
            0,
            0,
            0,
            SWP_FRAMECHANGED | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
        );

        CONTROL_HWND.with(|c| *c.borrow_mut() = Some(hwnd));
        mount_webview2(hwnd, theme);
    }
}

/// Immediately synchronize DWM title bar, native window title, WebView2 background color,
/// and SPA state when language or theme preferences change.
pub fn sync_theme_and_lang(lang: Lang, theme: ResolvedTheme) {
    CONTROL_HWND.with(|c| {
        if let Some(hwnd) = *c.borrow() {
            apply_window_dwm_theme(hwnd, theme, true);
            let title_w: Vec<u16> = native_strings(lang)
                .control_center_title
                .encode_utf16()
                .chain(std::iter::once(0))
                .collect();
            unsafe {
                let _ = SetWindowTextW(hwnd, PCWSTR(title_w.as_ptr()));
            }
        }
    });
    WEBVIEW_CTRL.with(|c| {
        if let Some(ctrl) = c.borrow().as_ref() {
            set_webview_bg_color(ctrl, theme);
        }
    });
    push_state_sync();
}

unsafe fn mount_webview2(hwnd: HWND, initial_theme: ResolvedTheme) {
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
                warn!(error = ?err, "WebView2 environment initialization failed");
                return Ok(());
            }
            let Some(env) = env else {
                return Ok(());
            };
            let ctrl_handler =
                CreateCoreWebView2ControllerCompletedHandler::create(Box::new(move |res, ctrl| {
                    if let Err(err) = res {
                        warn!(error = ?err, "WebView2 controller creation failed");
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
                                let _ = settings.SetIsStatusBarEnabled(false);
                            }

                            let mut token = 0i64;
                            let msg_handler = WebMessageReceivedEventHandler::create(Box::new(
                                move |_sender, args| {
                                    if let Some(args) = args {
                                        let mut raw = PWSTR62::null();
                                        if args.TryGetWebMessageAsString(&mut raw).is_ok() {
                                            let json_str = take_pwstr(raw);
                                            handle_ui_message(hwnd, &json_str);
                                        }
                                    }
                                    Ok(())
                                },
                            ));
                            let _ = wv.add_WebMessageReceived(&msg_handler, &mut token);

                            let wide_html: Vec<u16> = CONTROL_CENTER_HTML
                                .encode_utf16()
                                .chain(std::iter::once(0))
                                .collect();
                            let _ = wv.NavigateToString(PCWSTR62(wide_html.as_ptr()));
                        }
                    }
                    WEBVIEW_CTRL.with(|c| *c.borrow_mut() = Some(ctrl));
                    info!("Swoop Enterprise Control Center SPA mounted");
                    Ok(())
                }));
            unsafe {
                let _ = env.CreateCoreWebView2Controller(hwnd62, &ctrl_handler);
            }
            Ok(())
        }));

    let res = unsafe {
        CreateCoreWebView2EnvironmentWithOptions(
            PCWSTR62::null(),
            PCWSTR62(wide_dir.as_mut_ptr()),
            None,
            &env_handler,
        )
    };
    if let Err(err) = res {
        warn!(error = ?err, "WebView2 runtime unavailable on this machine");
    }
}

fn push_state_sync() {
    let data_dir = default_data_dir();
    let log_dir = data_dir.join("logs");
    let config = SwoopConfig::load_or_default(data_dir.join("config.toml")).unwrap_or_default();
    let vault = default_secret_vault(&data_dir);
    let lang = resolve_language(&config.language);
    let theme = resolve_theme(&config.theme);

    let all_recent_sessions = SqliteStore::open(data_dir.join("swoop.db"))
        .and_then(|s| s.recent_sessions(200))
        .unwrap_or_default();
    let today_local = chrono::Local::now().date_naive();
    let today_cost_usd: f64 = all_recent_sessions
        .iter()
        .filter(|s| s.created_at.with_timezone(&chrono::Local).date_naive() == today_local)
        .map(|s| s.total_cost_usd)
        .sum();
    let total_cost_usd: f64 = all_recent_sessions.iter().map(|s| s.total_cost_usd).sum();
    let sessions: Vec<_> = all_recent_sessions.into_iter().take(25).collect();
    let skills = load_skills(data_dir.join("skills")).unwrap_or_default();
    let audit_events = read_recent_audit_events(&log_dir, 25);

    let providers = config
        .providers
        .iter()
        .map(|p| {
            let is_local = p.protocol.eq_ignore_ascii_case("ollama") || is_local_url(&p.base_url);
            let key_ready = is_local || resolve_secret(vault.as_ref(), &p.key_name).is_some();
            ProviderView {
                name: p.name.clone(),
                protocol: p.protocol.clone(),
                base_url: p.base_url.clone(),
                model_id: p.model_id.clone(),
                key_name: p.key_name.clone(),
                is_active: p.name.eq_ignore_ascii_case(&config.active_provider),
                is_local,
                key_ready,
            }
        })
        .collect();

    let sys_speech = SYSTEM_SPEECH_CACHE.get_or_init(system_speech_status);
    let microphones = list_microphones()
        .map(|list| list.into_iter().map(|m| m.name).collect())
        .unwrap_or_default();
    let voice_providers = config
        .voice
        .providers
        .iter()
        .map(|vp| {
            let is_local = is_local_url(&vp.base_url) || vp.key_name.trim().is_empty();
            let key_ready = is_local || resolve_secret(vault.as_ref(), &vp.key_name).is_some();
            VoiceProviderView {
                name: vp.name.clone(),
                protocol: vp.protocol.clone(),
                base_url: vp.base_url.clone(),
                model_id: vp.model_id.clone(),
                key_name: vp.key_name.clone(),
                detected_protocol: vp.detected_protocol.clone(),
                detected_endpoint: vp.detected_endpoint.clone(),
                is_active: vp.name.eq_ignore_ascii_case(&config.voice.active_provider),
                is_local,
                key_ready,
            }
        })
        .collect();

    let payload = StateSyncPayload {
        kind: "state_sync",
        version: env!("CARGO_PKG_VERSION"),
        language_pref: config.language.clone(),
        resolved_lang: lang.code(),
        theme_pref: config.theme.clone(),
        resolved_theme: theme.as_str(),
        active_provider: config.active_provider.clone(),
        default_dry_run: config.default_dry_run,
        jpeg_quality: config.jpeg_quality,
        data_dir: data_dir.to_string_lossy().to_string(),
        log_dir: log_dir.to_string_lossy().to_string(),
        today_cost_usd,
        total_cost_usd,
        providers,
        voice: VoiceStateView {
            engine: config.voice.engine.clone(),
            mode: config.voice.mode.clone(),
            language: config.voice.language.clone(),
            microphone: config.voice.microphone.clone(),
            active_provider: config.voice.active_provider.clone(),
            system_speech_available: sys_speech.available,
            system_speech_summary: sys_speech.summary.clone(),
            microphones,
            providers: voice_providers,
        },
        skills: skills
            .into_iter()
            .map(|s| SkillView {
                id: s.id,
                name: s.name,
                description: s.description,
                triggers: s.triggers,
                steps: s.steps,
                require_confirmation: s.require_confirmation,
            })
            .collect(),
        policy: config.policy,
        sessions: sessions
            .into_iter()
            .map(|s| SessionView {
                created_at: s.created_at.format("%m-%d %H:%M").to_string(),
                instruction: s.instruction,
                final_state: s.final_state,
                steps_taken: s.steps_taken,
                total_cost_usd: s.total_cost_usd,
            })
            .collect(),
        audit_events: audit_events
            .into_iter()
            .map(|ev| AuditView {
                timestamp: ev.timestamp.format("%m-%d %H:%M:%S").to_string(),
                category: format!("{:?}", ev.category),
                summary: ev.summary,
            })
            .collect(),
    };

    if let Ok(json) = serde_json::to_string(&payload) {
        post_json_to_webview(&json);
    }
}

fn localized_msg(lang: Lang, zh: &str, en: &str, tw: &str, ja: &str) -> String {
    match lang {
        Lang::ZhCn => zh.to_string(),
        Lang::ZhTw => tw.to_string(),
        Lang::JaJp => ja.to_string(),
        Lang::EnUs => en.to_string(),
    }
}

fn notify_prefs_changed() {
    BALL_HWND.with(|b| {
        if let Some(ball) = *b.borrow() {
            win_ui::broadcast_prefs_updated(ball);
        }
    });
}

fn handle_ui_message(hwnd: HWND, raw_json: &str) {
    let Ok(msg) = serde_json::from_str::<UiMessage>(raw_json) else {
        warn!(payload = %raw_json, "ignored invalid Control Center IPC payload");
        return;
    };

    let data_dir = default_data_dir();
    let cfg_path = data_dir.join("config.toml");
    let vault = default_secret_vault(&data_dir);
    let current_cfg = SwoopConfig::load_or_default(&cfg_path).unwrap_or_default();
    let lang = resolve_language(&current_cfg.language);

    match msg {
        UiMessage::Ready | UiMessage::Refresh => {
            push_state_sync();
        }
        UiMessage::SetActive { name } => {
            let mut cfg = current_cfg;
            if cfg.find_provider(Some(&name)).is_some() {
                cfg.active_provider = name.clone();
                if cfg.save(&cfg_path).is_ok() {
                    send_toast(
                        "success",
                        localized_msg(
                            lang,
                            &format!("已切换默认供应商为「{name}」"),
                            &format!("Active provider switched to '{name}'."),
                            &format!("已切換預設供應商為「{name}」"),
                            &format!("アクティブプロバイダーを「{name}」に切り替えました"),
                        ),
                    );
                    notify_prefs_changed();
                }
            }
            push_state_sync();
        }
        UiMessage::SaveProvider {
            name,
            protocol,
            base_url,
            model_id,
            key_name,
            api_key,
        } => {
            let clean_name = name.trim().to_string();
            let clean_url = base_url.trim().to_string();
            let clean_model = model_id.trim().to_string();
            let clean_key_name = if key_name.trim().is_empty() {
                format!("SWOOP_KEY_{}", clean_name.to_uppercase().replace('-', "_"))
            } else {
                key_name.trim().to_string()
            };
            if clean_name.is_empty() || clean_url.is_empty() || clean_model.is_empty() {
                send_toast(
                    "warn",
                    localized_msg(
                        lang,
                        "请完整填写配置名称、API 地址与模型 ID。",
                        "Profile name, Base URL, and Model ID are required.",
                        "請完整填寫設定名稱、API 位址與模型 ID。",
                        "プロファイル名・ベース URL・モデル ID は必須です。",
                    ),
                );
                return;
            }
            let mut cfg = current_cfg;
            let entry = ProviderEntry {
                name: clean_name.clone(),
                protocol: protocol.trim().to_string(),
                base_url: clean_url,
                model_id: clean_model,
                key_name: clean_key_name.clone(),
            };
            if let Some(existing) = cfg
                .providers
                .iter_mut()
                .find(|p| p.name.eq_ignore_ascii_case(&clean_name))
            {
                *existing = entry;
            } else {
                cfg.providers.push(entry);
            }
            if let Err(err) = cfg.save(&cfg_path) {
                send_toast("error", format!("Save failed: {err}"));
            } else if let Some(secret) = api_key
                && !secret.trim().is_empty()
            {
                if let Err(err) = vault.set_secret(&clean_key_name, secret.trim()) {
                    send_toast("error", format!("DPAPI seal failed: {err}"));
                } else {
                    send_toast(
                        "success",
                        localized_msg(
                            lang,
                            &format!("已保存「{clean_name}」，密钥已通过 Windows DPAPI 加密入库"),
                            &format!("Saved '{clean_name}' and sealed API key in Windows DPAPI."),
                            &format!("已儲存「{clean_name}」，金鑰已透過 Windows DPAPI 加密保存"),
                            &format!("「{clean_name}」を保存し、API キーを DPAPI で暗号化しました"),
                        ),
                    );
                }
            } else {
                send_toast(
                    "success",
                    localized_msg(
                        lang,
                        &format!("已保存模型供应商「{clean_name}」"),
                        &format!("Saved provider '{clean_name}'."),
                        &format!("已儲存模型供應商「{clean_name}」"),
                        &format!("プロバイダー「{clean_name}」を保存しました"),
                    ),
                );
            }
            notify_prefs_changed();
            push_state_sync();
        }
        UiMessage::DeleteProvider { name } => {
            let mut cfg = current_cfg;
            if cfg.providers.len() <= 1 {
                send_toast(
                    "warn",
                    localized_msg(
                        lang,
                        "至少需要保留一个模型供应商配置。",
                        "At least one model provider must remain configured.",
                        "至少需要保留一個模型供應商設定。",
                        "少なくとも1つのモデルプロバイダーを残す必要があります。",
                    ),
                );
            } else {
                let was_active = cfg.active_provider.eq_ignore_ascii_case(&name);
                cfg.providers
                    .retain(|p| !p.name.eq_ignore_ascii_case(&name));
                if was_active && let Some(first) = cfg.providers.first() {
                    cfg.active_provider = first.name.clone();
                }
                if cfg.save(&cfg_path).is_ok() {
                    send_toast(
                        "info",
                        localized_msg(
                            lang,
                            &format!("已删除模型供应商「{name}」"),
                            &format!("Removed provider '{name}'."),
                            &format!("已刪除模型供應商「{name}」"),
                            &format!("プロバイダー「{name}」を削除しました"),
                        ),
                    );
                    notify_prefs_changed();
                }
            }
            push_state_sync();
        }
        UiMessage::ProbeProvider { name } => {
            let Some(entry) = current_cfg.find_provider(Some(&name)).cloned() else {
                return;
            };
            let key = if entry.protocol.eq_ignore_ascii_case("ollama")
                || is_local_url(&entry.base_url)
            {
                resolve_secret(vault.as_ref(), &entry.key_name).unwrap_or_else(|| "local".into())
            } else {
                match resolve_secret(vault.as_ref(), &entry.key_name) {
                    Some(k) => k,
                    None => {
                        let summary = localized_msg(
                            lang,
                            &format!("无法探测「{name}」：尚未配置密钥（{}）", entry.key_name),
                            &format!("Cannot probe '{name}': missing key '{}'", entry.key_name),
                            &format!("無法探測「{name}」：尚未設定金鑰（{}）", entry.key_name),
                            &format!("「{name}」のキー（{}）が未設定です", entry.key_name),
                        );
                        let payload = ProbeResultPayload {
                            kind: "probe_result",
                            name,
                            ok: false,
                            latency_ms: 0,
                            detected_protocol: String::new(),
                            supports_vision: false,
                            supports_tools: false,
                            summary,
                        };
                        if let Ok(json) = serde_json::to_string(&payload) {
                            post_json_to_webview(&json);
                        }
                        return;
                    }
                }
            };

            let hwnd_raw = hwnd.0 as isize;
            let maybe_rt = RUNTIME_HANDLE.with(|r| r.borrow().clone());
            if let Some(rt) = maybe_rt {
                rt.spawn(async move {
                    let payload = match probe_provider(&entry.base_url, &key, &entry.model_id).await
                    {
                        Ok(rep) => ProbeResultPayload {
                            kind: "probe_result",
                            name: entry.name.clone(),
                            ok: true,
                            latency_ms: rep.latency_ms,
                            detected_protocol: rep.detected_protocol.clone(),
                            supports_vision: rep.supports_vision,
                            supports_tools: rep.supports_tools,
                            summary: localized_msg(
                                lang,
                                &format!(
                                    "「{}」连通正常 · {} · {} ms",
                                    entry.name, rep.detected_protocol, rep.latency_ms
                                ),
                                &format!(
                                    "'{}' reachable · {} · {} ms",
                                    entry.name, rep.detected_protocol, rep.latency_ms
                                ),
                                &format!(
                                    "「{}」連通正常 · {} · {} ms",
                                    entry.name, rep.detected_protocol, rep.latency_ms
                                ),
                                &format!(
                                    "「{}」接続成功 · {} · {} ms",
                                    entry.name, rep.detected_protocol, rep.latency_ms
                                ),
                            ),
                        },
                        Err(err) => ProbeResultPayload {
                            kind: "probe_result",
                            name: entry.name.clone(),
                            ok: false,
                            latency_ms: 0,
                            detected_protocol: String::new(),
                            supports_vision: false,
                            supports_tools: false,
                            summary: localized_msg(
                                lang,
                                &format!("「{}」探测失败：{err}", entry.name),
                                &format!("Probe failed for '{}': {err}", entry.name),
                                &format!("「{}」探測失敗：{err}", entry.name),
                                &format!("「{}」接続テスト失敗：{err}", entry.name),
                            ),
                        },
                    };
                    if let Ok(json) = serde_json::to_string(&payload) {
                        enqueue_async_json(hwnd_raw, json);
                    }
                });
            }
        }
        UiMessage::SaveVoiceSettings {
            engine,
            mode,
            language,
            microphone,
        } => {
            let mut cfg = current_cfg;
            if let Some(eng) = engine {
                if eng == "model" && cfg.voice.providers.is_empty() {
                    send_toast(
                        "warn",
                        localized_msg(
                            lang,
                            "请先添加一个语音模型；当前已自动保持系统默认语音识别。",
                            "Add a voice model first; keeping built-in system speech recognition active.",
                            "請先新增一個語音模型；目前已自動保持系統預設語音辨識。",
                            "先に音声モデルを追加してください。システム標準の音声認識を維持します。",
                        ),
                    );
                    push_state_sync();
                    return;
                }
                cfg.voice.engine = eng;
                if cfg.voice.engine == "model"
                    && cfg.voice.active_provider.is_empty()
                    && let Some(first) = cfg.voice.providers.first()
                {
                    cfg.voice.active_provider = first.name.clone();
                }
            }
            if let Some(m) = mode {
                cfg.voice.mode = m;
            }
            if let Some(l) = language {
                cfg.voice.language = l;
            }
            if let Some(mic) = microphone {
                cfg.voice.microphone = mic;
            }
            if cfg.save(&cfg_path).is_ok() {
                send_toast(
                    "success",
                    localized_msg(
                        lang,
                        "语音识别设置已保存并立即生效",
                        "Voice recognition settings updated.",
                        "語音辨識設定已儲存並立即生效",
                        "音声認識の設定を保存しました",
                    ),
                );
            }
            push_state_sync();
        }
        UiMessage::SetActiveVoiceProvider { name } => {
            let mut cfg = current_cfg;
            if cfg.voice.find_provider(Some(&name)).is_some() {
                cfg.voice.active_provider = name.clone();
                cfg.voice.engine = "model".into();
                if cfg.save(&cfg_path).is_ok() {
                    send_toast(
                        "success",
                        localized_msg(
                            lang,
                            &format!("已启用语音模型「{name}」"),
                            &format!("Activated voice model '{name}'."),
                            &format!("已啟用語音模型「{name}」"),
                            &format!("音声モデル「{name}」を有効化しました"),
                        ),
                    );
                }
            }
            push_state_sync();
        }
        UiMessage::SaveVoiceProvider {
            name,
            protocol,
            base_url,
            model_id,
            key_name,
            api_key,
        } => {
            let clean_name = name.trim().to_string();
            let clean_url = base_url.trim().to_string();
            let clean_model = model_id.trim().to_string();
            if clean_name.is_empty() || clean_url.is_empty() {
                send_toast(
                    "warn",
                    localized_msg(
                        lang,
                        "请填写语音模型名称与接口地址（Base URL）。",
                        "Voice profile name and Base URL are required.",
                        "請填寫語音模型名稱與介面位址（Base URL）。",
                        "音声モデル名とベース URL は必須です。",
                    ),
                );
                return;
            }
            let local = is_local_url(&clean_url);
            let clean_key_name = if key_name.trim().is_empty() {
                if local {
                    String::new()
                } else {
                    format!(
                        "SWOOP_VOICE_KEY_{}",
                        clean_name.to_uppercase().replace('-', "_")
                    )
                }
            } else {
                key_name.trim().to_string()
            };

            let mut cfg = current_cfg;
            let entry = VoiceProviderEntry {
                name: clean_name.clone(),
                protocol: protocol.trim().to_string(),
                base_url: clean_url,
                model_id: if clean_model.is_empty() {
                    "whisper-1".into()
                } else {
                    clean_model
                },
                key_name: clean_key_name.clone(),
                detected_endpoint: None,
                detected_protocol: None,
            };
            if let Some(existing) = cfg
                .voice
                .providers
                .iter_mut()
                .find(|p| p.name.eq_ignore_ascii_case(&clean_name))
            {
                *existing = entry;
            } else {
                cfg.voice.providers.push(entry);
            }
            if cfg.voice.active_provider.is_empty() {
                cfg.voice.active_provider = clean_name.clone();
            }

            if let Err(err) = cfg.save(&cfg_path) {
                send_toast("error", format!("Save failed: {err}"));
            } else if let Some(secret) = api_key
                && !secret.trim().is_empty()
                && !clean_key_name.is_empty()
            {
                if let Err(err) = vault.set_secret(&clean_key_name, secret.trim()) {
                    send_toast("error", format!("DPAPI seal failed: {err}"));
                } else {
                    send_toast(
                        "success",
                        localized_msg(
                            lang,
                            &format!("已保存语音模型「{clean_name}」，密钥已 DPAPI 加密入库"),
                            &format!("Saved voice model '{clean_name}' with DPAPI-sealed key."),
                            &format!("已儲存語音模型「{clean_name}」，金鑰已 DPAPI 加密保存"),
                            &format!("音声モデル「{clean_name}」を保存しました（DPAPI 暗号化済）"),
                        ),
                    );
                }
            } else {
                send_toast(
                    "success",
                    localized_msg(
                        lang,
                        &format!("已保存语音模型「{clean_name}」"),
                        &format!("Saved voice model '{clean_name}'."),
                        &format!("已儲存語音模型「{clean_name}」"),
                        &format!("音声モデル「{clean_name}」を保存しました"),
                    ),
                );
            }
            push_state_sync();
        }
        UiMessage::DeleteVoiceProvider { name } => {
            let mut cfg = current_cfg;
            let was_active = cfg.voice.active_provider.eq_ignore_ascii_case(&name);
            cfg.voice
                .providers
                .retain(|p| !p.name.eq_ignore_ascii_case(&name));
            if was_active {
                if let Some(first) = cfg.voice.providers.first() {
                    cfg.voice.active_provider = first.name.clone();
                } else {
                    cfg.voice.active_provider.clear();
                    // Fall back cleanly to zero-config system built-in speech recognition.
                    cfg.voice.engine = "system".into();
                }
            }
            if cfg.save(&cfg_path).is_ok() {
                send_toast(
                    "info",
                    localized_msg(
                        lang,
                        &format!("已删除语音模型「{name}」"),
                        &format!("Removed voice model '{name}'."),
                        &format!("已刪除語音模型「{name}」"),
                        &format!("音声モデル「{name}」を削除しました"),
                    ),
                );
            }
            push_state_sync();
        }
        UiMessage::ProbeVoiceProvider { name } => {
            let Some(entry) = current_cfg.voice.find_provider(Some(&name)).cloned() else {
                return;
            };
            let local = is_local_url(&entry.base_url) || entry.key_name.trim().is_empty();
            let key = if local {
                resolve_secret(vault.as_ref(), &entry.key_name)
            } else {
                match resolve_secret(vault.as_ref(), &entry.key_name) {
                    Some(k) => Some(k),
                    None => {
                        let summary = localized_msg(
                            lang,
                            &format!(
                                "无法探测语音模型「{name}」：尚未配置密钥（{}）",
                                entry.key_name
                            ),
                            &format!(
                                "Cannot probe voice model '{name}': missing key '{}'",
                                entry.key_name
                            ),
                            &format!(
                                "無法探測語音模型「{name}」：尚未設定金鑰（{}）",
                                entry.key_name
                            ),
                            &format!(
                                "音声モデル「{name}」のキー（{}）が未設定です",
                                entry.key_name
                            ),
                        );
                        let payload = VoiceProbeResultPayload {
                            kind: "voice_probe_result",
                            name,
                            ok: false,
                            latency_ms: 0,
                            detected_protocol: String::new(),
                            endpoint: String::new(),
                            summary,
                        };
                        if let Ok(json) = serde_json::to_string(&payload) {
                            post_json_to_webview(&json);
                        }
                        return;
                    }
                }
            };

            let hwnd_raw = hwnd.0 as isize;
            let cfg_path_clone = cfg_path.clone();
            let maybe_rt = RUNTIME_HANDLE.with(|r| r.borrow().clone());
            if let Some(rt) = maybe_rt {
                rt.spawn(async move {
                    let preferred = VoiceProtocol::parse(&entry.protocol);
                    let payload = match probe_voice_provider(
                        &entry.base_url,
                        key.as_deref(),
                        &entry.model_id,
                        preferred,
                    )
                    .await
                    {
                        Ok(rep) => {
                            if let Ok(mut cfg) = SwoopConfig::load_or_default(&cfg_path_clone)
                                && let Some(item) = cfg
                                    .voice
                                    .providers
                                    .iter_mut()
                                    .find(|p| p.name.eq_ignore_ascii_case(&entry.name))
                            {
                                item.detected_protocol = Some(rep.detected_protocol.clone());
                                item.detected_endpoint = Some(rep.endpoint.clone());
                                let _ = cfg.save(&cfg_path_clone);
                            }
                            VoiceProbeResultPayload {
                                kind: "voice_probe_result",
                                name: entry.name.clone(),
                                ok: true,
                                latency_ms: rep.latency_ms,
                                detected_protocol: rep.detected_protocol.clone(),
                                endpoint: rep.endpoint.clone(),
                                summary: localized_msg(
                                    lang,
                                    &format!(
                                        "语音模型「{}」可用 · 协议 {} · {} ms",
                                        entry.name, rep.detected_protocol, rep.latency_ms
                                    ),
                                    &format!(
                                        "Voice model '{}' ready · {} · {} ms",
                                        entry.name, rep.detected_protocol, rep.latency_ms
                                    ),
                                    &format!(
                                        "語音模型「{}」可用 · 協定 {} · {} ms",
                                        entry.name, rep.detected_protocol, rep.latency_ms
                                    ),
                                    &format!(
                                        "音声モデル「{}」接続成功 · {} · {} ms",
                                        entry.name, rep.detected_protocol, rep.latency_ms
                                    ),
                                ),
                            }
                        }
                        Err(err) => VoiceProbeResultPayload {
                            kind: "voice_probe_result",
                            name: entry.name.clone(),
                            ok: false,
                            latency_ms: 0,
                            detected_protocol: String::new(),
                            endpoint: String::new(),
                            summary: localized_msg(
                                lang,
                                &format!("语音模型「{}」探测失败：{err}", entry.name),
                                &format!("Voice probe failed for '{}': {err}", entry.name),
                                &format!("語音模型「{}」探測失敗：{err}", entry.name),
                                &format!("音声モデル「{}」テスト失敗：{err}", entry.name),
                            ),
                        },
                    };
                    if let Ok(json) = serde_json::to_string(&payload) {
                        enqueue_async_json(hwnd_raw, json);
                    }
                });
            }
        }
        UiMessage::TestMicrophone => {
            let hwnd_raw = hwnd.0 as isize;
            let maybe_rt = RUNTIME_HANDLE.with(|r| r.borrow().clone());
            if let Some(rt) = maybe_rt {
                rt.spawn(async move {
                    let res = tokio::task::spawn_blocking(|| measure_default_mic_rms(700)).await;
                    let payload = match res {
                        Ok(Ok((mic_name, rms))) => {
                            let pct = (rms * 400.0).clamp(0.0, 100.0);
                            MicTestResultPayload {
                                kind: "mic_test_result",
                                ok: true,
                                rms,
                                summary: localized_msg(
                                    lang,
                                    &format!(
                                        "麦克风「{mic_name}」正常 · 电平 {pct:.0}%（RMS {rms:.4}）"
                                    ),
                                    &format!(
                                        "Mic '{mic_name}' active · level {pct:.0}% (RMS {rms:.4})"
                                    ),
                                    &format!(
                                        "麥克風「{mic_name}」正常 · 電平 {pct:.0}%（RMS {rms:.4}）"
                                    ),
                                    &format!(
                                        "マイク「{mic_name}」正常 · レベル {pct:.0}%（RMS {rms:.4}）"
                                    ),
                                ),
                            }
                        }
                        Ok(Err(err)) => MicTestResultPayload {
                            kind: "mic_test_result",
                            ok: false,
                            rms: 0.0,
                            summary: localized_msg(
                                lang,
                                &format!("麦克风检测失败：{err}"),
                                &format!("Microphone test failed: {err}"),
                                &format!("麥克風偵測失敗：{err}"),
                                &format!("マイクテスト失敗：{err}"),
                            ),
                        },
                        Err(err) => MicTestResultPayload {
                            kind: "mic_test_result",
                            ok: false,
                            rms: 0.0,
                            summary: format!("Mic task error: {err}"),
                        },
                    };
                    if let Ok(json) = serde_json::to_string(&payload) {
                        enqueue_async_json(hwnd_raw, json);
                    }
                });
            }
        }
        UiMessage::SavePolicy {
            denied_processes,
            confirm_title_keywords,
            confirm_tool_patterns,
            max_steps_per_task,
            max_session_cost_usd,
        } => {
            let mut cfg = current_cfg;
            cfg.policy = StoredPolicyConfig {
                denied_processes,
                confirm_title_keywords,
                confirm_tool_patterns,
                max_steps_per_task: max_steps_per_task.clamp(1, 500),
                max_session_cost_usd,
            };
            if cfg.save(&cfg_path).is_ok() {
                send_toast(
                    "success",
                    localized_msg(
                        lang,
                        "安全策略已保存并立即生效",
                        "Safety policy saved and active.",
                        "安全策略已儲存並立即生效",
                        "安全ポリシーを保存しました",
                    ),
                );
            }
            push_state_sync();
        }
        UiMessage::SavePreferences {
            language,
            theme,
            default_dry_run,
            jpeg_quality,
        } => {
            let mut cfg = current_cfg;
            if let Some(l) = language {
                cfg.language = l;
            }
            if let Some(t) = theme {
                cfg.theme = t;
            }
            if let Some(d) = default_dry_run {
                cfg.default_dry_run = d;
            }
            if let Some(q) = jpeg_quality {
                cfg.jpeg_quality = q.clamp(50, 95);
            }
            if cfg.save(&cfg_path).is_ok() {
                let next_lang = resolve_language(&cfg.language);
                let next_theme = resolve_theme(&cfg.theme);
                sync_theme_and_lang(next_lang, next_theme);
                notify_prefs_changed();
                send_toast(
                    "success",
                    localized_msg(
                        next_lang,
                        "偏好设置已即时生效",
                        "Preferences updated.",
                        "偏好設定已即時生效",
                        "設定を反映しました",
                    ),
                );
            }
        }
        UiMessage::OpenDir { target } => {
            let path = match target.as_str() {
                "logs" => data_dir.join("logs"),
                "skills" => data_dir.join("skills"),
                _ => data_dir,
            };
            let _ = std::fs::create_dir_all(&path);
            let _ = std::process::Command::new("explorer.exe").arg(path).spawn();
        }
        UiMessage::OpenCommandPalette => {
            BALL_HWND.with(|b| {
                if let Some(ball) = *b.borrow() {
                    command_box::toggle_command_box(ball);
                }
            });
        }
        UiMessage::ResetBallPosition => {
            win_ui::reset_ball_position();
            send_toast(
                "success",
                localized_msg(
                    lang,
                    "已重置桌面悬浮球至默认位置",
                    "Floating ball position reset to default.",
                    "已重設桌面懸浮球至預設位置",
                    "フローティングボールの位置をリセットしました",
                ),
            );
        }
        UiMessage::WindowDrag => unsafe {
            let _ = ReleaseCapture();
            let _ = SendMessageW(
                hwnd,
                WM_NCLBUTTONDOWN,
                Some(WPARAM(HTCAPTION as usize)),
                Some(cursor_screen_lparam()),
            );
        },
        UiMessage::WindowResize { edge } => {
            let ht = match edge.as_str() {
                "n" => HTTOP,
                "s" => HTBOTTOM,
                "e" => HTRIGHT,
                "w" => HTLEFT,
                "ne" => HTTOPRIGHT,
                "nw" => HTTOPLEFT,
                "se" => HTBOTTOMRIGHT,
                "sw" => HTBOTTOMLEFT,
                _ => return,
            };
            unsafe {
                let _ = ReleaseCapture();
                let _ = SendMessageW(
                    hwnd,
                    WM_NCLBUTTONDOWN,
                    Some(WPARAM(ht as usize)),
                    Some(cursor_screen_lparam()),
                );
            }
        }
        UiMessage::WindowMinimize => unsafe {
            let _ = ShowWindow(hwnd, SW_MINIMIZE);
        },
        UiMessage::WindowToggleMaximize => unsafe {
            if IsZoomed(hwnd).as_bool() {
                let _ = ShowWindow(hwnd, SW_RESTORE);
            } else {
                let _ = ShowWindow(hwnd, SW_MAXIMIZE);
            }
        },
        UiMessage::WindowClose => unsafe {
            let _ = ShowWindow(hwnd, SW_HIDE);
        },
    }
}

fn cursor_screen_lparam() -> LPARAM {
    let mut pt = POINT::default();
    unsafe {
        let _ = GetCursorPos(&mut pt);
    }
    let packed = ((pt.y as i16 as u16 as usize) << 16) | (pt.x as i16 as u16 as usize);
    LPARAM(packed as isize)
}

unsafe extern "system" fn control_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_FLUSH_OUTBOX => {
            flush_async_outbox();
            LRESULT(0)
        }
        WM_NCCALCSIZE => {
            if wparam.0 != 0 {
                unsafe {
                    if IsZoomed(hwnd).as_bool() {
                        let params = lparam.0 as *mut NCCALCSIZE_PARAMS;
                        if !params.is_null() {
                            let border_x =
                                GetSystemMetrics(SM_CXFRAME) + GetSystemMetrics(SM_CXPADDEDBORDER);
                            let border_y =
                                GetSystemMetrics(SM_CYFRAME) + GetSystemMetrics(SM_CXPADDEDBORDER);
                            (*params).rgrc[0].left += border_x;
                            (*params).rgrc[0].top += border_y;
                            (*params).rgrc[0].right -= border_x;
                            (*params).rgrc[0].bottom -= border_y;
                        }
                    }
                }
                return LRESULT(0);
            }
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
        WM_GETMINMAXINFO => {
            let mmi = lparam.0 as *mut MINMAXINFO;
            if !mmi.is_null() {
                unsafe {
                    let sw = GetSystemMetrics(SM_CXSCREEN).max(860);
                    let sh = GetSystemMetrics(SM_CYSCREEN).max(560);
                    (*mmi).ptMinTrackSize = POINT {
                        x: scale_dip(MIN_W_DIP).min((sw * 85) / 100),
                        y: scale_dip(MIN_H_DIP).min((sh * 85) / 100),
                    };
                }
            }
            LRESULT(0)
        }
        WM_SIZE => {
            WEBVIEW_CTRL.with(|c| {
                if let Some(ctrl) = c.borrow().as_ref() {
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
            let zoomed = unsafe { IsZoomed(hwnd).as_bool() };
            let msg_json = format!(r#"{{"type":"window_state","maximized":{zoomed}}}"#);
            post_json_to_webview(&msg_json);
            LRESULT(0)
        }
        WM_CLOSE => {
            // Hide instead of destroying or exiting: floating ball & system tray stay alive!
            unsafe {
                let _ = ShowWindow(hwnd, SW_HIDE);
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            WEBVIEW_CTRL.with(|c| *c.borrow_mut() = None);
            CONTROL_HWND.with(|c| *c.borrow_mut() = None);
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}
