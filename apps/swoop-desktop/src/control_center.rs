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
use swoop_models::{
    chatgpt_oauth_status, clear_chatgpt_oauth, ensure_fresh_oauth_token,
    login_chatgpt_oauth_with_url, probe_protocol,
};
use swoop_storage::{
    McpServerEntry, OFFICIAL_WEBSITE_URL, ProviderEntry, SqliteStore, StoredPolicyConfig,
    SwoopConfig, VoiceProviderEntry, default_data_dir, default_secret_vault, resolve_secret,
};
use swoop_telemetry::{read_recent_audit_events, read_session_audit_events};
use swoop_tools::{
    SkillDefinition, builtin_skills, custom_skill_ids, delete_custom_skill, load_skills,
    probe_mcp_server, sanitize_skill_id, save_custom_skill,
};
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
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, GetClientRect, GetCursorPos, GetSystemMetrics, HTBOTTOM,
    HTBOTTOMLEFT, HTBOTTOMRIGHT, HTCAPTION, HTLEFT, HTRIGHT, HTTOP, HTTOPLEFT, HTTOPRIGHT,
    IDC_ARROW, IsZoomed, LoadCursorW, MINMAXINFO, NCCALCSIZE_PARAMS, PostMessageW,
    RegisterClassExW, SM_CXFRAME, SM_CXPADDEDBORDER, SM_CXSCREEN, SM_CYFRAME, SM_CYSCREEN, SW_HIDE,
    SW_MAXIMIZE, SW_MINIMIZE, SW_RESTORE, SW_SHOW, SW_SHOWNORMAL, SWP_FRAMECHANGED, SWP_NOACTIVATE,
    SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SendMessageW, SetForegroundWindow, SetWindowPos,
    SetWindowTextW, ShowWindow, WM_APP, WM_CLOSE, WM_DESTROY, WM_GETMINMAXINFO, WM_NCCALCSIZE,
    WM_NCLBUTTONDOWN, WM_SIZE, WNDCLASSEXW, WS_OVERLAPPEDWINDOW, WS_VISIBLE,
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
    #[serde(rename = "login_chatgpt_oauth")]
    LoginChatGptOAuth {
        name: String,
        base_url: Option<String>,
        model_id: Option<String>,
        key_name: Option<String>,
    },
    #[serde(rename = "logout_chatgpt_oauth")]
    LogoutChatGptOAuth {
        name: String,
    },
    SaveVoiceSettings {
        engine: Option<String>,
        mode: Option<String>,
        language: Option<String>,
        microphone: Option<String>,
        live_collaboration: Option<bool>,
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
    SaveMcpServer {
        name: String,
        transport: String,
        enabled: bool,
        command: String,
        args: Vec<String>,
        env: std::collections::BTreeMap<String, String>,
        url: String,
        token_key_name: String,
        bearer_token: Option<String>,
        timeout_secs: Option<u64>,
    },
    ToggleMcpServer {
        name: String,
        enabled: bool,
    },
    DeleteMcpServer {
        name: String,
    },
    ImportMcpJson {
        raw_json: String,
    },
    ProbeMcpServer {
        name: String,
    },
    SaveSkill {
        id: String,
        name: String,
        description: String,
        triggers: Vec<String>,
        steps: Vec<String>,
        preferred_tools: Vec<String>,
        require_confirmation: bool,
    },
    DeleteSkill {
        id: String,
    },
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
        default_teach_mode: Option<bool>,
        voice_hotkey: Option<String>,
        cancel_hotkey: Option<String>,
        onboarding_completed: Option<bool>,
        jpeg_quality: Option<u8>,
        auto_check_updates: Option<bool>,
    },
    CheckForUpdates {
        silent: Option<bool>,
    },
    OpenExternalUrl {
        url: String,
    },
    OpenDir {
        target: String,
    },
    GetSessionDetail {
        session_id: String,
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
    default_teach_mode: bool,
    voice_hotkey: String,
    cancel_hotkey: String,
    onboarding_completed: bool,
    jpeg_quality: u8,
    auto_check_updates: bool,
    update_check_url: String,
    website_url: &'static str,
    data_dir: String,
    log_dir: String,
    today_cost_usd: f64,
    total_cost_usd: f64,
    providers: Vec<ProviderView>,
    voice: VoiceStateView,
    mcp_servers: Vec<McpServerView>,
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
    oauth_email: Option<String>,
    oauth_plan: Option<String>,
}

#[derive(Debug, Serialize)]
struct VoiceStateView {
    engine: String,
    mode: String,
    language: String,
    microphone: String,
    live_collaboration: bool,
    live_available: bool,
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
struct McpServerView {
    name: String,
    transport: String,
    enabled: bool,
    command: String,
    args: Vec<String>,
    env: std::collections::BTreeMap<String, String>,
    url: String,
    token_key_name: String,
    token_ready: bool,
    timeout_secs: u64,
}

#[derive(Debug, Serialize)]
struct McpProbeResultPayload {
    #[serde(rename = "type")]
    kind: &'static str,
    name: String,
    ok: bool,
    latency_ms: u64,
    protocol_version: String,
    server_title: String,
    tool_names: Vec<String>,
    summary: String,
}

#[derive(Debug, Serialize)]
struct SkillView {
    id: String,
    name: String,
    description: String,
    triggers: Vec<String>,
    steps: Vec<String>,
    preferred_tools: Vec<String>,
    require_confirmation: bool,
    is_builtin: bool,
    is_custom: bool,
}

#[derive(Debug, Serialize)]
struct SessionView {
    id: String,
    date_key: String,
    created_at: String,
    instruction: String,
    summary: String,
    final_state: String,
    steps_taken: u32,
    total_cost_usd: f64,
}

#[derive(Debug, Serialize)]
struct SessionDetailEventView {
    timestamp: String,
    category: String,
    summary: String,
    target_app: Option<String>,
    cost_usd: Option<f64>,
}

#[derive(Debug, Serialize)]
struct SessionDetailPayload {
    #[serde(rename = "type")]
    kind: &'static str,
    session_id: String,
    events: Vec<SessionDetailEventView>,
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
struct UpdateCheckResultPayload {
    #[serde(rename = "type")]
    kind: &'static str,
    ok: bool,
    silent: bool,
    current_version: String,
    latest_version: String,
    has_update: bool,
    mandatory: bool,
    pub_date: String,
    release_notes: String,
    download_url: String,
    release_page: String,
    changelog_url: String,
    filename: Option<String>,
    sha256: Option<String>,
    size_bytes: Option<u64>,
    summary: String,
}

#[derive(Debug, Serialize)]
struct OAuthAuthUrlPayload {
    #[serde(rename = "type")]
    kind: &'static str,
    name: String,
    url: String,
}

#[derive(Debug, Serialize)]
struct OAuthLoginResultPayload {
    #[serde(rename = "type")]
    kind: &'static str,
    name: String,
    ok: bool,
    email: Option<String>,
    plan_type: Option<String>,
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

fn invalidate_mcp() {
    if let Some(rt) = RUNTIME_HANDLE.with(|r| r.borrow().clone()) {
        win_ui::invalidate_mcp_cache(&rt);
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
        .and_then(|s| s.recent_sessions(500))
        .unwrap_or_default();
    let today_local = chrono::Local::now().date_naive();
    let today_cost_usd: f64 = all_recent_sessions
        .iter()
        .filter(|s| s.created_at.with_timezone(&chrono::Local).date_naive() == today_local)
        .map(|s| s.total_cost_usd)
        .sum();
    let total_cost_usd: f64 = all_recent_sessions.iter().map(|s| s.total_cost_usd).sum();
    let sessions: Vec<_> = all_recent_sessions.into_iter().take(500).collect();
    let skills_dir = data_dir.join("skills");
    let skills = load_skills(&skills_dir).unwrap_or_default();
    let custom_ids = custom_skill_ids(&skills_dir);
    let builtin_ids: std::collections::HashSet<String> =
        builtin_skills().into_iter().map(|s| s.id).collect();
    let audit_events = read_recent_audit_events(&log_dir, 200);

    let providers = config
        .providers
        .iter()
        .map(|p| {
            let is_oauth = p.protocol.eq_ignore_ascii_case("chatgpt_oauth");
            let is_local = p.protocol.eq_ignore_ascii_case("ollama") || is_local_url(&p.base_url);
            let (key_ready, oauth_email, oauth_plan) = if is_oauth {
                let st = chatgpt_oauth_status(vault.as_ref(), &p.key_name);
                (st.logged_in, st.email, st.plan_type)
            } else {
                (
                    is_local || resolve_secret(vault.as_ref(), &p.key_name).is_some(),
                    None,
                    None,
                )
            };
            ProviderView {
                name: p.name.clone(),
                protocol: p.protocol.clone(),
                base_url: p.base_url.clone(),
                model_id: p.model_id.clone(),
                key_name: p.key_name.clone(),
                is_active: p.name.eq_ignore_ascii_case(&config.active_provider),
                is_local,
                key_ready,
                oauth_email,
                oauth_plan,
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
        default_teach_mode: config.default_teach_mode,
        voice_hotkey: config.voice_hotkey.clone(),
        cancel_hotkey: config.cancel_hotkey.clone(),
        onboarding_completed: config.onboarding_completed,
        jpeg_quality: config.jpeg_quality,
        auto_check_updates: config.auto_check_updates,
        update_check_url: config.update_check_url.clone(),
        website_url: OFFICIAL_WEBSITE_URL,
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
            live_collaboration: config.voice.live_collaboration,
            live_available: crate::live_collaboration::supports_live(&config.voice),
            active_provider: config.voice.active_provider.clone(),
            system_speech_available: sys_speech.available,
            system_speech_summary: sys_speech.summary.clone(),
            microphones,
            providers: voice_providers,
        },
        mcp_servers: config
            .mcp_servers
            .iter()
            .map(|m| {
                let token_ready = m.token_key_name.trim().is_empty()
                    || resolve_secret(vault.as_ref(), m.token_key_name.trim()).is_some();
                McpServerView {
                    name: m.name.clone(),
                    transport: m.transport.clone(),
                    enabled: m.enabled,
                    command: m.command.clone(),
                    args: m.args.clone(),
                    env: m.env.clone(),
                    url: m.url.clone(),
                    token_key_name: m.token_key_name.clone(),
                    token_ready,
                    timeout_secs: m.timeout_secs,
                }
            })
            .collect(),
        skills: skills
            .into_iter()
            .map(|s| {
                let is_builtin = builtin_ids.contains(&s.id);
                let is_custom = custom_ids.contains(&s.id);
                SkillView {
                    id: s.id,
                    name: s.name,
                    description: s.description,
                    triggers: s.triggers,
                    steps: s.steps,
                    preferred_tools: s.preferred_tools,
                    require_confirmation: s.require_confirmation,
                    is_builtin,
                    is_custom,
                }
            })
            .collect(),
        policy: config.policy,
        sessions: sessions
            .into_iter()
            .map(|s| {
                let local_dt = s.created_at.with_timezone(&chrono::Local);
                SessionView {
                    id: s.id.to_string(),
                    date_key: local_dt.format("%Y-%m-%d").to_string(),
                    created_at: local_dt.format("%m-%d %H:%M").to_string(),
                    instruction: s.instruction,
                    summary: s.summary,
                    final_state: s.final_state,
                    steps_taken: s.steps_taken,
                    total_cost_usd: s.total_cost_usd,
                }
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
        UiMessage::Ready => {
            push_state_sync();
        }
        UiMessage::Refresh => {
            notify_prefs_changed();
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
            let preserved_coord_space = cfg
                .providers
                .iter()
                .find(|p| {
                    p.name.eq_ignore_ascii_case(&clean_name)
                        && p.base_url == clean_url
                        && p.model_id == clean_model
                })
                .and_then(|p| p.coordinate_space.clone());
            let entry = ProviderEntry {
                name: clean_name.clone(),
                protocol: protocol.trim().to_string(),
                base_url: clean_url,
                model_id: clean_model,
                key_name: clean_key_name.clone(),
                coordinate_space: preserved_coord_space,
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
            let is_oauth = entry.protocol.eq_ignore_ascii_case("chatgpt_oauth");
            let static_key = if is_oauth {
                None
            } else if entry.protocol.eq_ignore_ascii_case("ollama") || is_local_url(&entry.base_url)
            {
                Some(
                    resolve_secret(vault.as_ref(), &entry.key_name)
                        .unwrap_or_else(|| "local".into()),
                )
            } else {
                match resolve_secret(vault.as_ref(), &entry.key_name) {
                    Some(k) => Some(k),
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
            let vault_clone = vault.clone();
            let maybe_rt = RUNTIME_HANDLE.with(|r| r.borrow().clone());
            if let Some(rt) = maybe_rt {
                rt.spawn(async move {
                    let key = if is_oauth {
                        match ensure_fresh_oauth_token(vault_clone.as_ref(), &entry.key_name).await
                        {
                            Ok(creds) => creds.access_token,
                            Err(err) => {
                                let payload = ProbeResultPayload {
                                    kind: "probe_result",
                                    name: entry.name.clone(),
                                    ok: false,
                                    latency_ms: 0,
                                    detected_protocol: String::new(),
                                    supports_vision: false,
                                    supports_tools: false,
                                    summary: localized_msg(
                                        lang,
                                        &format!(
                                            "「{}」未完成 ChatGPT 登录授权：{err}",
                                            entry.name
                                        ),
                                        &format!(
                                            "'{}' ChatGPT OAuth not authorized: {err}",
                                            entry.name
                                        ),
                                        &format!(
                                            "「{}」尚未完成 ChatGPT 登入授權：{err}",
                                            entry.name
                                        ),
                                        &format!("「{}」ChatGPT 認証未完了：{err}", entry.name),
                                    ),
                                };
                                if let Ok(json) = serde_json::to_string(&payload) {
                                    enqueue_async_json(hwnd_raw, json);
                                }
                                return;
                            }
                        }
                    } else {
                        static_key.unwrap_or_default()
                    };

                    let payload = match probe_protocol(
                        &entry.base_url,
                        &key,
                        &entry.model_id,
                        &entry.protocol,
                    )
                    .await
                    {
                        Ok(rep) => {
                            let cfg_path = default_data_dir().join("config.toml");
                            if let Ok(mut cfg) = SwoopConfig::load_or_default(&cfg_path)
                                && let Some(saved) = cfg
                                    .providers
                                    .iter_mut()
                                    .find(|p| p.name.eq_ignore_ascii_case(&entry.name))
                            {
                                saved.coordinate_space =
                                    Some(rep.detected_coordinate_space.clone());
                                let _ = cfg.save(&cfg_path);
                            }
                            ProbeResultPayload {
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
                                        "「{}」识图与坐标校准通过 · {} · {} · {} ms",
                                        entry.name,
                                        rep.detected_protocol,
                                        rep.detected_coordinate_space,
                                        rep.latency_ms
                                    ),
                                    &format!(
                                        "'{}' vision & coordinates verified · {} · {} · {} ms",
                                        entry.name,
                                        rep.detected_protocol,
                                        rep.detected_coordinate_space,
                                        rep.latency_ms
                                    ),
                                    &format!(
                                        "「{}」辨識圖片及座標校準通過 · {} · {} · {} ms",
                                        entry.name,
                                        rep.detected_protocol,
                                        rep.detected_coordinate_space,
                                        rep.latency_ms
                                    ),
                                    &format!(
                                        "「{}」接続・座標校正成功 · {} · {} · {} ms",
                                        entry.name,
                                        rep.detected_protocol,
                                        rep.detected_coordinate_space,
                                        rep.latency_ms
                                    ),
                                ),
                            }
                        }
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
        UiMessage::LoginChatGptOAuth {
            name,
            base_url,
            model_id,
            key_name,
        } => {
            let clean_name = if name.trim().is_empty() {
                "chatgpt".to_string()
            } else {
                name.trim().to_string()
            };
            let clean_url = base_url
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("https://api.openai.com/v1")
                .to_string();
            let clean_model = model_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("gpt-4.1")
                .to_string();
            let clean_key_name = key_name
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| {
                    format!(
                        "SWOOP_CHATGPT_OAUTH_{}",
                        clean_name.to_uppercase().replace('-', "_")
                    )
                });

            let mut cfg = current_cfg;
            let entry = ProviderEntry {
                name: clean_name.clone(),
                protocol: "chatgpt_oauth".to_string(),
                base_url: clean_url,
                model_id: clean_model,
                key_name: clean_key_name.clone(),
                coordinate_space: None,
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
            let _ = cfg.save(&cfg_path);
            push_state_sync();

            let hwnd_raw = hwnd.0 as isize;
            let vault_clone = vault.clone();
            let maybe_rt = RUNTIME_HANDLE.with(|r| r.borrow().clone());
            if let Some(rt) = maybe_rt {
                rt.spawn(async move {
                    let url_name = clean_name.clone();
                    let res = login_chatgpt_oauth_with_url(
                        vault_clone,
                        &clean_key_name,
                        move |auth_url| {
                            let url_payload = OAuthAuthUrlPayload {
                                kind: "oauth_auth_url",
                                name: url_name,
                                url: auth_url.to_string(),
                            };
                            if let Ok(json) = serde_json::to_string(&url_payload) {
                                enqueue_async_json(hwnd_raw, json);
                            }
                        },
                        open_url_in_default_browser,
                        std::time::Duration::from_secs(180),
                    )
                    .await;
                    let payload = match res {
                        Ok(creds) => {
                            let who = creds.email.clone().unwrap_or_else(|| clean_name.clone());
                            OAuthLoginResultPayload {
                                kind: "oauth_login_result",
                                name: clean_name.clone(),
                                ok: true,
                                email: creds.email,
                                plan_type: creds.plan_type,
                                summary: localized_msg(
                                    lang,
                                    &format!(
                                        "ChatGPT 账号「{who}」授权成功，Token 已 DPAPI 加密保存"
                                    ),
                                    &format!(
                                        "ChatGPT account '{who}' authorized and sealed in DPAPI."
                                    ),
                                    &format!(
                                        "ChatGPT 帳號「{who}」授權成功，Token 已 DPAPI 加密保存"
                                    ),
                                    &format!("ChatGPT アカウント「{who}」の認証が完了しました"),
                                ),
                            }
                        }
                        Err(err) => OAuthLoginResultPayload {
                            kind: "oauth_login_result",
                            name: clean_name,
                            ok: false,
                            email: None,
                            plan_type: None,
                            summary: localized_msg(
                                lang,
                                &format!("ChatGPT 授权未完成：{err}"),
                                &format!("ChatGPT login failed: {err}"),
                                &format!("ChatGPT 授權未完成：{err}"),
                                &format!("ChatGPT 認証に失敗しました：{err}"),
                            ),
                        },
                    };
                    if let Ok(json) = serde_json::to_string(&payload) {
                        enqueue_async_json(hwnd_raw, json);
                    }
                });
            }
        }
        UiMessage::LogoutChatGptOAuth { name } => {
            if let Some(entry) = current_cfg.find_provider(Some(&name)) {
                let _ = clear_chatgpt_oauth(vault.as_ref(), &entry.key_name);
                send_toast(
                    "info",
                    localized_msg(
                        lang,
                        &format!("已清除「{name}」的 ChatGPT OAuth 授权凭据"),
                        &format!("Signed out of ChatGPT OAuth for '{name}'."),
                        &format!("已清除「{name}」的 ChatGPT OAuth 授權憑證"),
                        &format!("「{name}」の ChatGPT OAuth 認証を解除しました"),
                    ),
                );
                notify_prefs_changed();
                push_state_sync();
            }
        }
        UiMessage::SaveVoiceSettings {
            engine,
            mode,
            language,
            microphone,
            live_collaboration,
        } => {
            let mut cfg = current_cfg;
            let stop_live = live_collaboration == Some(false)
                || engine
                    .as_ref()
                    .is_some_and(|value| *value != cfg.voice.engine)
                || mode.as_ref().is_some_and(|value| *value != cfg.voice.mode)
                || microphone
                    .as_ref()
                    .is_some_and(|value| *value != cfg.voice.microphone)
                || language
                    .as_ref()
                    .is_some_and(|value| *value != cfg.voice.language);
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
            if let Some(enabled) = live_collaboration {
                cfg.voice.live_collaboration =
                    enabled && crate::live_collaboration::supports_live(&cfg.voice);
            }
            if !crate::live_collaboration::supports_live(&cfg.voice) {
                cfg.voice.live_collaboration = false;
            }
            if cfg.save(&cfg_path).is_ok() {
                if stop_live {
                    crate::live_collaboration::stop_for_voice_settings_change();
                }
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
                let changed = !cfg.voice.active_provider.eq_ignore_ascii_case(&name);
                if changed {
                    cfg.voice.live_collaboration = false;
                }
                cfg.voice.active_provider = name.clone();
                cfg.voice.engine = "model".into();
                if cfg.save(&cfg_path).is_ok() {
                    if changed {
                        crate::live_collaboration::stop_for_voice_settings_change();
                    }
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
            let active_endpoint_changed = cfg.voice.find_provider(None).is_some_and(|active| {
                active.name.eq_ignore_ascii_case(&clean_name)
                    && (active.base_url != entry.base_url
                        || active.effective_protocol() != entry.effective_protocol())
            });
            if active_endpoint_changed {
                cfg.voice.live_collaboration = false;
                crate::live_collaboration::stop_for_voice_settings_change();
            }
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
                cfg.voice.live_collaboration = false;
                if let Some(first) = cfg.voice.providers.first() {
                    cfg.voice.active_provider = first.name.clone();
                } else {
                    cfg.voice.active_provider.clear();
                    // Fall back cleanly to zero-config system built-in speech recognition.
                    cfg.voice.engine = "system".into();
                }
            }
            if cfg.save(&cfg_path).is_ok() {
                if was_active {
                    crate::live_collaboration::stop_for_voice_settings_change();
                }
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
            default_teach_mode,
            voice_hotkey,
            cancel_hotkey,
            onboarding_completed,
            jpeg_quality,
            auto_check_updates,
        } => {
            let mut cfg = current_cfg;
            if let Some(l) = language {
                cfg.language = l;
            }
            if let Some(t) = theme {
                cfg.theme = t;
            }
            if let Some(tm) = default_teach_mode {
                cfg.default_teach_mode = tm;
            }
            if let Some(key) = voice_hotkey
                && matches!(key.as_str(), "F8" | "F9" | "F10" | "F11" | "F12")
            {
                cfg.voice_hotkey = key;
                win_ui::set_voice_hotkey(&cfg.voice_hotkey);
            }
            if let Some(key) = cancel_hotkey
                && matches!(key.as_str(), "ESC" | "PAUSE")
            {
                cfg.cancel_hotkey = key;
                swoop_platform::win::hook::set_cancel_hotkey(&cfg.cancel_hotkey);
            }
            if let Some(ob) = onboarding_completed {
                cfg.onboarding_completed = ob;
            }
            if let Some(q) = jpeg_quality {
                cfg.jpeg_quality = q.clamp(50, 95);
            }
            if let Some(auto_upd) = auto_check_updates {
                cfg.auto_check_updates = auto_upd;
            }
            if cfg.save(&cfg_path).is_ok() {
                let next_lang = resolve_language(&cfg.language);
                let next_theme = resolve_theme(&cfg.theme);
                sync_theme_and_lang(next_lang, next_theme);
                notify_prefs_changed();
                push_state_sync();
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
        UiMessage::SaveMcpServer {
            name,
            transport,
            enabled,
            command,
            args,
            env,
            url,
            token_key_name,
            bearer_token,
            timeout_secs,
        } => {
            let mut config = current_cfg;
            let clean_name = name.trim().to_string();
            let clean_transport = match transport.trim().to_ascii_lowercase().as_str() {
                "http" | "https" => "http".to_string(),
                _ => "stdio".to_string(),
            };
            let clean_cmd = command.trim().to_string();
            let clean_url = url.trim().to_string();
            if clean_name.is_empty()
                || (clean_transport == "stdio" && clean_cmd.is_empty())
                || (clean_transport == "http" && clean_url.is_empty())
            {
                send_toast(
                    "error",
                    localized_msg(
                        lang,
                        "请填写完整的 MCP 名称及命令/地址",
                        "Please fill in the MCP server name and command or URL.",
                        "請填寫完整的 MCP 名稱及指令/位址",
                        "MCP サーバー名とコマンドまたは URL を入力してください",
                    ),
                );
                return;
            }
            let clean_key_name = if !token_key_name.trim().is_empty() {
                token_key_name.trim().to_string()
            } else if bearer_token.as_ref().is_some_and(|t| !t.trim().is_empty()) {
                format!(
                    "SWOOP_MCP_TOKEN_{}",
                    clean_name
                        .chars()
                        .map(|c| if c.is_ascii_alphanumeric() {
                            c.to_ascii_uppercase()
                        } else {
                            '_'
                        })
                        .collect::<String>()
                )
            } else {
                String::new()
            };
            if let Some(secret) = bearer_token
                && !secret.trim().is_empty()
                && !clean_key_name.is_empty()
                && let Err(err) = vault.set_secret(&clean_key_name, secret.trim())
            {
                send_toast("error", format!("保存 MCP Token 失败：{err}"));
                return;
            }
            let entry = McpServerEntry {
                name: clean_name.clone(),
                transport: clean_transport,
                enabled,
                command: clean_cmd,
                args,
                env,
                url: clean_url,
                token_key_name: clean_key_name,
                timeout_secs: timeout_secs.unwrap_or(20).clamp(3, 120),
            };
            if let Some(existing) = config
                .mcp_servers
                .iter_mut()
                .find(|m| m.name.eq_ignore_ascii_case(&clean_name))
            {
                *existing = entry;
            } else {
                config.mcp_servers.push(entry);
            }
            if let Err(err) = config.save(&cfg_path) {
                send_toast("error", format!("保存 MCP 配置失败：{err}"));
                return;
            }
            invalidate_mcp();
            push_state_sync();
            send_toast(
                "success",
                localized_msg(
                    lang,
                    &format!("已保存 MCP 服务器「{clean_name}」"),
                    &format!("Saved MCP server '{clean_name}'."),
                    &format!("已儲存 MCP 伺服器「{clean_name}」"),
                    &format!("MCP サーバー「{clean_name}」を保存しました"),
                ),
            );
        }
        UiMessage::ToggleMcpServer { name, enabled } => {
            let mut config = current_cfg;
            if let Some(existing) = config
                .mcp_servers
                .iter_mut()
                .find(|m| m.name.eq_ignore_ascii_case(&name))
            {
                existing.enabled = enabled;
                if let Err(err) = config.save(&cfg_path) {
                    send_toast("error", format!("更新 MCP 状态失败：{err}"));
                    return;
                }
                invalidate_mcp();
                push_state_sync();
            }
        }
        UiMessage::DeleteMcpServer { name } => {
            let mut config = current_cfg;
            let before = config.mcp_servers.len();
            config
                .mcp_servers
                .retain(|m| !m.name.eq_ignore_ascii_case(&name));
            if config.mcp_servers.len() != before {
                let _ = config.save(&cfg_path);
                invalidate_mcp();
                push_state_sync();
                send_toast(
                    "success",
                    localized_msg(
                        lang,
                        &format!("已删除 MCP 服务器「{name}」"),
                        &format!("Deleted MCP server '{name}'."),
                        &format!("已刪除 MCP 伺服器「{name}」"),
                        &format!("MCP サーバー「{name}」を削除しました"),
                    ),
                );
            }
        }
        UiMessage::ImportMcpJson { raw_json } => {
            let mut config = current_cfg;
            match McpServerEntry::parse_mcp_servers_json(&raw_json) {
                Ok(entries) => {
                    let count = entries.len();
                    for entry in entries {
                        config
                            .mcp_servers
                            .retain(|m| !m.name.eq_ignore_ascii_case(&entry.name));
                        config.mcp_servers.push(entry);
                    }
                    if let Err(err) = config.save(&cfg_path) {
                        send_toast("error", format!("保存导入的 MCP 配置失败：{err}"));
                        return;
                    }
                    invalidate_mcp();
                    push_state_sync();
                    send_toast(
                        "success",
                        localized_msg(
                            lang,
                            &format!("成功导入 {count} 个 MCP 服务器"),
                            &format!("Imported {count} MCP server(s)."),
                            &format!("成功匯入 {count} 個 MCP 伺服器"),
                            &format!("{count} 件の MCP サーバーをインポートしました"),
                        ),
                    );
                }
                Err(err) => {
                    send_toast("error", format!("MCP JSON 解析失败：{err}"));
                }
            }
        }
        UiMessage::ProbeMcpServer { name } => {
            let config = current_cfg;
            let hwnd_raw = hwnd.0 as isize;
            let Some(entry) = config
                .mcp_servers
                .iter()
                .find(|m| m.name.eq_ignore_ascii_case(&name))
                .cloned()
            else {
                send_toast("error", format!("未找到 MCP 服务器「{name}」"));
                return;
            };
            let spec = win_ui::mcp_entry_to_spec(&entry, vault.as_ref());
            let name_clone = entry.name.clone();
            let Some(runtime) = RUNTIME_HANDLE.with(|r| r.borrow().clone()) else {
                return;
            };
            runtime.spawn(async move {
                let payload = match probe_mcp_server(&spec).await {
                    Ok(summary) => {
                        let tool_cnt = summary.tool_names.len();
                        McpProbeResultPayload {
                            kind: "mcp_probe_result",
                            name: name_clone.clone(),
                            ok: true,
                            latency_ms: summary.latency_ms,
                            protocol_version: summary.protocol_version.clone(),
                            server_title: summary.server_title.clone(),
                            tool_names: summary.tool_names,
                            summary: format!(
                                "MCP「{}」连通成功（{} ms · 协议 {} · 发现 {} 个工具）",
                                summary.server_title,
                                summary.latency_ms,
                                summary.protocol_version,
                                tool_cnt
                            ),
                        }
                    }
                    Err(err) => McpProbeResultPayload {
                        kind: "mcp_probe_result",
                        name: name_clone.clone(),
                        ok: false,
                        latency_ms: 0,
                        protocol_version: String::new(),
                        server_title: name_clone.clone(),
                        tool_names: Vec::new(),
                        summary: format!("MCP「{name_clone}」连通失败：{err:#}"),
                    },
                };
                if let Ok(json) = serde_json::to_string(&payload) {
                    enqueue_async_json(hwnd_raw, json);
                }
            });
        }
        UiMessage::SaveSkill {
            id,
            name,
            description,
            triggers,
            steps,
            preferred_tools,
            require_confirmation,
        } => {
            let clean_name = name.trim().to_string();
            let clean_id = if id.trim().is_empty() {
                sanitize_skill_id(&clean_name)
            } else {
                sanitize_skill_id(&id)
            };
            let clean_steps: Vec<String> = steps
                .into_iter()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect();
            if clean_id.is_empty() || clean_name.is_empty() || clean_steps.is_empty() {
                send_toast(
                    "warn",
                    localized_msg(
                        lang,
                        "请填写 Skill ID（英文/数字）、名称以及至少一条执行步骤。",
                        "Skill ID (ASCII), name, and at least one step are required.",
                        "請填寫 Skill ID（英文/數字）、名稱及至少一條執行步驟。",
                        "Skill ID（英数字）・名前・1つ以上の手順を入力してください。",
                    ),
                );
                return;
            }
            let def = SkillDefinition {
                id: clean_id.clone(),
                name: clean_name.clone(),
                description: description.trim().to_string(),
                triggers: triggers
                    .into_iter()
                    .map(|t| t.trim().to_string())
                    .filter(|t| !t.is_empty())
                    .collect(),
                steps: clean_steps,
                preferred_tools: preferred_tools
                    .into_iter()
                    .map(|t| t.trim().to_string())
                    .filter(|t| !t.is_empty())
                    .collect(),
                require_confirmation,
            };
            let skills_dir = data_dir.join("skills");
            match save_custom_skill(&skills_dir, &def) {
                Ok(_) => {
                    push_state_sync();
                    send_toast(
                        "success",
                        localized_msg(
                            lang,
                            &format!("已保存 Skill「{clean_name}」（{clean_id}.toml）"),
                            &format!("Saved skill '{clean_name}' ({clean_id}.toml)."),
                            &format!("已儲存 Skill「{clean_name}」（{clean_id}.toml）"),
                            &format!("Skill「{clean_name}」（{clean_id}.toml）を保存しました"),
                        ),
                    );
                }
                Err(err) => {
                    send_toast(
                        "error",
                        localized_msg(
                            lang,
                            &format!("保存 Skill 失败：{err}"),
                            &format!("Failed to save skill: {err}"),
                            &format!("儲存 Skill 失敗：{err}"),
                            &format!("Skill の保存に失敗しました：{err}"),
                        ),
                    );
                }
            }
        }
        UiMessage::DeleteSkill { id } => {
            let clean_id = id.trim().to_string();
            let skills_dir = data_dir.join("skills");
            let is_builtin = builtin_skills()
                .iter()
                .any(|s| s.id.eq_ignore_ascii_case(&clean_id));
            match delete_custom_skill(&skills_dir, &clean_id) {
                Ok(true) => {
                    push_state_sync();
                    send_toast(
                        "success",
                        if is_builtin {
                            localized_msg(
                                lang,
                                &format!("已将内置 Skill「{clean_id}」恢复为默认模板"),
                                &format!("Restored built-in skill '{clean_id}' to default."),
                                &format!("已將內建 Skill「{clean_id}」還原為預設範本"),
                                &format!("組み込み Skill「{clean_id}」を既定に戻しました"),
                            )
                        } else {
                            localized_msg(
                                lang,
                                &format!("已删除 Skill「{clean_id}」"),
                                &format!("Deleted skill '{clean_id}'."),
                                &format!("已刪除 Skill「{clean_id}」"),
                                &format!("Skill「{clean_id}」を削除しました"),
                            )
                        },
                    );
                }
                Ok(false) => {
                    send_toast(
                        "info",
                        localized_msg(
                            lang,
                            "内置默认 Skill 不可删除，但可点击编辑进行自定义覆盖。",
                            "Built-in starter skills cannot be deleted, but you can edit them to override.",
                            "內建預設 Skill 不可刪除，但可點擊編輯進行自訂覆寫。",
                            "組み込み Skill は削除できませんが、編集して上書きできます。",
                        ),
                    );
                }
                Err(err) => {
                    send_toast("error", format!("Delete skill failed: {err}"));
                }
            }
        }
        UiMessage::CheckForUpdates { silent } => {
            let is_silent = silent.unwrap_or(false);
            let endpoint = current_cfg.update_check_url.clone();
            let lang_code = lang.code().to_string();
            let hwnd_raw = hwnd.0 as isize;
            let Some(runtime) = RUNTIME_HANDLE.with(|r| r.borrow().clone()) else {
                return;
            };
            runtime.spawn(async move {
                let current_ver = env!("CARGO_PKG_VERSION").to_string();
                let prefer_live = cfg!(feature = "live-webrtc");
                let payload = match swoop_core::updater::check_for_updates(
                    &endpoint,
                    &current_ver,
                    &lang_code,
                    prefer_live,
                )
                .await
                {
                    Ok(res) => {
                        let summary = if res.has_update {
                            localized_msg(
                                lang,
                                &format!("发现新版本 v{}，点击前往下载更新", res.latest_version),
                                &format!("New version v{} is available!", res.latest_version),
                                &format!("發現新版本 v{}，點擊前往下載更新", res.latest_version),
                                &format!("新しいバージョン v{} が利用可能です", res.latest_version),
                            )
                        } else {
                            localized_msg(
                                lang,
                                &format!("当前已是最新版本（v{}）", res.current_version),
                                &format!("You are up to date (v{}).", res.current_version),
                                &format!("目前已是最新版本（v{}）", res.current_version),
                                &format!(
                                    "最新バージョン（v{}）を使用しています",
                                    res.current_version
                                ),
                            )
                        };
                        UpdateCheckResultPayload {
                            kind: "update_check_result",
                            ok: true,
                            silent: is_silent,
                            current_version: res.current_version,
                            latest_version: res.latest_version,
                            has_update: res.has_update,
                            mandatory: res.mandatory,
                            pub_date: res.pub_date,
                            release_notes: res.release_notes,
                            download_url: res.download_url,
                            release_page: res.release_page,
                            changelog_url: res.changelog_url,
                            filename: res.filename,
                            sha256: res.sha256,
                            size_bytes: res.size_bytes,
                            summary,
                        }
                    }
                    Err(err) => UpdateCheckResultPayload {
                        kind: "update_check_result",
                        ok: false,
                        silent: is_silent,
                        current_version: current_ver.clone(),
                        latest_version: current_ver,
                        has_update: false,
                        mandatory: false,
                        pub_date: String::new(),
                        release_notes: String::new(),
                        download_url: format!("{OFFICIAL_WEBSITE_URL}/#download"),
                        release_page: format!("{OFFICIAL_WEBSITE_URL}/#download"),
                        changelog_url: format!("{OFFICIAL_WEBSITE_URL}/#changelog"),
                        filename: None,
                        sha256: None,
                        size_bytes: None,
                        summary: localized_msg(
                            lang,
                            &format!("检查更新失败：{err}"),
                            &format!("Update check failed: {err}"),
                            &format!("檢查更新失敗：{err}"),
                            &format!("更新の確認に失敗しました：{err}"),
                        ),
                    },
                };
                if let Ok(json) = serde_json::to_string(&payload) {
                    enqueue_async_json(hwnd_raw, json);
                }
            });
        }
        UiMessage::OpenExternalUrl { url } => {
            let trimmed = url.trim();
            if trimmed.starts_with("https://") {
                if let Err(err) = open_url_in_default_browser(trimmed) {
                    send_toast("error", format!("Failed to open URL: {err}"));
                }
            } else {
                send_toast("warn", "Blocked non-HTTPS external URL.".to_string());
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
        UiMessage::GetSessionDetail { session_id } => {
            let events = read_session_audit_events(data_dir.join("logs"), &session_id, 200)
                .into_iter()
                .map(|ev| SessionDetailEventView {
                    timestamp: ev
                        .timestamp
                        .with_timezone(&chrono::Local)
                        .format("%H:%M:%S")
                        .to_string(),
                    category: format!("{:?}", ev.category),
                    summary: ev.summary,
                    target_app: ev.target_app,
                    cost_usd: ev.cost_usd,
                })
                .collect();
            let payload = SessionDetailPayload {
                kind: "session_detail_result",
                session_id,
                events,
            };
            if let Ok(json) = serde_json::to_string(&payload) {
                post_json_to_webview(&json);
            }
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

fn open_url_in_default_browser(url: &str) -> anyhow::Result<()> {
    let url_owned = url.to_string();
    std::thread::spawn(move || -> anyhow::Result<()> {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        }
        let url_w: Vec<u16> = url_owned.encode_utf16().chain(std::iter::once(0)).collect();
        let code = unsafe {
            ShellExecuteW(
                None,
                w!("open"),
                PCWSTR(url_w.as_ptr()),
                PCWSTR::null(),
                PCWSTR::null(),
                SW_SHOWNORMAL,
            )
        }
        .0 as isize;
        if code > 32 {
            return Ok(());
        }
        Err(anyhow::anyhow!(
            "failed opening default browser (ShellExecuteW code {code})"
        ))
    })
    .join()
    .map_err(|_| anyhow::anyhow!("browser launcher thread panicked"))??;
    Ok(())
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ui_message_parses_chatgpt_oauth_commands() {
        let login_json = r#"{"type":"login_chatgpt_oauth","name":"chatgpt","base_url":"https://api.openai.com/v1","model_id":"gpt-4.1","key_name":"SWOOP_CHATGPT_OAUTH_CHATGPT"}"#;
        let msg: UiMessage = serde_json::from_str(login_json).expect("login_chatgpt_oauth");
        assert!(matches!(msg, UiMessage::LoginChatGptOAuth { .. }));

        let logout_json = r#"{"type":"logout_chatgpt_oauth","name":"chatgpt"}"#;
        let msg2: UiMessage = serde_json::from_str(logout_json).expect("logout_chatgpt_oauth");
        assert!(matches!(msg2, UiMessage::LogoutChatGptOAuth { .. }));
    }

    #[test]
    fn ui_message_parses_mcp_server_commands() {
        let save_json = r#"{"type":"save_mcp_server","name":"fs","transport":"stdio","enabled":true,"command":"npx","args":["-y","@modelcontextprotocol/server-filesystem","D:/Work"],"env":{},"url":"","token_key_name":"","bearer_token":null,"timeout_secs":20}"#;
        assert!(matches!(
            serde_json::from_str::<UiMessage>(save_json).expect("save_mcp_server"),
            UiMessage::SaveMcpServer { .. }
        ));
        let toggle_json = r#"{"type":"toggle_mcp_server","name":"fs","enabled":false}"#;
        assert!(matches!(
            serde_json::from_str::<UiMessage>(toggle_json).expect("toggle_mcp_server"),
            UiMessage::ToggleMcpServer { .. }
        ));
        let import_json = r#"{"type":"import_mcp_json","raw_json":"{\"mcpServers\":{}}"}"#;
        assert!(matches!(
            serde_json::from_str::<UiMessage>(import_json).expect("import_mcp_json"),
            UiMessage::ImportMcpJson { .. }
        ));
        let probe_json = r#"{"type":"probe_mcp_server","name":"fs"}"#;
        assert!(matches!(
            serde_json::from_str::<UiMessage>(probe_json).expect("probe_mcp_server"),
            UiMessage::ProbeMcpServer { .. }
        ));
    }

    #[test]
    fn ui_message_parses_skill_commands() {
        let save_json = r#"{"type":"save_skill","id":"daily-report","name":"Daily Report","description":"Summary","triggers":["日报"],"steps":["Step 1"],"preferred_tools":["filesystem:read_text"],"require_confirmation":false}"#;
        assert!(matches!(
            serde_json::from_str::<UiMessage>(save_json).expect("save_skill"),
            UiMessage::SaveSkill { .. }
        ));
        let delete_json = r#"{"type":"delete_skill","id":"daily-report"}"#;
        assert!(matches!(
            serde_json::from_str::<UiMessage>(delete_json).expect("delete_skill"),
            UiMessage::DeleteSkill { .. }
        ));
    }
}
