//! Native Windows desktop shell: pure transparent DPI-scaled crystal-origami butterfly
//! floating cursor with synchronized target-flight landing, pre-rendered sprite cache,
//! top-center floating result toast, global F8 Push-to-Talk voice capture, branded tray,
//! and single-instance wake handling.

#![cfg(target_os = "windows")]
#![allow(unsafe_code)]

use crate::command_box;
use crate::control_center;
use crate::i18n::{Lang, active_lang, native_strings, pick, resolve_language, set_active_lang};
use crate::live_collaboration::{LiveCollaboration, MicrophoneLease};
use crate::overlay::{ConfirmPromptHandle, MarkShape, OverlayHandle, parse_mark_shape_and_label};
use crate::theme::{
    ResolvedTheme, butterfly_rgba_256, load_butterfly_icons, resolve_theme, scale_dip,
};
use anyhow::{Context, Result};
use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU8, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};
use swoop_core::{
    AgentState, ConfirmationDecision, ConfirmationHandler, ConfirmationRequest, RunOptions,
    SwoopEngine, TeachEvent,
};
use swoop_models::{
    AimHook, FailoverOperatorModel, MockOperatorModel, OperatorModel, build_operator_model_arc,
    chatgpt_oauth_status,
};
use swoop_platform::{PlatformBackend, default_platform, register_platform_tools};
use swoop_policy::{PolicyConfig, PolicyEngine, RiskLevel};
use swoop_storage::{
    McpServerEntry, SecretVault, SessionRecord, SqliteStore, StoredPolicyConfig, SwoopConfig,
    VoiceConfig, default_data_dir, default_secret_vault, resolve_secret,
};
use swoop_tools::{
    AgentAction, McpConnectionSpec, ToolProvider, ToolRegistry, connect_mcp_server, load_skills,
    match_skill, register_core_builtin_tools,
};
use swoop_vision::{AnnotationTracker, NormalizedPoint, PrivacyMaskConfig, TrackUpdate};
use swoop_voice::{
    GateOutcome, KeepAliveConfig, KeepAliveRealtimeWorker, LocalVad, OpenMicGate,
    OpenMicGateConfig, RealtimeVoiceEvent, RealtimeVoiceProtocol, SpeechSegment,
    SteeringController, SteeringEvent, SystemSpeechRecognizer, TARGET_SAMPLE_RATE,
    UniversalTranscriber, VoiceProtocol, parse_confirmation, record_pcm16_while_streaming,
    record_pcm16_while_with_segments, stream_microphone_pcm16,
};
use tracing::{error, info, warn};
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM};
use windows::Win32::Graphics::Gdi::{
    AC_SRC_ALPHA, AC_SRC_OVER, BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BLENDFUNCTION,
    CreateCompatibleDC, CreateDIBSection, DIB_RGB_COLORS, DeleteDC, DeleteObject, GetDC, ReleaseDC,
    SelectObject,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, ReleaseCapture, SetCapture, TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent,
    VK_F8, VK_F9, VK_F10, VK_F11, VK_F12,
};
use windows::Win32::UI::Shell::{
    NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY, NOTIFYICONDATAW,
    Shell_NotifyIconW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu, DestroyWindow,
    DispatchMessageW, GWL_EXSTYLE, GetCursorPos, GetMessageW, GetSystemMetrics, GetWindowLongPtrW,
    GetWindowRect, HWND_TOPMOST, IDC_HAND, KillTimer, LoadCursorW, MF_CHECKED, MF_SEPARATOR,
    MF_STRING, MF_UNCHECKED, MSG, PostMessageW, PostQuitMessage, RegisterClassExW, SM_CXSCREEN,
    SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, SWP_NOACTIVATE,
    SWP_NOSIZE, SWP_NOZORDER, SetForegroundWindow, SetTimer, SetWindowDisplayAffinity,
    SetWindowLongPtrW, SetWindowPos, TPM_BOTTOMALIGN, TPM_LEFTALIGN, TrackPopupMenu,
    TranslateMessage, ULW_ALPHA, UpdateLayeredWindow, WDA_EXCLUDEFROMCAPTURE, WM_APP, WM_COMMAND,
    WM_DESTROY, WM_LBUTTONDBLCLK, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEMOVE, WM_RBUTTONUP,
    WM_TIMER, WNDCLASSEXW, WS_EX_LAYERED, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT,
    WS_POPUP, WS_VISIBLE,
};
use windows::core::{PCWSTR, w};

/// Logical DIP canvas for the transparent floating butterfly (generously sized & DPI-scaled).
const BALL_CANVAS_DIP: i32 = 96;
static VOICE_HOTKEY_VK: AtomicI32 = AtomicI32::new(VK_F8.0 as i32);

pub fn set_voice_hotkey(name: &str) {
    let vk = match name {
        "F9" => VK_F9.0,
        "F10" => VK_F10.0,
        "F11" => VK_F11.0,
        "F12" => VK_F12.0,
        _ => VK_F8.0,
    };
    VOICE_HOTKEY_VK.store(vk as i32, Ordering::Relaxed);
}

/// Physical pixel size of the floating butterfly canvas on the current display DPI.
pub fn ball_canvas_px() -> i32 {
    scale_dip(BALL_CANVAS_DIP).max(96)
}

const WM_TRAY_ICON: u32 = WM_APP + 1;
const WM_STATE_UPDATED: u32 = WM_APP + 2;
const WM_FLY_TO_TARGET: u32 = WM_APP + 3;
const WM_FLY_HOME: u32 = WM_APP + 4;
const WM_VOICE_SUBMIT: u32 = WM_APP + 5;
const WM_MOUSELEAVE: u32 = 0x02A3;
/// Posted by Control Center or Command Palette whenever language, theme, or mode changes.
pub const WM_PREFS_UPDATED: u32 = WM_APP + 40;
/// Posted by a second instance launch to wake and focus the Control Center.
pub const WM_WAKE_INSTANCE: u32 = WM_APP + 50;

const TIMER_FLIGHT_ID: usize = 91;

const CMD_OPEN_INPUT: usize = 1001;
const CMD_TOGGLE_TEACH_MODE: usize = 1002;
const CMD_STOP_TASK: usize = 1003;
const CMD_QUIT: usize = 1004;
const CMD_OPEN_CONTROL_CENTER: usize = 1005;

const PREF_BALL_POS: &str = "floating_ball_pos";
const PREF_USER_MEMORY: &str = "user_memory_prefs";

/// Synchronized flight request + landing handshake between background agent and Win32 UI thread.
struct FlightMailbox {
    next_ticket: u64,
    landed_ticket: u64,
    pending: Option<(i32, i32, u64)>,
}

type CachedModelEntry = Option<(String, Arc<dyn OperatorModel>)>;

static FLIGHT_SYNC: OnceLock<(Mutex<FlightMailbox>, Condvar)> = OnceLock::new();
static VOICE_INBOX: OnceLock<Mutex<std::collections::VecDeque<String>>> = OnceLock::new();
static MODEL_CACHE: OnceLock<Mutex<CachedModelEntry>> = OnceLock::new();
static PALETTE_VOICE_ACTIVE: AtomicBool = AtomicBool::new(false);

fn invalidate_model_cache() {
    if let Some(cache) = MODEL_CACHE.get()
        && let Ok(mut guard) = cache.lock()
    {
        *guard = None;
    }
}

fn load_user_preferences(store: &SqliteStore) -> Vec<String> {
    store
        .get_preference(PREF_USER_MEMORY)
        .ok()
        .flatten()
        .and_then(|raw| serde_json::from_str::<Vec<String>>(&raw).ok())
        .unwrap_or_default()
}

fn save_user_preference(store: &SqliteStore, pref: &str) {
    let mut prefs = load_user_preferences(store);
    if !prefs.iter().any(|p| p == pref) {
        prefs.push(pref.to_string());
        if prefs.len() > 16 {
            prefs.remove(0);
        }
        if let Ok(raw) = serde_json::to_string(&prefs) {
            let _ = store.set_preference(PREF_USER_MEMORY, &raw);
        }
    }
}

/// Build or reuse a warm cached model (automatically wrapping multiple configured ready
/// providers in [`FailoverOperatorModel`] with circuit-breaker failover).
fn get_or_build_cached_model(
    config: &SwoopConfig,
    vault: Arc<dyn swoop_storage::SecretVault>,
) -> Arc<dyn OperatorModel> {
    let Some(primary_entry) = config.find_provider(None) else {
        warn!("No active provider found; running task with MockOperatorModel");
        return Arc::new(MockOperatorModel::default());
    };
    let mut fp = format!("active={}|q={}", primary_entry.name, config.jpeg_quality);
    for p in &config.providers {
        fp.push_str(&format!(
            ";{}|{}|{}|{}|{}|{}",
            p.name,
            p.protocol,
            p.base_url,
            p.model_id,
            p.key_name,
            p.coordinate_space.as_deref().unwrap_or("pixel")
        ));
    }
    let cache = MODEL_CACHE.get_or_init(|| Mutex::new(None));
    if let Ok(guard) = cache.lock()
        && let Some((ref key, ref model)) = *guard
        && key == &fp
    {
        return model.clone();
    }

    let mut chain: Vec<Arc<dyn OperatorModel>> = Vec::new();
    if let Ok(primary) = build_operator_model_arc(primary_entry, vault.clone(), config.jpeg_quality)
    {
        chain.push(primary);
    }
    for entry in &config.providers {
        if entry.name.eq_ignore_ascii_case(&primary_entry.name) {
            continue;
        }
        if let Ok(backup) = build_operator_model_arc(entry, vault.clone(), config.jpeg_quality) {
            chain.push(backup);
        }
    }

    let built: Arc<dyn OperatorModel> = match chain.len() {
        0 => {
            warn!("No configured API key found; running task with MockOperatorModel");
            return Arc::new(MockOperatorModel::default());
        }
        1 => chain.into_iter().next().unwrap(),
        _ => match FailoverOperatorModel::new(chain) {
            Ok(router) => Arc::new(router.with_circuit_breaker(2, Duration::from_secs(60))),
            Err(_) => Arc::new(MockOperatorModel::default()),
        },
    };

    if let Ok(mut guard) = cache.lock() {
        *guard = Some((fp, built.clone()));
    }
    built
}

/// Asynchronously pre-warm the active model's TLS/HTTP2 connection pool so the first user
/// command avoids cold handshake latency.
fn spawn_model_warmup(runtime: &tokio::runtime::Handle) {
    runtime.spawn(async move {
        let data_dir = default_data_dir();
        let cfg = SwoopConfig::load_or_default(data_dir.join("config.toml")).unwrap_or_default();
        let vault = default_secret_vault(&data_dir);
        let model = get_or_build_cached_model(&cfg, vault);
        model.warm().await;
    });
}

/// Fire-and-forget mid-stream pre-flight aim: launches the butterfly toward `(tx, ty)`
/// immediately when the first coordinate streams in, without blocking the SSE reader.
fn dispatch_butterfly_aim(ball_hwnd_raw: isize, tx: i32, ty: i32) {
    let (lock, _) = flight_sync();
    if let Ok(mut guard) = lock.lock() {
        guard.next_ticket += 1;
        let t = guard.next_ticket;
        guard.pending = Some((tx, ty, t));
    }
    unsafe {
        let _ = PostMessageW(
            Some(HWND(ball_hwnd_raw as *mut core::ffi::c_void)),
            WM_FLY_TO_TARGET,
            WPARAM(0),
            LPARAM(0),
        );
    }
}

fn flight_sync() -> &'static (Mutex<FlightMailbox>, Condvar) {
    FLIGHT_SYNC.get_or_init(|| {
        (
            Mutex::new(FlightMailbox {
                next_ticket: 0,
                landed_ticket: 0,
                pending: None,
            }),
            Condvar::new(),
        )
    })
}

/// Command the butterfly to fly to physical pixel `(tx, ty)` and overlap its flight with
/// pre-click preparation (bounded to 110ms so execution stays snappy while landing visibly).
fn fly_butterfly_and_wait_landing(ball_hwnd_raw: isize, tx: i32, ty: i32) {
    let (lock, cvar) = flight_sync();
    let ticket = {
        let Ok(mut guard) = lock.lock() else {
            return;
        };
        guard.next_ticket += 1;
        let t = guard.next_ticket;
        guard.pending = Some((tx, ty, t));
        t
    };

    unsafe {
        let _ = PostMessageW(
            Some(HWND(ball_hwnd_raw as *mut core::ffi::c_void)),
            WM_FLY_TO_TARGET,
            WPARAM(0),
            LPARAM(0),
        );
    }

    if let Ok(mut guard) = lock.lock() {
        let deadline = Instant::now() + Duration::from_millis(110);
        while guard.landed_ticket < ticket {
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            let wait_for = deadline.saturating_duration_since(now);
            let Ok((next_guard, res)) = cvar.wait_timeout(guard, wait_for) else {
                break;
            };
            guard = next_guard;
            if res.timed_out() {
                break;
            }
        }
    }
}

fn notify_flight_landed(ticket: u64) {
    let (lock, cvar) = flight_sync();
    if let Ok(mut guard) = lock.lock() {
        if ticket > guard.landed_ticket {
            guard.landed_ticket = ticket;
        }
        cvar.notify_all();
    }
}

#[derive(Debug, Clone)]
struct FlightAnim {
    ticket: u64,
    start_x: f32,
    start_y: f32,
    target_x: f32,
    target_y: f32,
    started_at: Instant,
    duration_ms: f32,
    returning_home: bool,
    arrived: bool,
}

struct AnnotationTrackerState {
    tracker: AnnotationTracker,
    expiries: HashMap<u64, Instant>,
}

/// Event-driven local visual tracker keeping active overlay annotations pinned across
/// scrolling and window movement at ~50ms cadence, with strictly zero idle CPU overhead.
#[derive(Clone)]
struct AnnotationTrackerService {
    inner: Arc<Mutex<AnnotationTrackerState>>,
    wake: Arc<tokio::sync::Notify>,
    platform: Arc<dyn PlatformBackend>,
    runtime: tokio::runtime::Handle,
}

impl AnnotationTrackerService {
    fn spawn(
        runtime: tokio::runtime::Handle,
        platform: Arc<dyn PlatformBackend>,
        overlay: OverlayHandle,
    ) -> Self {
        let inner = Arc::new(Mutex::new(AnnotationTrackerState {
            tracker: AnnotationTracker::new(),
            expiries: HashMap::new(),
        }));
        let wake = Arc::new(tokio::sync::Notify::new());

        let loop_inner = inner.clone();
        let loop_wake = wake.clone();
        let loop_platform = platform.clone();
        let loop_overlay = overlay;
        runtime.spawn(async move {
            loop {
                let has_work = {
                    let now = Instant::now();
                    loop_inner
                        .lock()
                        .map(|mut st| {
                            let expired: Vec<u64> = st
                                .expiries
                                .iter()
                                .filter_map(|(&id, &exp)| (exp <= now).then_some(id))
                                .collect();
                            for id in expired {
                                st.expiries.remove(&id);
                                st.tracker.untrack(id);
                            }
                            !st.expiries.is_empty()
                        })
                        .unwrap_or(false)
                };

                if !has_work {
                    // Zero CPU overhead when no tracked annotations are active.
                    loop_wake.notified().await;
                    continue;
                }

                let mut ticker = tokio::time::interval(Duration::from_millis(50));
                ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                ticker.tick().await;

                loop {
                    ticker.tick().await;
                    let still_active = {
                        let now = Instant::now();
                        loop_inner
                            .lock()
                            .map(|mut st| {
                                if !loop_overlay.has_active_marks() {
                                    st.expiries.clear();
                                    st.tracker.clear();
                                    return false;
                                }
                                let expired: Vec<u64> = st
                                    .expiries
                                    .iter()
                                    .filter_map(|(&id, &exp)| (exp <= now).then_some(id))
                                    .collect();
                                for id in expired {
                                    st.expiries.remove(&id);
                                    st.tracker.untrack(id);
                                }
                                !st.expiries.is_empty()
                            })
                            .unwrap_or(false)
                    };
                    if !still_active {
                        break;
                    }

                    let Ok(raw_frame) = loop_platform.capture_primary_cached(35).await else {
                        continue;
                    };
                    let Ok(frame) = raw_frame.into_comparable() else {
                        continue;
                    };
                    let inner_for_block = loop_inner.clone();
                    let updates = tokio::task::spawn_blocking(move || {
                        inner_for_block
                            .lock()
                            .map(|mut st| st.tracker.update(&frame))
                            .unwrap_or_default()
                    })
                    .await
                    .unwrap_or_default();

                    for upd in updates {
                        match upd {
                            TrackUpdate::Moved { id, point, .. } => {
                                if !loop_overlay.update_mark_point(id, point)
                                    && let Ok(mut st) = loop_inner.lock()
                                {
                                    st.expiries.remove(&id);
                                    st.tracker.untrack(id);
                                }
                            }
                            TrackUpdate::Lost { id } => {
                                if let Ok(mut st) = loop_inner.lock() {
                                    st.expiries.remove(&id);
                                    st.tracker.untrack(id);
                                }
                                loop_overlay.fade_out_mark(id, 220);
                            }
                            TrackUpdate::Still { .. } => {}
                        }
                    }
                }
            }
        });

        Self {
            inner,
            wake,
            platform,
            runtime,
        }
    }

    /// Capture a baseline frame and register mark `id` for ~50ms local scroll tracking.
    fn track_mark(&self, id: u64, point: NormalizedPoint, duration_ms: u64) {
        if id == 0 {
            return;
        }
        let inner = self.inner.clone();
        let wake = self.wake.clone();
        let platform = self.platform.clone();
        let expires_at = Instant::now() + Duration::from_millis(duration_ms.clamp(500, 180_000));
        self.runtime.spawn(async move {
            let Ok(raw) = platform.capture_primary_cached(40).await else {
                return;
            };
            let Ok(frame) = raw.into_comparable() else {
                return;
            };
            if let Ok(mut st) = inner.lock()
                && st.tracker.track(id, &frame, point)
            {
                st.expiries.insert(id, expires_at);
                wake.notify_one();
            }
        });
    }

    /// Clear all tracked annotations immediately so the tracking loop returns to zero-CPU sleep.
    fn clear(&self) {
        if let Ok(mut st) = self.inner.lock() {
            st.expiries.clear();
            st.tracker.clear();
        }
    }
}

fn format_confirm_title(req: &ConfirmationRequest, lang: Lang) -> String {
    match &req.action {
        AgentAction::Click { double: true, .. } => pick(
            lang,
            "确认双击操作",
            "Confirm Double-Click",
            "確認雙擊操作",
            "ダブルクリックの確認",
        )
        .into(),
        AgentAction::Click { .. } => pick(
            lang,
            "确认点击操作",
            "Confirm Click",
            "確認點擊操作",
            "クリックの確認",
        )
        .into(),
        AgentAction::PressHotkey { keys } => {
            let combo = keys.join("+");
            match lang {
                Lang::ZhCn => format!("确认快捷键 {combo}"),
                Lang::EnUs => format!("Confirm Hotkey {combo}"),
                Lang::ZhTw => format!("確認快捷鍵 {combo}"),
                Lang::JaJp => format!("ショートカット確認 {combo}"),
            }
        }
        AgentAction::InvokeTool {
            server, tool_name, ..
        } => match lang {
            Lang::ZhCn => format!("确认工具 {server}:{tool_name}"),
            Lang::EnUs => format!("Confirm Tool {server}:{tool_name}"),
            Lang::ZhTw => format!("確認工具 {server}:{tool_name}"),
            Lang::JaJp => format!("ツール実行確認 {server}:{tool_name}"),
        },
        AgentAction::TypeText { .. } => pick(
            lang,
            "确认输入操作",
            "Confirm Text Input",
            "確認輸入操作",
            "文字入力の確認",
        )
        .into(),
        _ => pick(
            lang,
            "高危操作确认",
            "High-Risk Confirmation",
            "高危操作確認",
            "高リスク操作の確認",
        )
        .into(),
    }
}

struct DesktopUiState {
    hinstance: HINSTANCE,
    ball_hwnd: HWND,
    canvas_px: i32,
    overlay: Option<OverlayHandle>,
    confirm_prompt: Option<ConfirmPromptHandle>,
    tracker_service: Option<AnnotationTrackerService>,
    store: Arc<SqliteStore>,
    platform: Arc<dyn PlatformBackend>,
    steering: Arc<SteeringController>,
    runtime: tokio::runtime::Handle,
    agent_state: Arc<AtomicU8>,
    task_running: Arc<AtomicBool>,
    teach_mode: Arc<AtomicBool>,
    lang: Lang,
    theme: ResolvedTheme,
    // Pre-rendered sprite cache for near-zero-CPU idle & hover blits
    cached_idle: Vec<u8>,
    cached_hover: Vec<u8>,
    // Hover & drag tracking
    hovered: bool,
    dragging: bool,
    drag_moved: bool,
    drag_start_cursor: POINT,
    drag_start_window: POINT,
    // Butterfly flight animation state
    home_pos: POINT,
    flight: Option<FlightAnim>,
    flap_phase: f32,
    flight_tick: u32,
    click_through: bool,
}

thread_local! {
    static UI_STATE: RefCell<Option<DesktopUiState>> = const { RefCell::new(None) };
}

fn encode_state(state: AgentState) -> u8 {
    match state {
        AgentState::Idle => 0,
        AgentState::Listening => 1,
        AgentState::Planning => 2,
        AgentState::Acting => 3,
        AgentState::WaitingConfirm => 4,
        AgentState::Paused => 5,
        AgentState::UserTakeover => 6,
        AgentState::Error => 7,
    }
}

fn clamp_ball_to_virtual_screen(x: i32, y: i32, canvas_px: i32) -> (i32, i32) {
    unsafe {
        let vx = GetSystemMetrics(SM_XVIRTUALSCREEN);
        let vy = GetSystemMetrics(SM_YVIRTUALSCREEN);
        let vw = GetSystemMetrics(SM_CXVIRTUALSCREEN).max(800);
        let vh = GetSystemMetrics(SM_CYVIRTUALSCREEN).max(600);
        let max_x = vx + vw - canvas_px;
        let max_y = vy + vh - canvas_px;
        (x.clamp(vx, max_x.max(vx)), y.clamp(vy, max_y.max(vy)))
    }
}

fn parse_saved_pos(
    raw: Option<String>,
    default_x: i32,
    default_y: i32,
    canvas_px: i32,
) -> (i32, i32) {
    let Some(s) = raw else {
        return clamp_ball_to_virtual_screen(default_x, default_y, canvas_px);
    };
    let mut parts = s.split(',');
    let (Some(xs), Some(ys)) = (parts.next(), parts.next()) else {
        return clamp_ball_to_virtual_screen(default_x, default_y, canvas_px);
    };
    match (xs.trim().parse::<i32>(), ys.trim().parse::<i32>()) {
        (Ok(x), Ok(y)) => clamp_ball_to_virtual_screen(x, y, canvas_px),
        _ => clamp_ball_to_virtual_screen(default_x, default_y, canvas_px),
    }
}

/// Toggle `WS_EX_TRANSPARENT` so clicks pass directly through the butterfly while it flies & clicks.
unsafe fn set_click_through(hwnd: HWND, enable: bool) {
    unsafe {
        let cur = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
        let flag = WS_EX_TRANSPARENT.0 as isize;
        let next = if enable { cur | flag } else { cur & !flag };
        if next != cur {
            let _ = SetWindowLongPtrW(hwnd, GWL_EXSTYLE, next);
        }
    }
}

/// Notify the main floating butterfly & all native UI surfaces that preferences changed.
pub fn broadcast_prefs_updated(ball_hwnd: HWND) {
    unsafe {
        let _ = PostMessageW(Some(ball_hwnd), WM_PREFS_UPDATED, WPARAM(0), LPARAM(0));
    }
}

/// Trigger opening the Control Center from another UI surface (e.g., Command Palette quick button).
pub fn open_control_center_from_ui() {
    let args = UI_STATE.with(|c| {
        c.borrow()
            .as_ref()
            .map(|s| (s.hinstance, s.ball_hwnd, s.runtime.clone()))
    });
    if let Some((hinst, ball_hwnd, rt)) = args {
        control_center::open_control_center(hinst, ball_hwnd, rt);
    }
}

/// Reset the floating butterfly back to its default top-center position on the primary display.
pub fn reset_ball_position() {
    let info = UI_STATE.with(|c| {
        c.borrow()
            .as_ref()
            .map(|s| (s.ball_hwnd, s.canvas_px, s.store.clone()))
    });
    let Some((ball_hwnd, canvas_px, store)) = info else {
        return;
    };
    unsafe {
        let screen_w = GetSystemMetrics(SM_CXSCREEN).max(800);
        let default_x = (screen_w - canvas_px) / 2;
        let default_y = 20;
        let (cx, cy) = clamp_ball_to_virtual_screen(default_x, default_y, canvas_px);
        let _ = SetWindowPos(
            ball_hwnd,
            None,
            cx,
            cy,
            0,
            0,
            SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
        );
        let _ = store.set_preference(PREF_BALL_POS, &format!("{cx},{cy}"));
        UI_STATE.with(|c| {
            if let Some(s) = c.borrow_mut().as_mut() {
                s.home_pos = POINT { x: cx, y: cy };
            }
        });
    }
}

/// Toggle Teach / Guide mode from the Command Palette or menu and persist to `config.toml`.
pub fn toggle_teach_mode_from_ui() {
    let next = UI_STATE.with(|c| {
        c.borrow().as_ref().map(|s| {
            let v = !s.teach_mode.load(Ordering::Relaxed);
            s.teach_mode.store(v, Ordering::Relaxed);
            v
        })
    });
    if let Some(v) = next {
        let cfg_path = default_data_dir().join("config.toml");
        if let Ok(mut cfg) = SwoopConfig::load_or_default(&cfg_path) {
            cfg.default_teach_mode = v;
            let _ = cfg.save(&cfg_path);
        }
        sync_all_surfaces();
    }
}

/// Submit an instruction (or live mid-turn steering input) from the Command Palette or F8 voice.
pub fn submit_instruction_from_ui(raw_text: &str) {
    let trimmed = raw_text.trim().to_string();
    if trimmed.is_empty() {
        return;
    }

    struct TaskContext {
        instruction: String,
        store: Arc<SqliteStore>,
        platform: Arc<dyn PlatformBackend>,
        steering: Arc<SteeringController>,
        overlay: Option<OverlayHandle>,
        confirm_prompt: Option<ConfirmPromptHandle>,
        tracker_service: Option<AnnotationTrackerService>,
        runtime: tokio::runtime::Handle,
        agent_state: Arc<AtomicU8>,
        task_running: Arc<AtomicBool>,
        teach_mode: bool,
        ball_hwnd: HWND,
    }

    let ctx = UI_STATE.with(|cell| -> Option<TaskContext> {
        let mut guard = cell.borrow_mut();
        let state = guard.as_mut()?;
        let _ = state.store.push_command_history(&trimmed);

        if state.task_running.load(Ordering::SeqCst) {
            if let Some(cp) = &state.confirm_prompt
                && cp.is_active()
                && let Some(approved) = parse_confirmation(&trimmed)
            {
                cp.resolve(approved);
                if let Some(ov) = &state.overlay {
                    let lang = active_lang();
                    let msg = if approved {
                        pick(
                            lang,
                            "已语音确认，继续执行",
                            "Voice confirmed, continuing",
                            "已語音確認，繼續執行",
                            "音声で承認しました。続行します",
                        )
                    } else {
                        pick(
                            lang,
                            "已语音取消该高危操作",
                            "High-risk action cancelled by voice",
                            "已語音取消該高危操作",
                            "音声で高リスク操作をキャンセルしました",
                        )
                    };
                    ov.show_toast(msg, !approved, 2200);
                }
                return None;
            }
            let ev = state.steering.submit_live_input(&trimmed);
            info!(event = ?ev, "forwarded live input to active task steering controller");
            if let Some(ov) = &state.overlay {
                let msg = match active_lang() {
                    Lang::ZhCn => format!("已实时改口：{trimmed}"),
                    Lang::EnUs => format!("Steered live: {trimmed}"),
                    Lang::ZhTw => format!("已即時改口：{trimmed}"),
                    Lang::JaJp => format!("指示を途中変更：{trimmed}"),
                };
                ov.show_toast(msg, false, 2400);
            }
            return None;
        }

        if state.flight.is_none() {
            let mut rc = RECT::default();
            unsafe {
                let _ = GetWindowRect(state.ball_hwnd, &mut rc);
            }
            state.home_pos = POINT {
                x: rc.left,
                y: rc.top,
            };
        }

        state.task_running.store(true, Ordering::SeqCst);
        Some(TaskContext {
            instruction: trimmed,
            store: state.store.clone(),
            platform: state.platform.clone(),
            steering: state.steering.clone(),
            overlay: state.overlay.clone(),
            confirm_prompt: state.confirm_prompt.clone(),
            tracker_service: state.tracker_service.clone(),
            runtime: state.runtime.clone(),
            agent_state: state.agent_state.clone(),
            task_running: state.task_running.clone(),
            teach_mode: state.teach_mode.load(Ordering::Relaxed),
            ball_hwnd: state.ball_hwnd,
        })
    });

    let Some(TaskContext {
        instruction,
        store,
        platform,
        steering,
        overlay,
        confirm_prompt,
        tracker_service,
        runtime,
        agent_state,
        task_running,
        teach_mode,
        ball_hwnd,
    }) = ctx
    else {
        return;
    };

    let ball_hwnd_raw = ball_hwnd.0 as isize;
    runtime.spawn(async move {
        let data_dir = default_data_dir();
        let config = SwoopConfig::load_or_default(data_dir.join("config.toml")).unwrap_or_default();
        let vault = default_secret_vault(&data_dir);

        let live = LiveCollaboration::from_voice(&config.voice, vault.as_ref());
        let model = get_or_build_cached_model(&config, vault.clone());

        let skills = load_skills(data_dir.join("skills")).unwrap_or_default();
        let matched_skill = match_skill(&skills, &instruction);
        let effective_instruction = if let Some(skill) = matched_skill {
            format!("{instruction}\n\n{}", skill.to_prompt_block())
        } else {
            instruction.clone()
        };

        let obs_state = agent_state.clone();
        let observer = Arc::new(move |new_state: AgentState, _detail: &str| {
            obs_state.store(encode_state(new_state), Ordering::SeqCst);
            unsafe {
                let _ = PostMessageW(
                    Some(HWND(ball_hwnd_raw as *mut core::ffi::c_void)),
                    WM_STATE_UPDATED,
                    WPARAM(0),
                    LPARAM(0),
                );
            }
        });

        let policy_cfg = to_policy_config(&config.policy);
        let audit_writer = Arc::new(swoop_telemetry::JsonlAuditWriter::new(
            data_dir.join("logs"),
        ));
        let mut tool_registry = ToolRegistry::new();
        // Register safe local tools (`filesystem`, `table`, `browser`, `desktop`, `uia`) so
        // `swoop-core`'s intent-aware dynamic tool router can mount only what each turn needs
        // while keeping pure-GUI turns completely lean.
        register_core_builtin_tools(&mut tool_registry);
        register_platform_tools(&mut tool_registry, platform.clone());
        mount_configured_mcp_servers(&mut tool_registry, &config.mcp_servers, vault.as_ref()).await;

        let platform_for_obs = platform.clone();
        let platform_for_teach = platform.clone();
        let platform_for_aim = platform.clone();
        let store_for_pref = store.clone();
        let ov_for_pref = overlay.clone();
        let user_prefs = load_user_preferences(&store);

        let live_platform = platform.clone();
        let live_steering = steering.clone();
        let privacy_masks = PrivacyMaskConfig::default();

        if let Some(gate) = OPEN_MIC_GATE.get() {
            gate.lock().await.enter_task_running();
        }
        if let Ok(active_disp) = platform.active_display() {
            if let Some(ov) = &overlay {
                ov.set_display_bounds(active_disp.bounds);
            }
            if let Some(cp) = &confirm_prompt {
                cp.set_display_bounds(active_disp.bounds);
            }
        }

        let ov_for_aim = overlay.clone();
        let mut engine = SwoopEngine::new(platform.clone(), model, PolicyEngine::new(policy_cfg))
            .with_steering(steering)
            .with_privacy_mask(privacy_masks.clone())
            .with_tool_registry(Arc::new(tool_registry))
            .with_always_expose_local_tools(config.enable_local_tools)
            .with_audit_writer(audit_writer)
            .with_observer(observer)
            .with_user_preferences(user_prefs)
            .with_preference_observer(Arc::new(move |pref: &str| {
                save_user_preference(&store_for_pref, pref);
                if let Some(ov) = &ov_for_pref {
                    let msg = match active_lang() {
                        Lang::ZhCn => format!("已记住你的偏好：{pref}"),
                        Lang::EnUs => format!("Saved preference: {pref}"),
                        Lang::ZhTw => format!("已記住你的偏好：{pref}"),
                        Lang::JaJp => format!("設定を記憶しました：{pref}"),
                    };
                    ov.show_toast(msg, false, 2400);
                }
            }))
            .with_aim_observer(AimHook(Arc::new(move |pt| {
                if let Ok(active_disp) = platform_for_aim.active_display() {
                    if let Some(ov) = &ov_for_aim {
                        ov.set_display_bounds(active_disp.bounds);
                    }
                    let phys = active_disp.to_physical(pt);
                    dispatch_butterfly_aim(ball_hwnd_raw, phys.x, phys.y);
                }
            })));

        if let Some(cp) = confirm_prompt.clone() {
            let ov_confirm = overlay.clone();
            let platform_for_confirm = platform.clone();
            let confirm_handler: ConfirmationHandler = Arc::new(move |req: ConfirmationRequest| {
                let cp = cp.clone();
                let ov = ov_confirm.clone();
                let plat = platform_for_confirm.clone();
                Box::pin(async move {
                    if let Ok(active_disp) = plat.active_display() {
                        cp.set_display_bounds(active_disp.bounds);
                        if let Some(ov) = &ov {
                            ov.set_display_bounds(active_disp.bounds);
                        }
                    }
                    let mut anchor = RECT::default();
                    unsafe {
                        let _ = GetWindowRect(
                            HWND(ball_hwnd_raw as *mut core::ffi::c_void),
                            &mut anchor,
                        );
                    }
                    let lang = active_lang();
                    let (risk_label, is_critical) = match req.risk {
                        RiskLevel::Critical => (
                            pick(lang, "极高危", "CRITICAL", "極高危", "重大リスク").to_string(),
                            true,
                        ),
                        RiskLevel::High => (
                            pick(lang, "高危", "HIGH", "高危", "高リスク").to_string(),
                            false,
                        ),
                        RiskLevel::Medium => (
                            pick(lang, "中危", "MEDIUM", "中危", "中リスク").to_string(),
                            false,
                        ),
                        RiskLevel::Low => (
                            pick(lang, "确认", "CONFIRM", "確認", "確認").to_string(),
                            false,
                        ),
                    };
                    let title = format_confirm_title(&req, lang);
                    let (tx, rx) = tokio::sync::oneshot::channel::<bool>();
                    cp.show(
                        anchor,
                        risk_label,
                        title,
                        req.reason.clone(),
                        is_critical,
                        tx,
                    );
                    if let Some(ov) = &ov {
                        ov.show_toast(
                            pick(
                                lang,
                                "检测到高危操作：请在悬浮球旁点击确认或口头回复「确认/取消」",
                                "High-risk action: click Approve/Cancel beside the orb or say 'confirm/cancel'",
                                "偵測到高危操作：請在懸浮球旁點擊確認或口頭回覆「確認/取消」",
                                "高リスク操作を検出：バッジ横のボタンまたは音声で「はい/キャンセル」と応答してください",
                            ),
                            false,
                            60_000,
                        );
                    }

                    struct DismissOnDrop(ConfirmPromptHandle);
                    impl Drop for DismissOnDrop {
                        fn drop(&mut self) {
                            self.0.dismiss();
                        }
                    }
                    let _dismiss_guard = DismissOnDrop(cp);

                    match tokio::time::timeout(req.timeout, rx).await {
                        Ok(Ok(true)) => ConfirmationDecision::Approve,
                        Ok(Ok(false)) => ConfirmationDecision::Reject,
                        Ok(Err(_)) => ConfirmationDecision::Reject,
                        Err(_) => ConfirmationDecision::TimedOut,
                    }
                })
            });
            engine = engine.with_confirmation_handler(confirm_handler);
        }

        if teach_mode {
            let ov_for_teach = overlay.clone();
            let tracker_for_teach = tracker_service.clone();
            engine = engine.with_teach_observer(Arc::new(move |ev: TeachEvent| match ev {
                TeachEvent::ShowGuide {
                    action,
                    instruction,
                    ..
                } => {
                    let target_norm = match &action {
                        AgentAction::Click { point, .. }
                        | AgentAction::Scroll { point, .. }
                        | AgentAction::Annotate { point, .. } => Some(*point),
                        AgentAction::Drag { from, .. } => Some(*from),
                        _ => None,
                    };
                    if let Some(pt) = target_norm {
                        if let Ok(active_disp) = platform_for_teach.active_display() {
                            if let Some(ov) = &ov_for_teach {
                                ov.set_display_bounds(active_disp.bounds);
                            }
                            let phys = active_disp.to_physical(pt);
                            // Land beside the highlighted control so the user can click unimpeded.
                            fly_butterfly_and_wait_landing(ball_hwnd_raw, phys.x - 42, phys.y - 36);
                        }
                        if let Some(ov) = &ov_for_teach {
                            let shaped_label = match &action {
                                AgentAction::Annotate { label, .. } => {
                                    let (shape, _) =
                                        parse_mark_shape_and_label(label, MarkShape::Box);
                                    match shape {
                                        MarkShape::Ring => format!("[ring] {instruction}"),
                                        MarkShape::Box => format!("[box] {instruction}"),
                                        MarkShape::Arrow => format!("[arrow] {instruction}"),
                                        MarkShape::Line => format!("[line] {instruction}"),
                                    }
                                }
                                _ => instruction,
                            };
                            let mark_id = ov.show_teach_mark(pt, shaped_label, 180_000);
                            if let Some(ts) = &tracker_for_teach {
                                ts.clear();
                                ts.track_mark(mark_id, pt, 180_000);
                            }
                            ov.show_toast(
                                pick(
                                    active_lang(),
                                    "教学指路中：请按高亮框自行操作（双击 Esc 退出）",
                                    "Teach Mode: follow the highlight to click yourself (Double-Esc to exit)",
                                    "教學指路中：請依高亮框自行操作（雙擊 Esc 退出）",
                                    "ティーチモード：ハイライト箇所をご自身で操作してください（Esc×2で終了）",
                                ),
                                false,
                                180_000,
                            );
                        }
                    } else if let Some(ov) = &ov_for_teach {
                        ov.show_toast(instruction, false, 180_000);
                    }
                }
                TeachEvent::Settling => {
                    if let Some(ts) = &tracker_for_teach {
                        ts.clear();
                    }
                    if let Some(ov) = &ov_for_teach {
                        ov.clear();
                        ov.show_toast(
                            pick(
                                active_lang(),
                                "已检测到操作，正在观察界面变化…",
                                "Action detected, observing screen update…",
                                "已偵測到操作，正在觀察畫面變化…",
                                "操作を検出しました。画面変化を確認中…",
                            ),
                            false,
                            2_500,
                        );
                    }
                }
                TeachEvent::ClearGuide => {
                    if let Some(ts) = &tracker_for_teach {
                        ts.clear();
                    }
                    if let Some(ov) = &ov_for_teach {
                        ov.clear();
                    }
                }
            }));
        } else {
            let ov_for_action = overlay.clone();
            let tracker_for_action = tracker_service.clone();
            engine = engine.with_action_observer(Arc::new(move |action: &AgentAction| {
                if let AgentAction::Annotate {
                    point,
                    label,
                    duration_ms,
                } = action
                {
                    let (shape, clean_label) = parse_mark_shape_and_label(label, MarkShape::Ring);
                    if let Ok(active_disp) = platform_for_obs.active_display() {
                        if let Some(ov) = &ov_for_action {
                            ov.set_display_bounds(active_disp.bounds);
                        }
                        let phys = active_disp.to_physical(*point);
                        dispatch_butterfly_aim(ball_hwnd_raw, phys.x - 42, phys.y - 36);
                    }
                    if let Some(ov) = &ov_for_action {
                        let mark_id =
                            ov.show_shaped_mark(*point, shape, Some(clean_label), *duration_ms);
                        if let Some(ts) = &tracker_for_action {
                            ts.track_mark(mark_id, *point, *duration_ms);
                        }
                    }
                    return;
                }

                let target_norm = match action {
                    AgentAction::Click { point, .. }
                    | AgentAction::ZoomClick { point, .. }
                    | AgentAction::Move { point }
                    | AgentAction::Scroll { point, .. } => Some(*point),
                    AgentAction::Drag { from, .. } => Some(*from),
                    _ => None,
                };

                if let Some(pt) = target_norm {
                    if let Ok(active_disp) = platform_for_obs.active_display() {
                        if let Some(ov) = &ov_for_action {
                            ov.set_display_bounds(active_disp.bounds);
                        }
                        let phys = active_disp.to_physical(pt);
                        // Fire-and-forget butterfly aim: never block Tokio worker threads waiting on animation.
                        dispatch_butterfly_aim(ball_hwnd_raw, phys.x, phys.y);
                    }
                    if let Some(ov) = &ov_for_action {
                        let _ = ov.show_mark(pt, None, 550);
                    }
                }
            }));
        }

        let opts = RunOptions {
            dry_run: false,
            teach_mode,
            verify_before_click: true,
            enable_uia_snap: config.enable_uia_snap,
            auto_resume_idle_ms: Some(1200),
        };

        let task_result = if let Some(live) = live {
            let (screen_tx, screen_rx) = tokio::sync::watch::channel(None);
            let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(());
            let engine = engine.with_live_screen(screen_rx);
            let task = async {
                let result = engine.run_task(&effective_instruction, opts).await;
                drop(shutdown_tx);
                result
            };
            let (result, ()) = tokio::join!(
                biased;
                task,
                live.run(live_platform, live_steering, privacy_masks, screen_tx, shutdown_rx),
            );
            result
        } else {
            engine.run_task(&effective_instruction, opts).await
        };

        match task_result {
            Ok(report) => {
                info!(
                    session = %report.session_id,
                    state = ?report.final_state,
                    steps = report.steps_taken,
                    summary = %report.summary,
                    "desktop task completed"
                );
                if let Some(ov) = &overlay {
                    let is_err = matches!(report.final_state, AgentState::Error);
                    ov.show_toast(report.summary.clone(), is_err, 4800);
                }
                if let Some(gate) = OPEN_MIC_GATE.get() {
                    let mut g = gate.lock().await;
                    g.record_assistant_reply(&report.summary);
                    g.enter_standby();
                }
                let _ = store.save_session(&SessionRecord {
                    id: report.session_id,
                    instruction,
                    final_state: format!("{:?}", report.final_state),
                    summary: report.summary,
                    steps_taken: report.steps_taken,
                    total_cost_usd: report.total_cost_usd,
                    dry_run: false,
                    created_at: chrono::Utc::now(),
                });
            }
            Err(err) => {
                if let Some(gate) = OPEN_MIC_GATE.get() {
                    gate.lock().await.enter_standby();
                }
                error!(error = %format!("{err:#}"), "desktop task failed");
                if let Some(ov) = &overlay {
                    let msg = match active_lang() {
                        Lang::ZhCn => format!("执行失败：{err:#}"),
                        Lang::EnUs => format!("Execution failed: {err:#}"),
                        Lang::ZhTw => format!("執行失敗：{err:#}"),
                        Lang::JaJp => format!("実行エラー：{err:#}"),
                    };
                    ov.show_toast(msg, true, 6000);
                }
                agent_state.store(encode_state(AgentState::Error), Ordering::SeqCst);
                unsafe {
                    let _ = PostMessageW(
                        Some(HWND(ball_hwnd_raw as *mut core::ffi::c_void)),
                        WM_STATE_UPDATED,
                        WPARAM(0),
                        LPARAM(0),
                    );
                }
            }
        }
        if let Some(cp) = &confirm_prompt {
            cp.dismiss();
        }
        task_running.store(false, Ordering::SeqCst);
        unsafe {
            let _ = PostMessageW(
                Some(HWND(ball_hwnd_raw as *mut core::ffi::c_void)),
                WM_FLY_HOME,
                WPARAM(0),
                LPARAM(0),
            );
        }
    });
}

/// Spawn global F8 Push-to-Talk voice capture thread wired directly into default OS speech
/// recognition or optional configured Voice Model provider.
fn dispatch_voice_text(ball_hwnd_raw: isize, text: String) {
    let inbox = VOICE_INBOX.get_or_init(|| Mutex::new(std::collections::VecDeque::new()));
    if let Ok(mut guard) = inbox.lock() {
        guard.push_back(text);
    }
    unsafe {
        let _ = PostMessageW(
            Some(HWND(ball_hwnd_raw as *mut core::ffi::c_void)),
            WM_VOICE_SUBMIT,
            WPARAM(0),
            LPARAM(0),
        );
    }
}

async fn transcribe_voice_segments(
    mut segments: tokio::sync::mpsc::UnboundedReceiver<SpeechSegment>,
    data_dir: std::path::PathBuf,
    voice: VoiceConfig,
    ball_hwnd_raw: isize,
    overlay: Option<OverlayHandle>,
) {
    let voice_lang =
        if voice.language.eq_ignore_ascii_case("auto") || voice.language.trim().is_empty() {
            None
        } else {
            Some(voice.language.clone())
        };
    let vault = default_secret_vault(&data_dir);
    let model_client = if voice.engine == "model"
        && let Some(provider) = voice.find_provider(None)
    {
        let key = resolve_secret(vault.as_ref(), &provider.key_name);
        let endpoint = provider
            .detected_endpoint
            .clone()
            .unwrap_or_else(|| provider.base_url.clone());
        let protocol = VoiceProtocol::parse(provider.effective_protocol());
        match UniversalTranscriber::new(
            endpoint,
            key,
            provider.model_id.clone(),
            protocol,
            voice_lang.clone(),
        ) {
            Ok(client) => Some(client),
            Err(err) => {
                warn!(error = %err, "voice model client initialization failed");
                if let Some(ov) = &overlay {
                    let msg = match active_lang() {
                        Lang::ZhCn => format!("语音识别初始化失败：{err}"),
                        Lang::EnUs => format!("Voice recognition init failed: {err}"),
                        Lang::ZhTw => format!("語音辨識初始化失敗：{err}"),
                        Lang::JaJp => format!("音声認識の初期化に失敗：{err}"),
                    };
                    ov.show_toast(msg, true, 4200);
                }
                None
            }
        }
    } else {
        None
    };
    let system_client = SystemSpeechRecognizer::new(voice_lang);

    while let Some(segment) = segments.recv().await {
        if segment.duration_ms < 250 {
            continue;
        }
        let transcript = tokio::time::timeout(Duration::from_secs(20), async {
            if let Some(client) = &model_client {
                client.transcribe(&segment).await
            } else {
                system_client.transcribe(&segment).await
            }
        })
        .await;
        let transcript = match transcript {
            Ok(inner) => inner,
            Err(_) => Err(anyhow::anyhow!(
                "{}",
                pick(
                    active_lang(),
                    "语音识别超时，请重试",
                    "Voice recognition timed out, please try again",
                    "語音辨識逾時，請重試",
                    "音声認識がタイムアウトしました。もう一度お試しください",
                )
            )),
        };
        match transcript {
            Ok(text) if !text.trim().is_empty() => {
                let clean = text.trim().to_string();
                info!(text = %clean, "voice transcript recognized");
                if let Some(ov) = &overlay {
                    let msg = match active_lang() {
                        Lang::ZhCn => format!("听到：「{clean}」"),
                        Lang::EnUs => format!("Heard: \"{clean}\""),
                        Lang::ZhTw => format!("聽到：「{clean}」"),
                        Lang::JaJp => format!("認識結果：「{clean}」"),
                    };
                    ov.show_toast(msg, false, 2600);
                }
                dispatch_voice_text(ball_hwnd_raw, clean);
            }
            Ok(_) => {
                info!(
                    duration_ms = segment.duration_ms,
                    "voice transcript returned empty"
                );
                if let Some(ov) = &overlay {
                    ov.show_toast(
                        pick(
                            active_lang(),
                            "未识别到清晰语音，请再试一次",
                            "No clear speech detected, please try again",
                            "未辨識到清晰語音，請再試一次",
                            "明瞭な音声を認識できませんでした。もう一度お試しください",
                        ),
                        true,
                        2400,
                    );
                }
            }
            Err(err) => {
                warn!(error = %err, "voice transcription failed");
                if let Some(ov) = &overlay {
                    let msg = match active_lang() {
                        Lang::ZhCn => format!("语音识别失败：{err}"),
                        Lang::EnUs => format!("Voice transcription failed: {err}"),
                        Lang::ZhTw => format!("語音辨識失敗：{err}"),
                        Lang::JaJp => format!("音声文字起こしに失敗：{err}"),
                    };
                    ov.show_toast(msg, true, 4200);
                }
            }
        }
    }
}

struct RealtimeVoiceRequest {
    base_url: String,
    api_key: Option<String>,
    model: String,
    language: Option<String>,
    protocol: RealtimeVoiceProtocol,
}

type CachedKeepAliveAsr = (String, Arc<KeepAliveRealtimeWorker>);
type CachedMcpMap = HashMap<String, (String, Arc<dyn ToolProvider>)>;

static KEEPALIVE_ASR: OnceLock<Mutex<Option<CachedKeepAliveAsr>>> = OnceLock::new();
static MCP_CLIENT_CACHE: OnceLock<tokio::sync::Mutex<CachedMcpMap>> = OnceLock::new();

/// Convert a persisted [`McpServerEntry`] into a runtime [`McpConnectionSpec`], resolving
/// bearer tokens and `${SECRET_NAME}` env placeholders from the OS encrypted secret vault.
pub fn mcp_entry_to_spec(entry: &McpServerEntry, vault: &dyn SecretVault) -> McpConnectionSpec {
    let bearer_token = if entry.token_key_name.trim().is_empty() {
        None
    } else {
        resolve_secret(vault, entry.token_key_name.trim())
    };
    let env: Vec<(String, String)> = entry
        .env
        .iter()
        .map(|(k, v)| {
            let resolved =
                if let Some(inner) = v.strip_prefix("${").and_then(|s| s.strip_suffix('}')) {
                    resolve_secret(vault, inner.trim()).unwrap_or_else(|| v.clone())
                } else {
                    v.clone()
                };
            (k.clone(), resolved)
        })
        .collect();
    McpConnectionSpec {
        name: entry.name.clone(),
        transport: entry.transport.clone(),
        command: entry.command.clone(),
        args: entry.args.clone(),
        env,
        url: entry.url.clone(),
        bearer_token,
        timeout_secs: entry.timeout_secs,
    }
}

/// Clear cached live MCP client handles after MCP configuration changes in Control Center.
pub fn invalidate_mcp_cache(runtime: &tokio::runtime::Handle) {
    if let Some(cache) = MCP_CLIENT_CACHE.get() {
        runtime.spawn(async move {
            cache.lock().await.clear();
        });
    }
}

async fn mount_configured_mcp_servers(
    registry: &mut ToolRegistry,
    entries: &[McpServerEntry],
    vault: &dyn SecretVault,
) {
    let cache = MCP_CLIENT_CACHE.get_or_init(|| tokio::sync::Mutex::new(HashMap::new()));
    for entry in entries.iter().filter(|m| m.enabled) {
        let spec = mcp_entry_to_spec(entry, vault);
        let fingerprint = format!(
            "{}|{}|{:?}|{}|{}|{}",
            spec.transport,
            spec.command,
            spec.args,
            spec.url,
            spec.timeout_secs,
            spec.bearer_token.as_ref().map_or(0, String::len)
        );
        let cached = {
            let guard = cache.lock().await;
            guard
                .get(&entry.name)
                .filter(|(fp, _)| fp == &fingerprint)
                .map(|(_, p)| p.clone())
        };
        if let Some(provider) = cached {
            registry.register(entry.name.clone(), provider);
            continue;
        }
        match connect_mcp_server(&spec).await {
            Ok(provider) => {
                info!(server = %entry.name, transport = %entry.transport, "mounted external MCP server");
                cache
                    .lock()
                    .await
                    .insert(entry.name.clone(), (fingerprint, provider.clone()));
                registry.register(entry.name.clone(), provider);
            }
            Err(err) => {
                warn!(
                    server = %entry.name,
                    error = %err,
                    "external MCP server failed to connect; continuing without it"
                );
            }
        }
    }
}
static OPEN_MIC_GATE: OnceLock<Arc<tokio::sync::Mutex<OpenMicGate>>> = OnceLock::new();
static SHARED_STEERING: OnceLock<Arc<SteeringController>> = OnceLock::new();
static SHARED_TASK_RUNNING: OnceLock<Arc<AtomicBool>> = OnceLock::new();
static SHARED_PLATFORM: OnceLock<Arc<dyn PlatformBackend>> = OnceLock::new();

fn get_or_spawn_keepalive_asr(request: &RealtimeVoiceRequest) -> Arc<KeepAliveRealtimeWorker> {
    let key_str = request.api_key.as_deref().unwrap_or_default();
    let cache_key = format!(
        "{}|{}|{:?}|{:?}|{}",
        request.base_url.trim(),
        request.model.trim(),
        request.language,
        request.protocol,
        key_str.len()
    );
    let cell = KEEPALIVE_ASR.get_or_init(|| Mutex::new(None));
    if let Ok(mut guard) = cell.lock() {
        if let Some((existing_key, worker)) = guard.as_ref()
            && *existing_key == cache_key
            && worker.state() != swoop_voice::KeepAliveState::Shutdown
        {
            return worker.clone();
        }
        let config = KeepAliveConfig::new(
            request.base_url.clone(),
            key_str.to_string(),
            request.model.clone(),
            request.language.clone(),
            request.protocol,
        );
        let worker = Arc::new(KeepAliveRealtimeWorker::spawn(config));
        *guard = Some((cache_key, worker.clone()));
        return worker;
    }
    Arc::new(KeepAliveRealtimeWorker::spawn(KeepAliveConfig::new(
        request.base_url.clone(),
        key_str.to_string(),
        request.model.clone(),
        request.language.clone(),
        request.protocol,
    )))
}

async fn run_realtime_voice_session(
    request: RealtimeVoiceRequest,
    audio: tokio::sync::mpsc::UnboundedReceiver<Vec<i16>>,
    ball_hwnd_raw: isize,
    overlay: Option<OverlayHandle>,
) -> bool {
    let worker = get_or_spawn_keepalive_asr(&request);
    let (event_tx, mut event_rx) = tokio::sync::mpsc::unbounded_channel();
    let worker_for_task = worker.clone();
    let session_task =
        tokio::spawn(async move { worker_for_task.transcribe_stream(audio, event_tx).await });

    let mut received_final = false;
    let mut speculative_opened_app: Option<String> = None;

    while let Some(event) = event_rx.recv().await {
        match event {
            RealtimeVoiceEvent::Partial(text) if !text.is_empty() => {
                if let Some(steering) = SHARED_STEERING.get() {
                    match steering.submit_partial_speech(&text) {
                        SteeringEvent::SpeculativeCancelled { trigger, .. } => {
                            info!(%trigger, "speculative partial speech retracted");
                            speculative_opened_app = None;
                            if let Some(ov) = &overlay {
                                ov.show_toast(
                                    pick(
                                        active_lang(),
                                        "已撤回前半句指令",
                                        "Retracted earlier partial command",
                                        "已撤回前半句指令",
                                        "直前の音声指示を取り消しました",
                                    ),
                                    false,
                                    1600,
                                );
                            }
                        }
                        SteeringEvent::SpeculativeUpdate { open_utterance, .. } => {
                            if let Some(ov) = &overlay {
                                let msg = match active_lang() {
                                    Lang::ZhCn => format!("识别中：「{open_utterance}」"),
                                    Lang::EnUs => format!("Transcribing: \"{open_utterance}\""),
                                    Lang::ZhTw => format!("辨識中：「{open_utterance}」"),
                                    Lang::JaJp => format!("認識中：「{open_utterance}」"),
                                };
                                ov.show_toast(msg, false, 1200);
                            }
                            let idle = SHARED_TASK_RUNNING
                                .get()
                                .is_none_or(|flag| !flag.load(Ordering::SeqCst));
                            if idle
                                && speculative_opened_app.is_none()
                                && let Some(fp) =
                                    swoop_core::fast_path::match_local_fast_path(&open_utterance)
                                && let AgentAction::OpenApp { ref app_name } = fp.action
                                && let Some(plat) = SHARED_PLATFORM.get()
                            {
                                let app = app_name.clone();
                                let action = fp.action.clone();
                                let plat = plat.clone();
                                speculative_opened_app = Some(app.clone());
                                info!(%app, "speculatively opening app while user is still speaking");
                                if let Some(ov) = &overlay {
                                    let msg = match active_lang() {
                                        Lang::ZhCn => format!("抢跑打开：{app}…"),
                                        Lang::EnUs => format!("Pre-launching: {app}…"),
                                        Lang::ZhTw => format!("搶先開啟：{app}…"),
                                        Lang::JaJp => format!("先行起動：{app}…"),
                                    };
                                    ov.show_toast(msg, false, 1800);
                                }
                                tokio::spawn(async move {
                                    let _ = plat.execute_action(&action, false).await;
                                });
                            }
                        }
                        _ => {}
                    }
                } else if let Some(ov) = &overlay {
                    let msg = match active_lang() {
                        Lang::ZhCn => format!("识别中：「{text}」"),
                        Lang::EnUs => format!("Transcribing: \"{text}\""),
                        Lang::ZhTw => format!("辨識中：「{text}」"),
                        Lang::JaJp => format!("認識中：「{text}」"),
                    };
                    ov.show_toast(msg, false, 1200);
                }
            }
            RealtimeVoiceEvent::Partial(_) => {}
            RealtimeVoiceEvent::Final(text) if !text.is_empty() => {
                received_final = true;
                if let Some(steering) = SHARED_STEERING.get() {
                    let _ = steering.finish_speech(&text);
                }
                // Avoid re-launching a standalone `open_app` that was already speculatively opened.
                let already_done = speculative_opened_app.as_ref().is_some_and(|opened| {
                    swoop_core::fast_path::match_local_fast_path(&text).is_some_and(|fp| {
                        matches!(&fp.action, AgentAction::OpenApp { app_name } if app_name.eq_ignore_ascii_case(opened))
                    })
                });
                if already_done {
                    if let Some(ov) = &overlay {
                        let msg = match active_lang() {
                            Lang::ZhCn => format!("已打开：「{text}」"),
                            Lang::EnUs => format!("Opened: \"{text}\""),
                            Lang::ZhTw => format!("已開啟：「{text}」"),
                            Lang::JaJp => format!("起動済み：「{text}」"),
                        };
                        ov.show_toast(msg, false, 2200);
                    }
                } else {
                    if let Some(ov) = &overlay {
                        let msg = match active_lang() {
                            Lang::ZhCn => format!("听到：「{text}」"),
                            Lang::EnUs => format!("Heard: \"{text}\""),
                            Lang::ZhTw => format!("聽到：「{text}」"),
                            Lang::JaJp => format!("認識結果：「{text}」"),
                        };
                        ov.show_toast(msg, false, 2600);
                    }
                    dispatch_voice_text(ball_hwnd_raw, text);
                }
            }
            RealtimeVoiceEvent::Final(_) => {}
            RealtimeVoiceEvent::Error(message) => {
                warn!(error = %message, "realtime ASR provider returned an error event");
                if let Some(ov) = &overlay {
                    let msg = match active_lang() {
                        Lang::ZhCn => format!("实时语音识别失败：{message}"),
                        Lang::EnUs => format!("Realtime ASR failed: {message}"),
                        Lang::ZhTw => format!("即時語音辨識失敗：{message}"),
                        Lang::JaJp => format!("リアルタイム音声認識に失敗：{message}"),
                    };
                    ov.show_toast(msg, true, 4200);
                }
            }
        }
    }
    match session_task.await {
        Ok(Ok(Some(fallback_final))) if !received_final && !fallback_final.trim().is_empty() => {
            if let Some(steering) = SHARED_STEERING.get() {
                let _ = steering.finish_speech(&fallback_final);
            }
            if let Some(ov) = &overlay {
                let trimmed = fallback_final.trim();
                let msg = match active_lang() {
                    Lang::ZhCn => format!("听到：「{trimmed}」"),
                    Lang::EnUs => format!("Heard: \"{trimmed}\""),
                    Lang::ZhTw => format!("聽到：「{trimmed}」"),
                    Lang::JaJp => format!("認識結果：「{trimmed}」"),
                };
                ov.show_toast(msg, false, 2600);
            }
            dispatch_voice_text(ball_hwnd_raw, fallback_final.trim().to_string());
            true
        }
        Ok(Ok(_)) => received_final,
        Ok(Err(err)) => {
            warn!(error = %err, "keep-alive realtime voice session failed");
            received_final
        }
        Err(err) => {
            warn!(error = %err, "keep-alive realtime voice task failed");
            received_final
        }
    }
}

fn run_voice_capture_session(
    ball_hwnd_raw: isize,
    runtime: &tokio::runtime::Handle,
    agent_state: &Arc<AtomicU8>,
    overlay: &Option<OverlayHandle>,
    mut is_active: impl FnMut() -> bool,
) {
    let data_dir = default_data_dir();
    let cfg = SwoopConfig::load_or_default(data_dir.join("config.toml")).unwrap_or_default();
    if cfg.voice.engine == "disabled" {
        if let Some(ov) = overlay {
            ov.show_toast(
                pick(
                    resolve_language(&cfg.language),
                    "语音识别已关闭，请在控制中心开启后重试",
                    "Voice recognition is disabled. Enable it in Control Center first.",
                    "語音辨識已關閉，請在控制中心開啟後重試",
                    "音声認識は無効です。コントロールセンターで有効にしてください。",
                ),
                true,
                3000,
            );
        }
        while is_active() {
            std::thread::sleep(Duration::from_millis(40));
        }
        return;
    }
    let Some(microphone_lease) = MicrophoneLease::try_acquire() else {
        warn!("microphone lease busy; ignoring overlapping voice trigger");
        while is_active() {
            std::thread::sleep(Duration::from_millis(40));
        }
        return;
    };
    spawn_model_warmup(runtime);

    let lang = resolve_language(&cfg.language);
    let listen_msg = match lang {
        Lang::ZhCn => "正在聆听…（说话后松开或点击停止发送）",
        Lang::ZhTw => "正在聆聽…（說話後放開或點擊停止傳送）",
        Lang::JaJp => "音声入力中…（話し終えたら離すか停止を押してください）",
        Lang::EnUs => "Listening… (release or click stop to send)",
    };
    agent_state.store(encode_state(AgentState::Listening), Ordering::SeqCst);
    unsafe {
        let _ = PostMessageW(
            Some(HWND(ball_hwnd_raw as *mut core::ffi::c_void)),
            WM_STATE_UPDATED,
            WPARAM(0),
            LPARAM(0),
        );
    }
    if let Some(ov) = overlay {
        ov.show_toast(listen_msg, false, 10_000);
    }

    let preferred_mic = if cfg.voice.microphone.trim().is_empty() {
        None
    } else {
        Some(cfg.voice.microphone.as_str())
    };
    let voice_lang = if cfg.voice.language.eq_ignore_ascii_case("auto")
        || cfg.voice.language.trim().is_empty()
    {
        None
    } else {
        Some(cfg.voice.language.clone())
    };
    let vault = default_secret_vault(&data_dir);
    let realtime_provider = if cfg.voice.engine == "model" {
        cfg.voice.find_provider(None).and_then(|provider| {
            let protocol = RealtimeVoiceProtocol::parse(provider.effective_protocol())?;
            let key = resolve_secret(vault.as_ref(), &provider.key_name);
            Some((
                provider
                    .detected_endpoint
                    .clone()
                    .unwrap_or_else(|| provider.base_url.clone()),
                key,
                provider.model_id.clone(),
                protocol,
            ))
        })
    } else {
        None
    };

    let vad_emitted = Arc::new(AtomicBool::new(false));
    let (recorded, realtime_fallback) =
        if let Some((endpoint, key, model, protocol)) = realtime_provider {
            let (audio_tx, audio_rx) = tokio::sync::mpsc::unbounded_channel();
            let realtime_task = runtime.spawn(run_realtime_voice_session(
                RealtimeVoiceRequest {
                    base_url: endpoint,
                    api_key: key,
                    model,
                    language: voice_lang,
                    protocol,
                },
                audio_rx,
                ball_hwnd_raw,
                overlay.clone(),
            ));
            let emitted_flag = vad_emitted.clone();
            let recorded = record_pcm16_while_streaming(
                preferred_mic,
                25_000,
                is_active,
                |chunk| {
                    let _ = audio_tx.send(chunk);
                },
                |_| {
                    emitted_flag.store(true, Ordering::SeqCst);
                },
            );
            drop(microphone_lease);
            drop(audio_tx);
            let realtime_succeeded = runtime.block_on(realtime_task).unwrap_or(false);
            (recorded, !realtime_succeeded)
        } else {
            let (segment_tx, segment_rx) = tokio::sync::mpsc::unbounded_channel();
            runtime.spawn(transcribe_voice_segments(
                segment_rx,
                data_dir.clone(),
                cfg.voice.clone(),
                ball_hwnd_raw,
                overlay.clone(),
            ));
            let emitted_flag = vad_emitted.clone();
            let recorded =
                record_pcm16_while_with_segments(preferred_mic, 25_000, is_active, |segment| {
                    emitted_flag.store(true, Ordering::SeqCst);
                    let _ = segment_tx.send(segment);
                });
            drop(microphone_lease);
            drop(segment_tx);
            (recorded, false)
        };

    agent_state.store(encode_state(AgentState::Idle), Ordering::SeqCst);
    unsafe {
        let _ = PostMessageW(
            Some(HWND(ball_hwnd_raw as *mut core::ffi::c_void)),
            WM_STATE_UPDATED,
            WPARAM(0),
            LPARAM(0),
        );
    }

    let segment = match recorded {
        Ok(seg) => seg,
        Err(err) => {
            warn!(error = %err, "microphone capture failed");
            if let Some(ov) = overlay {
                let msg = match lang {
                    Lang::ZhCn => format!("麦克风录音失败：{err}"),
                    Lang::EnUs => format!("Microphone recording failed: {err}"),
                    Lang::ZhTw => format!("麥克風錄音失敗：{err}"),
                    Lang::JaJp => format!("マイク録音に失敗：{err}"),
                };
                ov.show_toast(msg, true, 3600);
            }
            return;
        }
    };

    if segment.duration_ms < 250 {
        if let Some(ov) = overlay {
            ov.show_toast(
                pick(
                    lang,
                    "按住或录音时间太短，请再试一次",
                    "Recording was too short, please hold longer and try again",
                    "按住或錄音時間太短，請再試一次",
                    "録音時間が短すぎます。もう一度長めに話してください",
                ),
                true,
                2200,
            );
        }
        return;
    }

    // Fallback when VAD missed quiet speech or realtime transport produced no transcript:
    // always pass the full recorded speech buffer to batch transcription unless audio is pure silence.
    if realtime_fallback || !vad_emitted.load(Ordering::SeqCst) {
        let rms = LocalVad::rms(&segment.pcm16);
        info!(
            duration_ms = segment.duration_ms,
            rms, realtime_fallback, "voice capture fallback dispatching full buffer"
        );
        if rms < 0.0012 {
            if let Some(ov) = overlay {
                ov.show_toast(
                    pick(
                        lang,
                        "未检测到麦克风声音（音量过低或已静音），请检查输入设备",
                        "No microphone audio detected (too quiet or muted). Check your input device.",
                        "未偵測到麥克風聲音（音量過低或已靜音），請檢查輸入裝置",
                        "マイク音声を検出できません（音量が低すぎるかミュート中）。入力デバイスを確認してください。",
                    ),
                    true,
                    3200,
                );
            }
            return;
        }
        let (segment_tx, segment_rx) = tokio::sync::mpsc::unbounded_channel();
        runtime.spawn(transcribe_voice_segments(
            segment_rx,
            data_dir,
            cfg.voice,
            ball_hwnd_raw,
            overlay.clone(),
        ));
        let _ = segment_tx.send(segment);
    }
}

pub fn toggle_palette_voice_recording() -> bool {
    if PALETTE_VOICE_ACTIVE
        .compare_exchange(true, false, Ordering::SeqCst, Ordering::SeqCst)
        .is_ok()
    {
        return false;
    }
    let ctx = UI_STATE.with(|c| {
        c.borrow().as_ref().map(|s| {
            (
                s.ball_hwnd.0 as isize,
                s.runtime.clone(),
                s.agent_state.clone(),
                s.overlay.clone(),
            )
        })
    });
    let Some((ball_hwnd_raw, runtime, agent_state, overlay)) = ctx else {
        return false;
    };
    PALETTE_VOICE_ACTIVE.store(true, Ordering::SeqCst);
    let _ = std::thread::Builder::new()
        .name("swoop-palette-voice".into())
        .spawn(move || {
            run_voice_capture_session(ball_hwnd_raw, &runtime, &agent_state, &overlay, || {
                PALETTE_VOICE_ACTIVE.load(Ordering::Relaxed)
            });
            PALETTE_VOICE_ACTIVE.store(false, Ordering::SeqCst);
            command_box::notify_voice_state(false);
        });
    true
}

pub fn stop_palette_voice_recording() {
    PALETTE_VOICE_ACTIVE.store(false, Ordering::SeqCst);
}

fn spawn_ptt_voice_thread(
    ball_hwnd: HWND,
    runtime: tokio::runtime::Handle,
    agent_state: Arc<AtomicU8>,
    overlay: Option<OverlayHandle>,
) {
    let ball_hwnd_raw = ball_hwnd.0 as isize;
    let _ = std::thread::Builder::new()
        .name("swoop-ptt-voice".into())
        .spawn(move || {
            let is_voice_hotkey_down = || unsafe {
                (GetAsyncKeyState(VOICE_HOTKEY_VK.load(Ordering::Relaxed)) as u16 & 0x8000) != 0
            };
            loop {
                std::thread::sleep(Duration::from_millis(35));
                if !is_voice_hotkey_down() {
                    continue;
                }
                info!("global voice hotkey pressed; starting capture");
                run_voice_capture_session(
                    ball_hwnd_raw,
                    &runtime,
                    &agent_state,
                    &overlay,
                    is_voice_hotkey_down,
                );
            }
        });
}

fn spawn_open_mic_thread(
    ball_hwnd: HWND,
    runtime: tokio::runtime::Handle,
    overlay: Option<OverlayHandle>,
    task_running: Arc<AtomicBool>,
    gate: Arc<tokio::sync::Mutex<OpenMicGate>>,
) {
    let ball_hwnd_raw = ball_hwnd.0 as isize;
    let _ = std::thread::Builder::new()
        .name("swoop-open-mic".into())
        .spawn(move || {
            let is_voice_hotkey_down = || unsafe {
                (GetAsyncKeyState(VOICE_HOTKEY_VK.load(Ordering::Relaxed)) as u16 & 0x8000) != 0
            };
            loop {
                std::thread::sleep(Duration::from_millis(350));
                if is_voice_hotkey_down() || task_running.load(Ordering::SeqCst) {
                    continue;
                }
                let data_dir = default_data_dir();
                let cfg =
                    SwoopConfig::load_or_default(data_dir.join("config.toml")).unwrap_or_default();
                if cfg.voice.engine == "disabled" || cfg.voice.mode != "continuous_vad" {
                    continue;
                }
                let Some(_lease) = MicrophoneLease::try_acquire() else {
                    continue;
                };
                let preferred_mic = if cfg.voice.microphone.trim().is_empty() {
                    None
                } else {
                    Some(cfg.voice.microphone.clone())
                };
                let voice_cfg = cfg.voice.clone();
                let (seg_tx, mut seg_rx) = tokio::sync::mpsc::unbounded_channel::<SpeechSegment>();
                let gate_for_rx = gate.clone();
                let ov_for_rx = overlay.clone();
                let data_dir_for_rx = data_dir.clone();
                let consumer = runtime.spawn(async move {
                    let voice_lang = if voice_cfg.language.eq_ignore_ascii_case("auto")
                        || voice_cfg.language.trim().is_empty()
                    {
                        None
                    } else {
                        Some(voice_cfg.language.clone())
                    };
                    let vault = default_secret_vault(&data_dir_for_rx);
                    let model_client = if voice_cfg.engine == "model"
                        && let Some(provider) = voice_cfg.find_provider(None)
                    {
                        let key = resolve_secret(vault.as_ref(), &provider.key_name);
                        let endpoint = provider
                            .detected_endpoint
                            .clone()
                            .unwrap_or_else(|| provider.base_url.clone());
                        let protocol = VoiceProtocol::parse(provider.effective_protocol());
                        UniversalTranscriber::new(
                            endpoint,
                            key,
                            provider.model_id.clone(),
                            protocol,
                            voice_lang.clone(),
                        )
                        .ok()
                    } else {
                        None
                    };
                    let system_client = SystemSpeechRecognizer::new(voice_lang);

                    while let Some(seg) = seg_rx.recv().await {
                        if seg.duration_ms < 250 || LocalVad::rms(&seg.pcm16) < 0.0015 {
                            continue;
                        }
                        let text_res = tokio::time::timeout(Duration::from_secs(15), async {
                            if let Some(client) = &model_client {
                                client.transcribe(&seg).await
                            } else {
                                system_client.transcribe(&seg).await
                            }
                        })
                        .await;
                        let Ok(Ok(raw_text)) = text_res else {
                            continue;
                        };
                        let trimmed = raw_text.trim();
                        if trimmed.is_empty() {
                            continue;
                        }
                        let outcome = gate_for_rx.lock().await.handle_transcript(trimmed).await;
                        match outcome {
                            GateOutcome::AcceptedIdle { utterance, .. }
                            | GateOutcome::Forwarded { utterance, .. }
                                if !utterance.is_empty() =>
                            {
                                if let Some(ov) = &ov_for_rx {
                                    let msg = match active_lang() {
                                        Lang::ZhCn => format!("听到：「{utterance}」"),
                                        Lang::EnUs => format!("Heard: \"{utterance}\""),
                                        Lang::ZhTw => format!("聽到：「{utterance}」"),
                                        Lang::JaJp => format!("認識結果：「{utterance}」"),
                                    };
                                    ov.show_toast(msg, false, 2400);
                                }
                                dispatch_voice_text(ball_hwnd_raw, utterance);
                            }
                            GateOutcome::Filtered { decision } => {
                                info!(
                                    reason = %decision.reason,
                                    "open-mic gate ignored unaddressed background speech"
                                );
                            }
                            _ => {}
                        }
                    }
                });

                let mut last_cfg_check = Instant::now();
                let mut mode_still_open = true;
                let gate_for_audio = gate.clone();
                let rt_for_audio = runtime.clone();
                let _ = stream_microphone_pcm16(
                    preferred_mic.as_deref(),
                    TARGET_SAMPLE_RATE,
                    || {
                        if is_voice_hotkey_down() || task_running.load(Ordering::SeqCst) {
                            return false;
                        }
                        if last_cfg_check.elapsed() >= Duration::from_secs(2) {
                            last_cfg_check = Instant::now();
                            if let Ok(latest) =
                                SwoopConfig::load_or_default(data_dir.join("config.toml"))
                            {
                                mode_still_open = latest.voice.engine != "disabled"
                                    && latest.voice.mode == "continuous_vad";
                            }
                        }
                        mode_still_open
                    },
                    |chunk| {
                        let maybe_seg = rt_for_audio
                            .block_on(async { gate_for_audio.lock().await.push_audio(&chunk) });
                        if let Some(seg) = maybe_seg {
                            let _ = seg_tx.send(seg);
                        }
                    },
                );
                drop(seg_tx);
                let _ = runtime.block_on(consumer);
            }
        });
}

fn to_policy_config(stored: &StoredPolicyConfig) -> PolicyConfig {
    PolicyConfig {
        denied_processes: stored.denied_processes.clone(),
        allowed_processes: Vec::new(),
        confirm_title_keywords: stored.confirm_title_keywords.clone(),
        denied_tools: Vec::new(),
        confirm_tool_patterns: stored.confirm_tool_patterns.clone(),
        max_session_cost_usd: stored.max_session_cost_usd,
        max_steps_per_task: stored.max_steps_per_task,
    }
}

/// Launch the transparent flying butterfly cursor, branded tray icon, Command Palette,
/// F8 push-to-talk voice listener, and Control Center.
pub fn run_desktop_ui(runtime: tokio::runtime::Handle) -> Result<()> {
    let data_dir = default_data_dir();
    let store = Arc::new(SqliteStore::open(data_dir.join("swoop.db"))?);
    let config = SwoopConfig::load_or_default(data_dir.join("config.toml"))?;
    set_voice_hotkey(&config.voice_hotkey);
    swoop_platform::win::hook::set_cancel_hotkey(&config.cancel_hotkey);
    let vault = default_secret_vault(&data_dir);
    let platform = default_platform();

    let lang = resolve_language(&config.language);
    let theme = resolve_theme(&config.theme);
    let has_any_key = config.providers.iter().any(|p| {
        if p.protocol.eq_ignore_ascii_case("chatgpt_oauth") {
            chatgpt_oauth_status(vault.as_ref(), &p.key_name).logged_in
        } else {
            resolve_secret(vault.as_ref(), &p.key_name).is_some()
        }
    });

    let agent_state = Arc::new(AtomicU8::new(encode_state(AgentState::Idle)));
    let teach_mode = Arc::new(AtomicBool::new(config.default_teach_mode));
    let canvas_px = ball_canvas_px();

    unsafe {
        let hmodule = GetModuleHandleW(None).context("GetModuleHandleW")?;
        let hinstance = HINSTANCE(hmodule.0);

        let wc = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(ball_wnd_proc),
            hInstance: hinstance,
            hCursor: LoadCursorW(None, IDC_HAND).unwrap_or_default(),
            lpszClassName: w!("SwoopFloatingBall"),
            ..Default::default()
        };
        if RegisterClassExW(&wc) == 0 {
            anyhow::bail!("RegisterClassExW for SwoopFloatingBall failed");
        }

        let screen_w = GetSystemMetrics(SM_CXSCREEN).max(800);
        let default_x = (screen_w - canvas_px) / 2;
        let default_y = 20;
        let (ball_x, ball_y) = parse_saved_pos(
            store.get_preference(PREF_BALL_POS).ok().flatten(),
            default_x,
            default_y,
            canvas_px,
        );

        let ball_hwnd = CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_LAYERED,
            w!("SwoopFloatingBall"),
            w!("Swoop"),
            WS_POPUP | WS_VISIBLE,
            ball_x,
            ball_y,
            canvas_px,
            canvas_px,
            None,
            None,
            Some(hinstance),
            None,
        )
        .context("create floating butterfly window")?;

        let _ = SetWindowDisplayAffinity(ball_hwnd, WDA_EXCLUDEFROMCAPTURE);

        // Pre-render idle and hover transparent crystal butterfly sprites once!
        let cached_idle = rasterize_butterfly_bgra(canvas_px, 0, theme, false, 0.0, 0.0, false);
        let cached_hover = rasterize_butterfly_bgra(canvas_px, 0, theme, true, 0.0, 0.0, false);
        blit_layered_bgra(ball_hwnd, canvas_px, &cached_idle);

        set_active_lang(lang);
        add_or_update_tray_icon(ball_hwnd, hinstance, lang, false)?;
        let overlay = OverlayHandle::create(hinstance);
        if let Some(ov) = &overlay {
            ov.set_theme(theme);
        }
        let confirm_prompt = ConfirmPromptHandle::create(hinstance);
        if let Some(cp) = &confirm_prompt {
            cp.set_theme_and_lang(theme, lang);
        }
        let tracker_service = overlay
            .clone()
            .map(|ov| AnnotationTrackerService::spawn(runtime.clone(), platform.clone(), ov));

        let shared_steering = Arc::new(SteeringController::new());
        let shared_task_running = Arc::new(AtomicBool::new(false));
        let _ = SHARED_STEERING.set(shared_steering.clone());
        let _ = SHARED_TASK_RUNNING.set(shared_task_running.clone());
        let _ = SHARED_PLATFORM.set(platform.clone());

        let open_mic_gate = Arc::new(tokio::sync::Mutex::new(OpenMicGate::new(
            OpenMicGateConfig::default().with_standby_duration(Duration::from_secs(45)),
            shared_steering.clone(),
        )));
        let _ = OPEN_MIC_GATE.set(open_mic_gate.clone());

        spawn_ptt_voice_thread(
            ball_hwnd,
            runtime.clone(),
            agent_state.clone(),
            overlay.clone(),
        );
        spawn_open_mic_thread(
            ball_hwnd,
            runtime.clone(),
            overlay.clone(),
            shared_task_running.clone(),
            open_mic_gate,
        );

        UI_STATE.with(|cell| {
            *cell.borrow_mut() = Some(DesktopUiState {
                hinstance,
                ball_hwnd,
                canvas_px,
                overlay,
                confirm_prompt,
                tracker_service,
                store: store.clone(),
                platform,
                steering: shared_steering,
                runtime: runtime.clone(),
                agent_state,
                task_running: shared_task_running,
                teach_mode,
                lang,
                theme,
                cached_idle,
                cached_hover,
                hovered: false,
                dragging: false,
                drag_moved: false,
                drag_start_cursor: POINT::default(),
                drag_start_window: POINT::default(),
                home_pos: POINT {
                    x: ball_x,
                    y: ball_y,
                },
                flight: None,
                flap_phase: 0.0,
                flight_tick: 0,
                click_through: false,
            });
        });

        command_box::init_command_box(hinstance, ball_hwnd, store.clone());

        if has_any_key {
            spawn_model_warmup(&runtime);
        }
        if !has_any_key || !config.onboarding_completed {
            control_center::open_control_center(hinstance, ball_hwnd, runtime);
        }

        info!(
            x = ball_x,
            y = ball_y,
            canvas_px,
            lang = lang.code(),
            theme = theme.as_str(),
            "Swoop transparent flying butterfly UI ready (F8 hold-to-talk enabled)"
        );

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        remove_tray_icon(ball_hwnd);
    }

    Ok(())
}

unsafe fn add_or_update_tray_icon(
    hwnd: HWND,
    hinstance: HINSTANCE,
    lang: Lang,
    modify: bool,
) -> Result<()> {
    let (_, small_icon) = load_butterfly_icons(hinstance);
    let mut nid = NOTIFYICONDATAW {
        cbSize: size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: 1,
        uFlags: NIF_MESSAGE | NIF_ICON | NIF_TIP,
        uCallbackMessage: WM_TRAY_ICON,
        hIcon: small_icon,
        ..Default::default()
    };
    let tip = native_strings(lang).tray_tooltip;
    for (dst, ch) in nid.szTip.iter_mut().zip(tip.encode_utf16()) {
        *dst = ch;
    }
    let op = if modify { NIM_MODIFY } else { NIM_ADD };
    let _ = unsafe { Shell_NotifyIconW(op, &nid) };
    Ok(())
}

unsafe fn remove_tray_icon(hwnd: HWND) {
    let nid = NOTIFYICONDATAW {
        cbSize: size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: 1,
        ..Default::default()
    };
    let _ = unsafe { Shell_NotifyIconW(NIM_DELETE, &nid) };
}

fn sync_all_surfaces() {
    invalidate_model_cache();
    if let Some(rt) = UI_STATE.with(|c| c.borrow().as_ref().map(|s| s.runtime.clone())) {
        spawn_model_warmup(&rt);
    }
    let cfg =
        SwoopConfig::load_or_default(default_data_dir().join("config.toml")).unwrap_or_default();
    let new_lang = resolve_language(&cfg.language);
    let new_theme = resolve_theme(&cfg.theme);
    set_active_lang(new_lang);

    let snapshot = UI_STATE.with(|cell| {
        let mut guard = cell.borrow_mut();
        let s = guard.as_mut()?;
        s.lang = new_lang;
        if let Some(ov) = &s.overlay {
            ov.set_theme(new_theme);
        }
        if let Some(cp) = &s.confirm_prompt {
            cp.set_theme_and_lang(new_theme, new_lang);
        }
        if s.theme != new_theme {
            s.theme = new_theme;
            s.cached_idle =
                rasterize_butterfly_bgra(s.canvas_px, 0, new_theme, false, 0.0, 0.0, false);
            s.cached_hover =
                rasterize_butterfly_bgra(s.canvas_px, 0, new_theme, true, 0.0, 0.0, false);
        }
        s.teach_mode
            .store(cfg.default_teach_mode, Ordering::Relaxed);
        let sprite = if s.hovered {
            s.cached_hover.clone()
        } else {
            s.cached_idle.clone()
        };
        Some((s.ball_hwnd, s.hinstance, s.canvas_px, sprite))
    });

    if let Some((ball_hwnd, hinstance, canvas_px, sprite)) = snapshot {
        unsafe {
            blit_layered_bgra(ball_hwnd, canvas_px, &sprite);
            let _ = add_or_update_tray_icon(ball_hwnd, hinstance, new_lang, true);
        }
        control_center::sync_theme_and_lang(new_lang, new_theme);
        command_box::sync_state();
    }
}

fn toggle_command_palette() {
    let ball = UI_STATE.with(|c| c.borrow().as_ref().map(|s| s.ball_hwnd));
    if let Some(ball_hwnd) = ball {
        command_box::toggle_command_box(ball_hwnd);
    }
}

fn show_context_menu(owner: HWND) {
    let (is_teach_mode, lang) = UI_STATE.with(|c| {
        c.borrow()
            .as_ref()
            .map(|s| (s.teach_mode.load(Ordering::Relaxed), s.lang))
            .unwrap_or((false, Lang::ZhCn))
    });
    let s = native_strings(lang);
    let to_wide =
        |txt: &str| -> Vec<u16> { txt.encode_utf16().chain(std::iter::once(0)).collect() };

    unsafe {
        let Ok(menu) = CreatePopupMenu() else {
            return;
        };
        let w_cmd = to_wide(s.menu_open_command);
        let w_ctrl = to_wide(s.menu_open_control);
        let w_teach = to_wide(s.menu_teach_mode);
        let w_stop = to_wide(s.menu_stop_task);
        let w_quit = to_wide(s.menu_quit);

        let _ = AppendMenuW(menu, MF_STRING, CMD_OPEN_INPUT, PCWSTR(w_cmd.as_ptr()));
        let _ = AppendMenuW(
            menu,
            MF_STRING,
            CMD_OPEN_CONTROL_CENTER,
            PCWSTR(w_ctrl.as_ptr()),
        );
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
        let teach_flag = if is_teach_mode {
            MF_CHECKED
        } else {
            MF_UNCHECKED
        };
        let _ = AppendMenuW(
            menu,
            MF_STRING | teach_flag,
            CMD_TOGGLE_TEACH_MODE,
            PCWSTR(w_teach.as_ptr()),
        );
        let _ = AppendMenuW(menu, MF_STRING, CMD_STOP_TASK, PCWSTR(w_stop.as_ptr()));
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
        let _ = AppendMenuW(menu, MF_STRING, CMD_QUIT, PCWSTR(w_quit.as_ptr()));

        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        let _ = SetForegroundWindow(owner);
        let _ = TrackPopupMenu(
            menu,
            TPM_LEFTALIGN | TPM_BOTTOMALIGN,
            pt.x,
            pt.y,
            None,
            owner,
            None,
        );
        let _ = DestroyMenu(menu);
    }
}

/// Rasterize the pure transparent crystal-origami butterfly into a 32-bit premultiplied BGRA buffer.
#[allow(clippy::too_many_arguments)]
fn rasterize_butterfly_bgra(
    canvas_px: i32,
    state_code: u8,
    theme: ResolvedTheme,
    hovered: bool,
    flap_phase: f32,
    tilt_rad: f32,
    flying: bool,
) -> Vec<u8> {
    let size = canvas_px as usize;
    let mut bgra = vec![0u8; size * size * 4];

    let cx = (size as f32) * 0.5;
    let cy = (size as f32) * 0.5 - (size as f32 * 0.025);

    let base_scale = if flying {
        0.78_f32
    } else if hovered {
        0.77_f32
    } else {
        0.72_f32
    };
    let icon_size = (size as f32) * base_scale;

    let active_work = flying || matches!(state_code, 1..=3);
    let flap_x = if active_work {
        0.82 + 0.18 * flap_phase.cos().abs()
    } else {
        1.0
    };
    let bob_y = if active_work {
        -2.5 * flap_phase.sin()
    } else if hovered {
        -1.5
    } else {
        0.0
    };

    let cos_t = tilt_rad.cos();
    let sin_t = tilt_rad.sin();

    let aura_alpha = if state_code == 4 {
        0.28_f32
    } else if active_work {
        0.24_f32
    } else if hovered {
        0.14_f32
    } else {
        0.0
    };
    let (aura_r, aura_g, aura_b) = match state_code {
        1 => (0.063_f32, 0.725_f32, 0.506_f32), // Listening: emerald
        4 => (0.961_f32, 0.620_f32, 0.043_f32), // WaitingConfirm: amber
        7 => (0.937_f32, 0.267_f32, 0.267_f32), // Error: crimson
        _ => (0.055_f32, 0.647_f32, 0.914_f32), // Crystal butterfly cyan
    };
    let aura_radius = icon_size * 0.56;
    let shadow_strength = match theme {
        ResolvedTheme::Light => 0.22_f32,
        ResolvedTheme::Dark => 0.42_f32,
    };
    let shadow_offset_y = (size as f32) * 0.042;
    let inv_w = 1.0 / (icon_size * flap_x);
    let inv_h = 1.0 / icon_size;

    for y in 0..size {
        let fy = y as f32 + 0.5;
        let dy = fy - (cy + bob_y);
        for x in 0..size {
            let fx = x as f32 + 0.5;
            let dx = fx - cx;

            let mut r = 0.0_f32;
            let mut g = 0.0_f32;
            let mut b = 0.0_f32;
            let mut a = 0.0_f32;

            if aura_alpha > 0.0 {
                let dist_sq = dx * dx + dy * dy;
                if dist_sq < aura_radius * aura_radius {
                    let t = 1.0 - (dist_sq.sqrt() / aura_radius);
                    let ga = t * t * t * aura_alpha;
                    blend_over(&mut r, &mut g, &mut b, &mut a, aura_r, aura_g, aura_b, ga);
                }
            }

            // During active flight use fast 1-tap shadow & 1-tap bilinear for <1ms frame time;
            // cached idle/hover frames use full 5-tap shadow + 4-tap supersampling!
            let sdy = dy - shadow_offset_y;
            let srx = dx * cos_t + sdy * sin_t;
            let sry = -dx * sin_t + sdy * cos_t;
            let su = 0.5 + srx * inv_w;
            let sv = 0.5 + sry * inv_h;
            if (-0.05..=1.05).contains(&su) && (-0.05..=1.05).contains(&sv) {
                let sa = if flying {
                    sample_butterfly_alpha_fast(su, sv)
                } else {
                    sample_butterfly_shadow_alpha(su, sv)
                };
                if sa > 0.004 {
                    blend_over(
                        &mut r,
                        &mut g,
                        &mut b,
                        &mut a,
                        0.02,
                        0.05,
                        0.12,
                        sa * shadow_strength,
                    );
                }
            }

            let rx = dx * cos_t + dy * sin_t;
            let ry = -dx * sin_t + dy * cos_t;
            let u = 0.5 + rx * inv_w;
            let v = 0.5 + ry * inv_h;
            if (0.0..1.0).contains(&u) && (0.0..1.0).contains(&v) {
                let (ir, ig, ib, ia) = if flying {
                    sample_butterfly_fast(u, v)
                } else {
                    sample_butterfly_bilinear(u, v, icon_size)
                };
                if ia > 0.0 {
                    blend_over(&mut r, &mut g, &mut b, &mut a, ir, ig, ib, ia);
                }
            }

            let off = (y * size + x) * 4;
            let pa = a.clamp(0.0, 1.0);
            bgra[off] = (b.clamp(0.0, 1.0) * pa * 255.0).round() as u8;
            bgra[off + 1] = (g.clamp(0.0, 1.0) * pa * 255.0).round() as u8;
            bgra[off + 2] = (r.clamp(0.0, 1.0) * pa * 255.0).round() as u8;
            bgra[off + 3] = (pa * 255.0).round() as u8;
        }
    }

    bgra
}

/// Present a pre-rendered 32-bit premultiplied BGRA sprite onto the layered butterfly window.
unsafe fn blit_layered_bgra(hwnd: HWND, canvas_px: i32, bgra: &[u8]) {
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
            biWidth: canvas_px,
            biHeight: -canvas_px,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };

    let mut bits: *mut core::ffi::c_void = std::ptr::null_mut();
    if let Ok(dib) =
        unsafe { CreateDIBSection(Some(mem_dc), &bmi, DIB_RGB_COLORS, &mut bits, None, 0) }
    {
        if !bits.is_null() {
            unsafe {
                std::ptr::copy_nonoverlapping(bgra.as_ptr(), bits as *mut u8, bgra.len());
            }
        }
        let prev = unsafe { SelectObject(mem_dc, dib.into()) };
        let src_pt = POINT { x: 0, y: 0 };
        let sz = SIZE {
            cx: canvas_px,
            cy: canvas_px,
        };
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
                None,
                Some(&sz),
                Some(mem_dc),
                Some(&src_pt),
                Default::default(),
                Some(&blend),
                ULW_ALPHA,
            );
            SelectObject(mem_dc, prev);
            let _ = DeleteObject(dib.into());
        }
    }

    unsafe {
        let _ = DeleteDC(mem_dc);
        ReleaseDC(None, screen_dc);
    }
}

fn sample_butterfly_alpha_fast(u: f32, v: f32) -> f32 {
    if !(0.0..=1.0).contains(&u) || !(0.0..=1.0).contains(&v) {
        return 0.0;
    }
    let (w, h, rgba) = butterfly_rgba_256();
    let px = (u * (*w - 1) as f32) as u32;
    let py = (v * (*h - 1) as f32) as u32;
    let idx = ((py * *w + px) * 4) as usize;
    rgba[idx + 3] as f32 / 255.0
}

fn sample_butterfly_fast(u: f32, v: f32) -> (f32, f32, f32, f32) {
    let (w, h, rgba) = butterfly_rgba_256();
    let su = u.clamp(0.0, 1.0) * (*w - 1) as f32;
    let sv = v.clamp(0.0, 1.0) * (*h - 1) as f32;
    let x0 = su as u32;
    let y0 = sv as u32;
    let x1 = (x0 + 1).min(*w - 1);
    let y1 = (y0 + 1).min(*h - 1);
    let fx = su - x0 as f32;
    let fy = sv - y0 as f32;

    let fetch = |px: u32, py: u32| -> (f32, f32, f32, f32) {
        let idx = ((py * *w + px) * 4) as usize;
        let a = rgba[idx + 3] as f32 / 255.0;
        (
            (rgba[idx] as f32 / 255.0) * a,
            (rgba[idx + 1] as f32 / 255.0) * a,
            (rgba[idx + 2] as f32 / 255.0) * a,
            a,
        )
    };
    let c00 = fetch(x0, y0);
    let c10 = fetch(x1, y0);
    let c01 = fetch(x0, y1);
    let c11 = fetch(x1, y1);
    let lerp = |a: f32, b: f32, t: f32| a + (b - a) * t;
    let pa = lerp(lerp(c00.3, c10.3, fx), lerp(c01.3, c11.3, fx), fy);
    if pa <= 1e-5 {
        return (0.0, 0.0, 0.0, 0.0);
    }
    let pr = lerp(lerp(c00.0, c10.0, fx), lerp(c01.0, c11.0, fx), fy);
    let pg = lerp(lerp(c00.1, c10.1, fx), lerp(c01.1, c11.1, fx), fy);
    let pb = lerp(lerp(c00.2, c10.2, fx), lerp(c01.2, c11.2, fx), fy);
    (pr / pa, pg / pa, pb / pa, pa)
}

fn sample_butterfly_shadow_alpha(u: f32, v: f32) -> f32 {
    let (w, h, rgba) = butterfly_rgba_256();
    let max_x = (*w - 1) as f32;
    let max_y = (*h - 1) as f32;
    let taps = [
        (0.0_f32, 0.0_f32),
        (-0.028, 0.0),
        (0.028, 0.0),
        (0.0, -0.028),
        (0.0, 0.028),
    ];
    let mut sum = 0.0_f32;
    for (ox, oy) in taps {
        let tu = u + ox;
        let tv = v + oy;
        if (0.0..=1.0).contains(&tu) && (0.0..=1.0).contains(&tv) {
            let px = (tu * max_x).round() as u32;
            let py = (tv * max_y).round() as u32;
            let idx = ((py * *w + px) * 4) as usize;
            sum += rgba[idx + 3] as f32 / 255.0;
        }
    }
    sum * 0.2
}

#[allow(clippy::too_many_arguments)]
fn blend_over(
    dr: &mut f32,
    dg: &mut f32,
    db: &mut f32,
    da: &mut f32,
    sr: f32,
    sg: f32,
    sb: f32,
    sa: f32,
) {
    let out_a = sa + *da * (1.0 - sa);
    if out_a <= 1e-6 {
        *dr = 0.0;
        *dg = 0.0;
        *db = 0.0;
        *da = 0.0;
        return;
    }
    *dr = (sr * sa + *dr * *da * (1.0 - sa)) / out_a;
    *dg = (sg * sa + *dg * *da * (1.0 - sa)) / out_a;
    *db = (sb * sa + *db * *da * (1.0 - sa)) / out_a;
    *da = out_a;
}

fn sample_butterfly_bilinear(u: f32, v: f32, target_px: f32) -> (f32, f32, f32, f32) {
    let (w, h, rgba) = butterfly_rgba_256();
    let max_x = (*w - 1) as f32;
    let max_y = (*h - 1) as f32;

    let offsets = [
        (-0.25_f32, -0.25_f32),
        (0.25, -0.25),
        (-0.25, 0.25),
        (0.25, 0.25),
    ];
    let step = 1.0 / target_px.max(16.0);
    let (mut pr, mut pg, mut pb, mut pa) = (0.0_f32, 0.0_f32, 0.0_f32, 0.0_f32);

    for (ox, oy) in offsets {
        let su = (u + ox * step).clamp(0.0, 1.0) * max_x;
        let sv = (v + oy * step).clamp(0.0, 1.0) * max_y;
        let x0 = su.floor() as u32;
        let y0 = sv.floor() as u32;
        let x1 = (x0 + 1).min(*w - 1);
        let y1 = (y0 + 1).min(*h - 1);
        let fx = su - x0 as f32;
        let fy = sv - y0 as f32;

        let fetch = |px: u32, py: u32| -> (f32, f32, f32, f32) {
            let idx = ((py * *w + px) * 4) as usize;
            let a = rgba[idx + 3] as f32 / 255.0;
            (
                (rgba[idx] as f32 / 255.0) * a,
                (rgba[idx + 1] as f32 / 255.0) * a,
                (rgba[idx + 2] as f32 / 255.0) * a,
                a,
            )
        };

        let c00 = fetch(x0, y0);
        let c10 = fetch(x1, y0);
        let c01 = fetch(x0, y1);
        let c11 = fetch(x1, y1);

        let lerp = |a: f32, b: f32, t: f32| a + (b - a) * t;
        let r0 = lerp(c00.0, c10.0, fx);
        let r1 = lerp(c01.0, c11.0, fx);
        let g0 = lerp(c00.1, c10.1, fx);
        let g1 = lerp(c01.1, c11.1, fx);
        let b0 = lerp(c00.2, c10.2, fx);
        let b1 = lerp(c01.2, c11.2, fx);
        let a0 = lerp(c00.3, c10.3, fx);
        let a1 = lerp(c01.3, c11.3, fx);

        pr += lerp(r0, r1, fy);
        pg += lerp(g0, g1, fy);
        pb += lerp(b0, b1, fy);
        pa += lerp(a0, a1, fy);
    }

    pa *= 0.25;
    if pa <= 1e-5 {
        return (0.0, 0.0, 0.0, 0.0);
    }
    ((pr * 0.25) / pa, (pg * 0.25) / pa, (pb * 0.25) / pa, pa)
}

unsafe extern "system" fn ball_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_VOICE_SUBMIT => {
            let text = VOICE_INBOX
                .get()
                .and_then(|m| m.lock().ok())
                .and_then(|mut g| g.pop_front());
            if let Some(txt) = text {
                submit_instruction_from_ui(&txt);
            }
            LRESULT(0)
        }
        WM_FLY_TO_TARGET => {
            let req = {
                let (lock, _) = flight_sync();
                lock.lock().ok().and_then(|mut g| g.pending.take())
            };
            let Some((tx, ty, ticket)) = req else {
                return LRESULT(0);
            };
            let mut start_timer = false;
            UI_STATE.with(|cell| {
                if let Some(state) = cell.borrow_mut().as_mut() {
                    let mut rc = RECT::default();
                    unsafe {
                        let _ = GetWindowRect(hwnd, &mut rc);
                    }
                    if !state.click_through {
                        unsafe { set_click_through(hwnd, true) };
                        state.click_through = true;
                    }
                    let (dst_x, dst_y) = clamp_ball_to_virtual_screen(
                        tx - state.canvas_px / 2,
                        ty - state.canvas_px / 2,
                        state.canvas_px,
                    );
                    state.flight = Some(FlightAnim {
                        ticket,
                        start_x: rc.left as f32,
                        start_y: rc.top as f32,
                        target_x: dst_x as f32,
                        target_y: dst_y as f32,
                        started_at: Instant::now(),
                        duration_ms: 115.0,
                        returning_home: false,
                        arrived: false,
                    });
                    start_timer = true;
                }
            });
            if start_timer {
                unsafe {
                    let _ = SetTimer(Some(hwnd), TIMER_FLIGHT_ID, 16, None);
                }
            }
            LRESULT(0)
        }
        WM_FLY_HOME => {
            let mut start_timer = false;
            UI_STATE.with(|cell| {
                if let Some(state) = cell.borrow_mut().as_mut() {
                    let mut rc = RECT::default();
                    unsafe {
                        let _ = GetWindowRect(hwnd, &mut rc);
                    }
                    let (hx, hy) = clamp_ball_to_virtual_screen(
                        state.home_pos.x,
                        state.home_pos.y,
                        state.canvas_px,
                    );
                    if (rc.left - hx).abs() <= 2 && (rc.top - hy).abs() <= 2 {
                        state.flight = None;
                        if state.click_through {
                            unsafe { set_click_through(hwnd, false) };
                            state.click_through = false;
                        }
                        unsafe {
                            let _ = KillTimer(Some(hwnd), TIMER_FLIGHT_ID);
                            let sprite = if state.hovered {
                                &state.cached_hover
                            } else {
                                &state.cached_idle
                            };
                            blit_layered_bgra(hwnd, state.canvas_px, sprite);
                        }
                    } else {
                        state.flight = Some(FlightAnim {
                            ticket: 0,
                            start_x: rc.left as f32,
                            start_y: rc.top as f32,
                            target_x: hx as f32,
                            target_y: hy as f32,
                            started_at: Instant::now(),
                            duration_ms: 240.0,
                            returning_home: true,
                            arrived: false,
                        });
                        start_timer = true;
                    }
                }
            });
            if start_timer {
                unsafe {
                    let _ = SetTimer(Some(hwnd), TIMER_FLIGHT_ID, 16, None);
                }
            }
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == TIMER_FLIGHT_ID => {
            let mut stop_timer = false;
            let mut move_pos = None;
            let mut dynamic_render = None;
            let mut cached_blit = None;
            let mut landed_ticket = None;

            UI_STATE.with(|cell| {
                if let Some(state) = cell.borrow_mut().as_mut() {
                    let running = state.task_running.load(Ordering::SeqCst);
                    let code = state.agent_state.load(Ordering::SeqCst);
                    state.flight_tick = state.flight_tick.wrapping_add(1);
                    state.flap_phase = (state.flap_phase + 0.36) % std::f32::consts::TAU;

                    if let Some(anim) = state.flight.as_mut() {
                        let elapsed = anim.started_at.elapsed().as_secs_f32() * 1000.0;
                        let t = (elapsed / anim.duration_ms).clamp(0.0, 1.0);
                        let ease = 1.0 - (1.0 - t).powi(3);
                        let dx = anim.target_x - anim.start_x;
                        let dy = anim.target_y - anim.start_y;
                        let dist = (dx * dx + dy * dy).sqrt();
                        let arc_lift = if dist > 20.0 {
                            -(t * std::f32::consts::PI).sin() * (dist * 0.11).clamp(8.0, 42.0)
                        } else {
                            0.0
                        };

                        let cur_x = (anim.start_x + dx * ease).round() as i32;
                        let cur_y = (anim.start_y + dy * ease + arc_lift).round() as i32;
                        move_pos = Some((cur_x, cur_y));

                        let tilt = if t < 1.0 && dist > 12.0 {
                            (dx / dist) * 0.22 * (1.0 - t)
                        } else {
                            0.0
                        };

                        if t >= 1.0 {
                            if !anim.arrived {
                                anim.arrived = true;
                                if anim.ticket > 0 {
                                    landed_ticket = Some(anim.ticket);
                                }
                            }
                            if anim.returning_home {
                                state.flight = None;
                                if state.click_through {
                                    unsafe { set_click_through(hwnd, false) };
                                    state.click_through = false;
                                }
                                stop_timer = true;
                                cached_blit = Some((
                                    state.canvas_px,
                                    if state.hovered {
                                        state.cached_hover.clone()
                                    } else {
                                        state.cached_idle.clone()
                                    },
                                ));
                                return;
                            }
                        }

                        // Re-rasterize wingbeat every 2nd tick (~30fps) while moving window at 60fps.
                        if state.flight_tick.is_multiple_of(2) || t >= 1.0 {
                            dynamic_render = Some((
                                state.canvas_px,
                                code,
                                state.theme,
                                state.flap_phase,
                                tilt,
                                true,
                            ));
                        }
                    } else if running || code == 1 {
                        if state.flight_tick.is_multiple_of(3) {
                            dynamic_render = Some((
                                state.canvas_px,
                                code,
                                state.theme,
                                state.flap_phase,
                                0.0,
                                true,
                            ));
                        }
                    } else {
                        stop_timer = true;
                        cached_blit = Some((
                            state.canvas_px,
                            if state.hovered {
                                state.cached_hover.clone()
                            } else {
                                state.cached_idle.clone()
                            },
                        ));
                    }
                }
            });

            if let Some((nx, ny)) = move_pos {
                unsafe {
                    let _ = SetWindowPos(
                        hwnd,
                        Some(HWND_TOPMOST),
                        nx,
                        ny,
                        0,
                        0,
                        SWP_NOSIZE | SWP_NOACTIVATE,
                    );
                }
            }
            if let Some((canvas_px, code, theme, flap, tilt, flying)) = dynamic_render {
                let bgra =
                    rasterize_butterfly_bgra(canvas_px, code, theme, false, flap, tilt, flying);
                unsafe { blit_layered_bgra(hwnd, canvas_px, &bgra) };
            } else if let Some((canvas_px, sprite)) = cached_blit {
                unsafe { blit_layered_bgra(hwnd, canvas_px, &sprite) };
            }
            // Wake background execution thread AFTER SetWindowPos moved butterfly onto the target!
            if let Some(ticket) = landed_ticket {
                notify_flight_landed(ticket);
            }
            if stop_timer {
                unsafe {
                    let _ = KillTimer(Some(hwnd), TIMER_FLIGHT_ID);
                }
            }
            LRESULT(0)
        }
        WM_STATE_UPDATED => {
            let mut start_flutter = false;
            let mut dynamic_render = None;
            let mut blit_sprite = None;
            UI_STATE.with(|c| {
                if let Some(s) = c.borrow().as_ref() {
                    let code = s.agent_state.load(Ordering::SeqCst);
                    if matches!(code, 1..=3) {
                        start_flutter = true;
                    } else if code == 4 && s.flight.is_none() {
                        // Show distinct amber aura while waiting for user confirmation.
                        dynamic_render = Some((s.canvas_px, code, s.theme, s.hovered));
                    } else if s.flight.is_none() {
                        blit_sprite = Some((
                            s.canvas_px,
                            if s.hovered {
                                s.cached_hover.clone()
                            } else {
                                s.cached_idle.clone()
                            },
                        ));
                    }
                }
            });
            if start_flutter {
                unsafe {
                    let _ = SetTimer(Some(hwnd), TIMER_FLIGHT_ID, 24, None);
                }
            } else if let Some((canvas_px, code, theme, hovered)) = dynamic_render {
                let bgra =
                    rasterize_butterfly_bgra(canvas_px, code, theme, hovered, 0.0, 0.0, false);
                unsafe { blit_layered_bgra(hwnd, canvas_px, &bgra) };
            } else if let Some((canvas_px, sprite)) = blit_sprite {
                unsafe { blit_layered_bgra(hwnd, canvas_px, &sprite) };
            }
            command_box::sync_state();
            LRESULT(0)
        }
        WM_PREFS_UPDATED => {
            sync_all_surfaces();
            LRESULT(0)
        }
        WM_WAKE_INSTANCE => {
            open_control_center_from_ui();
            LRESULT(0)
        }
        WM_LBUTTONDOWN => {
            UI_STATE.with(|cell| {
                if let Some(state) = cell.borrow_mut().as_mut() {
                    let mut cursor = POINT::default();
                    let mut win_rect = RECT::default();
                    unsafe {
                        let _ = GetCursorPos(&mut cursor);
                        let _ = GetWindowRect(hwnd, &mut win_rect);
                        let _ = SetCapture(hwnd);
                    }
                    state.dragging = true;
                    state.drag_moved = false;
                    state.drag_start_cursor = cursor;
                    state.drag_start_window = POINT {
                        x: win_rect.left,
                        y: win_rect.top,
                    };
                }
            });
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            let mut need_hover_blit = None;
            UI_STATE.with(|cell| {
                if let Some(state) = cell.borrow_mut().as_mut() {
                    if !state.hovered {
                        state.hovered = true;
                        let mut tme = TRACKMOUSEEVENT {
                            cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                            dwFlags: TME_LEAVE,
                            hwndTrack: hwnd,
                            dwHoverTime: 0,
                        };
                        unsafe {
                            let _ = TrackMouseEvent(&mut tme);
                        }
                        if state.flight.is_none() {
                            need_hover_blit = Some((state.canvas_px, state.cached_hover.clone()));
                        }
                    }

                    if state.dragging {
                        let mut cursor = POINT::default();
                        unsafe {
                            let _ = GetCursorPos(&mut cursor);
                        }
                        let dx = cursor.x - state.drag_start_cursor.x;
                        let dy = cursor.y - state.drag_start_cursor.y;
                        if dx.abs() > 4 || dy.abs() > 4 {
                            state.drag_moved = true;
                        }
                        if state.drag_moved {
                            let (nx, ny) = clamp_ball_to_virtual_screen(
                                state.drag_start_window.x + dx,
                                state.drag_start_window.y + dy,
                                state.canvas_px,
                            );
                            unsafe {
                                let _ = SetWindowPos(
                                    hwnd,
                                    None,
                                    nx,
                                    ny,
                                    0,
                                    0,
                                    SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
                                );
                            }
                        }
                    }
                }
            });
            if let Some((canvas_px, sprite)) = need_hover_blit {
                unsafe { blit_layered_bgra(hwnd, canvas_px, &sprite) };
            }
            LRESULT(0)
        }
        WM_MOUSELEAVE => {
            let blit = UI_STATE.with(|cell| {
                let mut guard = cell.borrow_mut();
                let s = guard.as_mut()?;
                s.hovered = false;
                if s.flight.is_none() {
                    Some((s.canvas_px, s.cached_idle.clone()))
                } else {
                    None
                }
            });
            if let Some((canvas_px, sprite)) = blit {
                unsafe { blit_layered_bgra(hwnd, canvas_px, &sprite) };
            }
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            let mut was_click = false;
            UI_STATE.with(|cell| {
                if let Some(state) = cell.borrow_mut().as_mut()
                    && state.dragging
                {
                    state.dragging = false;
                    unsafe {
                        let _ = ReleaseCapture();
                    }
                    if state.drag_moved {
                        let mut rect = RECT::default();
                        unsafe {
                            let _ = GetWindowRect(hwnd, &mut rect);
                        }
                        let (cx, cy) =
                            clamp_ball_to_virtual_screen(rect.left, rect.top, state.canvas_px);
                        state.home_pos = POINT { x: cx, y: cy };
                        let pos = format!("{cx},{cy}");
                        let _ = state.store.set_preference(PREF_BALL_POS, &pos);
                    } else {
                        was_click = true;
                    }
                }
            });
            if was_click {
                toggle_command_palette();
            }
            LRESULT(0)
        }
        WM_RBUTTONUP => {
            show_context_menu(hwnd);
            LRESULT(0)
        }
        WM_TRAY_ICON => {
            let event = (lparam.0 & 0xFFFF) as u32;
            match event {
                WM_LBUTTONUP => toggle_command_palette(),
                WM_LBUTTONDBLCLK => open_control_center_from_ui(),
                WM_RBUTTONUP => show_context_menu(hwnd),
                _ => {}
            }
            LRESULT(0)
        }
        WM_COMMAND => {
            let cmd = wparam.0 & 0xFFFF;
            match cmd {
                CMD_OPEN_INPUT => toggle_command_palette(),
                CMD_OPEN_CONTROL_CENTER => open_control_center_from_ui(),
                CMD_TOGGLE_TEACH_MODE => toggle_teach_mode_from_ui(),
                CMD_STOP_TASK => {
                    UI_STATE.with(|c| {
                        if let Some(s) = c.borrow().as_ref() {
                            s.platform.trigger_cancel();
                            if let Some(cp) = &s.confirm_prompt {
                                cp.dismiss();
                            }
                            if let Some(ts) = &s.tracker_service {
                                ts.clear();
                            }
                            if let Some(ov) = &s.overlay {
                                ov.show_toast(
                                    pick(
                                        s.lang,
                                        "已急停当前任务",
                                        "Emergency stop triggered",
                                        "已急停目前任務",
                                        "現在のタスクを緊急停止しました",
                                    ),
                                    true,
                                    2400,
                                );
                            }
                        }
                    });
                    unsafe {
                        let _ = PostMessageW(Some(hwnd), WM_FLY_HOME, WPARAM(0), LPARAM(0));
                    }
                }
                CMD_QUIT => unsafe {
                    let _ = DestroyWindow(hwnd);
                },
                _ => {}
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            unsafe {
                let _ = KillTimer(Some(hwnd), TIMER_FLIGHT_ID);
                PostQuitMessage(0);
            }
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}
