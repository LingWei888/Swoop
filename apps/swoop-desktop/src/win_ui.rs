//! Native Windows desktop shell: pure transparent DPI-scaled crystal-origami butterfly
//! floating cursor with synchronized target-flight landing, pre-rendered sprite cache,
//! top-center floating result toast, global F8 Push-to-Talk voice capture, branded tray,
//! and single-instance wake handling.

#![cfg(target_os = "windows")]
#![allow(unsafe_code)]

use crate::command_box;
use crate::control_center;
use crate::i18n::{Lang, native_strings, resolve_language};
use crate::overlay::OverlayHandle;
use crate::theme::{
    ResolvedTheme, butterfly_rgba_256, load_butterfly_icons, resolve_theme, scale_dip,
};
use anyhow::{Context, Result};
use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};
use swoop_core::{AgentState, RunOptions, SwoopEngine};
use swoop_models::{MockOperatorModel, OperatorModel, build_operator_model};
use swoop_platform::{PlatformBackend, default_platform};
use swoop_policy::{PolicyConfig, PolicyEngine};
use swoop_storage::{
    SessionRecord, SqliteStore, StoredPolicyConfig, SwoopConfig, default_data_dir,
    default_secret_vault, resolve_secret,
};
use swoop_tools::{AgentAction, load_skills, match_skill};
use swoop_voice::{
    SteeringController, SystemSpeechRecognizer, UniversalTranscriber, VoiceProtocol,
    record_pcm16_while,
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
    VK_F8,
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
const CMD_TOGGLE_DRY_RUN: usize = 1002;
const CMD_STOP_TASK: usize = 1003;
const CMD_QUIT: usize = 1004;
const CMD_OPEN_CONTROL_CENTER: usize = 1005;

const PREF_BALL_POS: &str = "floating_ball_pos";

/// Synchronized flight request + landing handshake between background agent and Win32 UI thread.
struct FlightMailbox {
    next_ticket: u64,
    landed_ticket: u64,
    pending: Option<(i32, i32, u64)>,
}

static FLIGHT_SYNC: OnceLock<(Mutex<FlightMailbox>, Condvar)> = OnceLock::new();
static VOICE_INBOX: OnceLock<Mutex<Option<String>>> = OnceLock::new();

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

/// Command the butterfly to fly to physical pixel `(tx, ty)` and block until it visibly lands
/// (with a 340ms safety timeout so execution never stalls even if the UI thread is busy).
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
        let deadline = Instant::now() + Duration::from_millis(340);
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

struct DesktopUiState {
    hinstance: HINSTANCE,
    ball_hwnd: HWND,
    canvas_px: i32,
    overlay: Option<OverlayHandle>,
    store: Arc<SqliteStore>,
    platform: Arc<dyn PlatformBackend>,
    steering: Arc<SteeringController>,
    runtime: tokio::runtime::Handle,
    agent_state: Arc<AtomicU8>,
    task_running: Arc<AtomicBool>,
    dry_run: Arc<AtomicBool>,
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

/// Toggle Dry-Run mode from the Command Palette or menu and persist to `config.toml`.
pub fn toggle_dry_run_from_ui() {
    let next = UI_STATE.with(|c| {
        c.borrow().as_ref().map(|s| {
            let v = !s.dry_run.load(Ordering::Relaxed);
            s.dry_run.store(v, Ordering::Relaxed);
            v
        })
    });
    if let Some(v) = next {
        let cfg_path = default_data_dir().join("config.toml");
        if let Ok(mut cfg) = SwoopConfig::load_or_default(&cfg_path) {
            cfg.default_dry_run = v;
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
        runtime: tokio::runtime::Handle,
        agent_state: Arc<AtomicU8>,
        task_running: Arc<AtomicBool>,
        dry_run: bool,
        ball_hwnd: HWND,
    }

    let ctx = UI_STATE.with(|cell| -> Option<TaskContext> {
        let mut guard = cell.borrow_mut();
        let state = guard.as_mut()?;
        let _ = state.store.push_command_history(&trimmed);

        if state.task_running.load(Ordering::SeqCst) {
            let ev = state.steering.submit_live_input(&trimmed);
            info!(event = ?ev, "forwarded live input to active task steering controller");
            if let Some(ov) = &state.overlay {
                ov.show_toast(format!("已实时改口：{trimmed}"), false, 2400);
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
            runtime: state.runtime.clone(),
            agent_state: state.agent_state.clone(),
            task_running: state.task_running.clone(),
            dry_run: state.dry_run.load(Ordering::Relaxed),
            ball_hwnd: state.ball_hwnd,
        })
    });

    let Some(TaskContext {
        instruction,
        store,
        platform,
        steering,
        overlay,
        runtime,
        agent_state,
        task_running,
        dry_run,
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

        let model: Arc<dyn OperatorModel> = match config
            .find_provider(None)
            .and_then(|entry| build_operator_model(entry, vault.as_ref(), config.jpeg_quality).ok())
        {
            Some(real) => real,
            None => {
                warn!("No configured API key found; running task with MockOperatorModel");
                Arc::new(MockOperatorModel::default())
            }
        };

        let skills = load_skills(data_dir.join("skills")).unwrap_or_default();
        let effective_instruction = if let Some(skill) = match_skill(&skills, &instruction) {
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
        let platform_for_obs = platform.clone();
        let mut engine = SwoopEngine::new(platform, model, PolicyEngine::new(policy_cfg))
            .with_steering(steering)
            .with_audit_writer(audit_writer)
            .with_observer(observer);

        let ov_for_action = overlay.clone();
        engine = engine.with_action_observer(Arc::new(move |action: &AgentAction| {
            let target_norm = match action {
                AgentAction::Click { point, .. } | AgentAction::Scroll { point, .. } => {
                    Some(*point)
                }
                AgentAction::Drag { from, .. } => Some(*from),
                _ => None,
            };

            if let Some(pt) = target_norm {
                if let Ok(displays) = platform_for_obs.list_displays()
                    && let Some(primary) = displays.into_iter().next()
                {
                    let phys = primary.to_physical(pt);
                    // Synchronously wait until the butterfly visibly lands on (phys.x, phys.y)!
                    fly_butterfly_and_wait_landing(ball_hwnd_raw, phys.x, phys.y);
                }
                if let Some(ov) = &ov_for_action {
                    ov.show_mark(pt, None, 750);
                }
            } else if let AgentAction::OpenApp { app_name } = action
                && let Some(ov) = &ov_for_action
            {
                ov.show_toast(format!("正在打开 {app_name}…"), false, 1600);
            }
        }));

        let opts = RunOptions {
            dry_run,
            teach_mode: false,
            verify_before_click: true,
            enable_uia_snap: true,
            auto_resume_idle_ms: Some(1200),
        };

        match engine.run_task(&effective_instruction, opts).await {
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
                let _ = store.save_session(&SessionRecord {
                    id: report.session_id,
                    instruction,
                    final_state: format!("{:?}", report.final_state),
                    summary: report.summary,
                    steps_taken: report.steps_taken,
                    total_cost_usd: report.total_cost_usd,
                    dry_run,
                    created_at: chrono::Utc::now(),
                });
            }
            Err(err) => {
                error!(error = %format!("{err:#}"), "desktop task failed");
                if let Some(ov) = &overlay {
                    ov.show_toast(format!("执行失败：{err:#}"), true, 6000);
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
            let is_f8_down =
                || unsafe { (GetAsyncKeyState(i32::from(VK_F8.0)) as u16 & 0x8000) != 0 };
            loop {
                std::thread::sleep(Duration::from_millis(35));
                if !is_f8_down() {
                    continue;
                }

                let data_dir = default_data_dir();
                let cfg =
                    SwoopConfig::load_or_default(data_dir.join("config.toml")).unwrap_or_default();
                if cfg.voice.engine == "disabled" {
                    while is_f8_down() {
                        std::thread::sleep(Duration::from_millis(40));
                    }
                    continue;
                }

                let lang = resolve_language(&cfg.language);
                let listen_msg = match lang {
                    Lang::ZhCn => "正在聆听…（松开 F8 发送）",
                    Lang::ZhTw => "正在聆聽…（放開 F8 送出）",
                    Lang::JaJp => "音声入力中…（F8 を離して送信）",
                    Lang::EnUs => "Listening… (Release F8 to send)",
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
                if let Some(ov) = &overlay {
                    ov.show_toast(listen_msg, false, 10_000);
                }

                let preferred_mic = if cfg.voice.microphone.trim().is_empty() {
                    None
                } else {
                    Some(cfg.voice.microphone.as_str())
                };
                let recorded = record_pcm16_while(preferred_mic, 25_000, is_f8_down);
                agent_state.store(encode_state(AgentState::Idle), Ordering::SeqCst);
                unsafe {
                    let _ = PostMessageW(
                        Some(HWND(ball_hwnd_raw as *mut core::ffi::c_void)),
                        WM_STATE_UPDATED,
                        WPARAM(0),
                        LPARAM(0),
                    );
                }

                let Ok(segment) = recorded else {
                    if let Some(ov) = &overlay {
                        ov.show_toast("麦克风录音失败，请检查录音设备", true, 3200);
                    }
                    continue;
                };
                if segment.duration_ms < 250 {
                    if let Some(ov) = &overlay {
                        ov.clear();
                    }
                    continue;
                }

                let ov_clone = overlay.clone();
                runtime.spawn(async move {
                    let vault = default_secret_vault(&data_dir);
                    let voice_lang = if cfg.voice.language.eq_ignore_ascii_case("auto")
                        || cfg.voice.language.trim().is_empty()
                    {
                        None
                    } else {
                        Some(cfg.voice.language.clone())
                    };

                    let transcript = if cfg.voice.engine == "model"
                        && let Some(vp) = cfg.voice.find_provider(None)
                    {
                        let key = resolve_secret(vault.as_ref(), &vp.key_name);
                        let endpoint = vp
                            .detected_endpoint
                            .clone()
                            .unwrap_or_else(|| vp.base_url.clone());
                        let proto = VoiceProtocol::parse(
                            vp.detected_protocol.as_deref().unwrap_or(&vp.protocol),
                        );
                        match UniversalTranscriber::new(
                            endpoint,
                            key,
                            vp.model_id.clone(),
                            proto,
                            voice_lang,
                        ) {
                            Ok(client) => client.transcribe(&segment).await,
                            Err(err) => Err(err),
                        }
                    } else {
                        SystemSpeechRecognizer::new(voice_lang)
                            .transcribe(&segment)
                            .await
                    };

                    match transcript {
                        Ok(text) if !text.trim().is_empty() => {
                            let clean = text.trim().to_string();
                            if let Some(ov) = &ov_clone {
                                ov.show_toast(format!("听到：「{clean}」"), false, 2600);
                            }
                            let inbox = VOICE_INBOX.get_or_init(|| Mutex::new(None));
                            if let Ok(mut g) = inbox.lock() {
                                *g = Some(clean);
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
                        Ok(_) => {
                            if let Some(ov) = &ov_clone {
                                ov.show_toast("未识别到清晰语音，请再试一次", true, 2400);
                            }
                        }
                        Err(err) => {
                            warn!(error = %err, "voice transcription failed");
                            if let Some(ov) = &ov_clone {
                                ov.show_toast(format!("语音识别失败：{err}"), true, 4200);
                            }
                        }
                    }
                });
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
    let vault = default_secret_vault(&data_dir);
    let platform = default_platform();

    let lang = resolve_language(&config.language);
    let theme = resolve_theme(&config.theme);
    let has_any_key = config
        .providers
        .iter()
        .any(|p| resolve_secret(vault.as_ref(), &p.key_name).is_some());

    let agent_state = Arc::new(AtomicU8::new(encode_state(AgentState::Idle)));
    let dry_run = Arc::new(AtomicBool::new(config.default_dry_run));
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

        add_or_update_tray_icon(ball_hwnd, hinstance, lang, false)?;
        let overlay = OverlayHandle::create(hinstance);

        spawn_ptt_voice_thread(
            ball_hwnd,
            runtime.clone(),
            agent_state.clone(),
            overlay.clone(),
        );

        UI_STATE.with(|cell| {
            *cell.borrow_mut() = Some(DesktopUiState {
                hinstance,
                ball_hwnd,
                canvas_px,
                overlay,
                store: store.clone(),
                platform,
                steering: Arc::new(SteeringController::new()),
                runtime: runtime.clone(),
                agent_state,
                task_running: Arc::new(AtomicBool::new(false)),
                dry_run,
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

        if !has_any_key {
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
    let cfg =
        SwoopConfig::load_or_default(default_data_dir().join("config.toml")).unwrap_or_default();
    let new_lang = resolve_language(&cfg.language);
    let new_theme = resolve_theme(&cfg.theme);

    let snapshot = UI_STATE.with(|cell| {
        let mut guard = cell.borrow_mut();
        let s = guard.as_mut()?;
        s.lang = new_lang;
        if s.theme != new_theme {
            s.theme = new_theme;
            s.cached_idle =
                rasterize_butterfly_bgra(s.canvas_px, 0, new_theme, false, 0.0, 0.0, false);
            s.cached_hover =
                rasterize_butterfly_bgra(s.canvas_px, 0, new_theme, true, 0.0, 0.0, false);
        }
        s.dry_run.store(cfg.default_dry_run, Ordering::Relaxed);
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
    let (is_dry_run, lang) = UI_STATE.with(|c| {
        c.borrow()
            .as_ref()
            .map(|s| (s.dry_run.load(Ordering::Relaxed), s.lang))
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
        let w_dry = to_wide(s.menu_dry_run);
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
        let dry_flag = if is_dry_run { MF_CHECKED } else { MF_UNCHECKED };
        let _ = AppendMenuW(
            menu,
            MF_STRING | dry_flag,
            CMD_TOGGLE_DRY_RUN,
            PCWSTR(w_dry.as_ptr()),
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

    let aura_alpha = if active_work {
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
                .and_then(|mut g| g.take());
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
                        duration_ms: 155.0,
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
            let mut blit_sprite = None;
            UI_STATE.with(|c| {
                if let Some(s) = c.borrow().as_ref() {
                    let code = s.agent_state.load(Ordering::SeqCst);
                    if matches!(code, 1..=3) {
                        start_flutter = true;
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
                CMD_TOGGLE_DRY_RUN => toggle_dry_run_from_ui(),
                CMD_STOP_TASK => {
                    UI_STATE.with(|c| {
                        if let Some(s) = c.borrow().as_ref() {
                            s.platform.trigger_cancel();
                            if let Some(ov) = &s.overlay {
                                ov.show_toast("已急停当前任务", true, 2400);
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
