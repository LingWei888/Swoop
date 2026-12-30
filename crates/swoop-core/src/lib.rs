//! Core Agent state machine, deterministic execution loop, instant async cancellation,
//! mid-turn steering, pre- and post-action visual/focus verification, multi-step loop detection,
//! local fast-path routing, pre-upload privacy masking, hybrid MCP/local tool execution,
//! auto-resume after user takeover, and per-action policy guard.

pub mod fast_path;
pub mod tool_router;
pub mod updater;

use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant};
use swoop_models::{
    AimHook, CoordinateSpace, OperatorModel, PlanRequest, PlanStreamEvent, TurnRecord,
    ZoomCropAttachment,
};
use swoop_platform::{InputTarget, PlatformBackend};
use swoop_policy::{ActionContext, PolicyDecision, PolicyEngine, RiskLevel};
use swoop_telemetry::{AuditCategory, AuditEvent, JsonlAuditWriter};
use swoop_tools::{AgentAction, MouseButton, ToolRegistry};
use swoop_vision::{
    ImageBudget, NormalizedPoint, PatchSnapshot, PrecisionCrop, PrivacyMaskConfig, ScreenFrame,
    VerificationOutcome, apply_privacy_masks, draw_miss_cross, frame_difference,
};
use swoop_voice::{ActionReversibility, SteeringController, parse_confirmation};
use tracing::{info, warn};
use uuid::Uuid;

const REPEATED_ACTION_LIMIT: usize = 3;
const MAX_EMPTY_PLAN_RETRIES: u32 = 2;
const MAX_PLAN_ERROR_RETRIES: u32 = 2;
const MAX_EXEC_ERROR_STREAK: u32 = 3;
const MAX_UNCHANGED_STREAK: u32 = 3;
const MAX_CONSECUTIVE_LOOK_CLOSER: u32 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentState {
    Idle,
    Listening,
    Planning,
    Acting,
    WaitingConfirm,
    Paused,
    UserTakeover,
    Error,
}

#[derive(Debug, Clone)]
pub struct RunOptions {
    pub dry_run: bool,
    /// When true, draw annotations & preview clicks without clicking the OS (Teach mode).
    pub teach_mode: bool,
    /// Re-verify target neighborhood pixels right before clicking on multi-step batches.
    pub verify_before_click: bool,
    /// Gently snap model click coordinates onto nearby interactive UIA control centers.
    pub enable_uia_snap: bool,
    /// If `Some(ms)`, after user physical input yields control, wait until the user is idle
    /// for `ms` milliseconds and seamlessly resume with a fresh screenshot.
    pub auto_resume_idle_ms: Option<u64>,
}

impl Default for RunOptions {
    fn default() -> Self {
        Self {
            dry_run: true,
            teach_mode: false,
            verify_before_click: true,
            enable_uia_snap: false,
            auto_resume_idle_ms: None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct TaskReport {
    pub session_id: Uuid,
    pub final_state: AgentState,
    pub summary: String,
    pub steps_taken: u32,
    pub total_cost_usd: f64,
    pub audit_events: Vec<AuditEvent>,
}

/// Optional observer notified whenever the engine transitions state (used by desktop UI orb).
pub type StateObserver = Arc<dyn Fn(AgentState, &str) + Send + Sync>;

/// Optional observer notified right before an action executes (used by transparent overlay).
pub type ActionObserver = Arc<dyn Fn(&AgentAction) + Send + Sync>;

/// Events emitted during interactive Teach / Guide mode so the desktop overlay can
/// draw persistent step highlights and clear them once the user finishes acting.
#[derive(Debug, Clone)]
pub enum TeachEvent {
    ShowGuide {
        step: u32,
        action: AgentAction,
        instruction: String,
    },
    Settling,
    ClearGuide,
}

/// Optional observer invoked whenever the model records a lasting user preference via `remember`.
pub type PreferenceObserver = Arc<dyn Fn(&str) + Send + Sync>;

/// Optional observer notified during interactive Teach / Guide mode.
pub type TeachObserver = Arc<dyn Fn(TeachEvent) + Send + Sync>;

/// High-risk action details presented to the user during in-place confirmation.
#[derive(Debug, Clone)]
pub struct ConfirmationRequest {
    pub action: AgentAction,
    pub risk: RiskLevel,
    pub reason: String,
    pub foreground_title: Option<String>,
    pub timeout: Duration,
}

/// User decision returned by an injected [`ConfirmationHandler`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConfirmationDecision {
    Approve,
    Reject,
    TimedOut,
}

/// Asynchronous confirmation callback injected by interactive hosts (e.g. desktop UI).
/// When omitted, `PolicyDecision::RequireConfirmation` preserves legacy pause-and-return behavior.
pub type ConfirmationHandler = Arc<
    dyn Fn(ConfirmationRequest) -> Pin<Box<dyn Future<Output = ConfirmationDecision> + Send>>
        + Send
        + Sync,
>;

const TEACH_WAIT_TIMEOUT: Duration = Duration::from_secs(180);
const CONFIRMATION_TIMEOUT: Duration = Duration::from_secs(60);

/// Classify whether an [`AgentAction`] is safe to execute speculatively while the user is still
/// speaking (`open_utterance`). Only non-destructive / read-only / navigation steps are reversible.
fn action_reversibility(action: &AgentAction) -> ActionReversibility {
    match action {
        AgentAction::OpenApp { .. }
        | AgentAction::Move { .. }
        | AgentAction::Scroll { .. }
        | AgentAction::LookCloser
        | AgentAction::Wait { .. }
        | AgentAction::Annotate { .. }
        | AgentAction::TakeNote { .. } => ActionReversibility::Reversible,
        AgentAction::InvokeTool {
            server, tool_name, ..
        } => {
            let s = server.to_ascii_lowercase();
            let t = tool_name.to_ascii_lowercase();
            let is_readonly_local = (s == "desktop"
                && matches!(
                    t.as_str(),
                    "list_windows" | "watch_recent" | "list_displays" | "switch_display"
                ))
                || (s == "uia" && t.starts_with("list_"))
                || (s == "filesystem"
                    && (t.starts_with("list_")
                        || t.starts_with("search_")
                        || t.starts_with("read_")))
                || (s == "table" && (t.starts_with("inspect_") || t.starts_with("query_")));
            if is_readonly_local {
                ActionReversibility::Reversible
            } else {
                ActionReversibility::Irreversible
            }
        }
        AgentAction::Click { .. }
        | AgentAction::ZoomClick { .. }
        | AgentAction::Drag { .. }
        | AgentAction::TypeText { .. }
        | AgentAction::PressHotkey { .. }
        | AgentAction::Remember { .. }
        | AgentAction::Blocked { .. }
        | AgentAction::Finish { .. } => ActionReversibility::Irreversible,
    }
}

/// Normalized signature for detecting both identical single-step repeats and multi-step cycles.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ActionSig {
    Click {
        qx: i32,
        qy: i32,
        button: MouseButton,
        double: bool,
    },
    Move {
        qx: i32,
        qy: i32,
    },
    Drag {
        fx: i32,
        fy: i32,
        tx: i32,
        ty: i32,
    },
    Scroll {
        qx: i32,
        qy: i32,
        dy_sign: i8,
    },
    TypeText(String),
    PressHotkey(Vec<String>),
    OpenApp(String),
    Wait,
    InvokeTool(String, String),
    Other,
}

impl ActionSig {
    fn from_action(action: &AgentAction) -> Self {
        let q = |v: f32| (v.clamp(0.0, 1.0) * 50.0).round() as i32;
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
            } => Self::Click {
                qx: q(point.x),
                qy: q(point.y),
                button: *button,
                double: *double,
            },
            AgentAction::Move { point } => Self::Move {
                qx: q(point.x),
                qy: q(point.y),
            },
            AgentAction::Drag { from, to } => Self::Drag {
                fx: q(from.x),
                fy: q(from.y),
                tx: q(to.x),
                ty: q(to.y),
            },
            AgentAction::Scroll { point, delta_y, .. } => Self::Scroll {
                qx: q(point.x),
                qy: q(point.y),
                dy_sign: (*delta_y).signum() as i8,
            },
            AgentAction::TypeText { text } => Self::TypeText(text.trim().to_string()),
            AgentAction::PressHotkey { keys } => {
                Self::PressHotkey(keys.iter().map(|k| k.trim().to_ascii_lowercase()).collect())
            }
            AgentAction::OpenApp { app_name } => Self::OpenApp(app_name.trim().to_lowercase()),
            AgentAction::Wait { .. } => Self::Wait,
            AgentAction::InvokeTool {
                server, tool_name, ..
            } => Self::InvokeTool(server.clone(), tool_name.clone()),
            _ => Self::Other,
        }
    }
}

/// Tracks executed actions across turns to catch single repeats, multi-step cycles, and
/// duplicate text submissions before they burn steps or spam inputs.
#[derive(Default)]
struct LoopDetector {
    history: Vec<ActionSig>,
    typed_texts: Vec<String>,
}

impl LoopDetector {
    /// Check whether appending `action` would violate loop or duplicate-submission bounds.
    /// Does NOT mutate history until `record` is called after the action is allowed.
    fn check_before(&self, action: &AgentAction, unchanged_streak: u32) -> Option<String> {
        let sig = ActionSig::from_action(action);
        let mut probe = self.history.clone();
        probe.push(sig.clone());
        let len = probe.len();

        // 1. Consecutive identical single action (>= 3)
        if len >= REPEATED_ACTION_LIMIT
            && probe[len - REPEATED_ACTION_LIMIT..]
                .iter()
                .all(|s| s == &sig)
        {
            return Some(format!(
                "Loop detected: repeated identical action {REPEATED_ACTION_LIMIT} times"
            ));
        }

        // 2. Duplicate identical TypeText submission (>= 3 total in same task, or back-to-back identical TypeText)
        if let ActionSig::TypeText(ref txt) = sig
            && !txt.is_empty()
        {
            let prior = self.typed_texts.iter().filter(|t| *t == txt).count();
            let back_to_back = self.history.last() == Some(&sig);
            if prior >= 3 || back_to_back {
                return Some(format!(
                    "Loop detected: prevented duplicate text submission ({} prior identical entries)",
                    prior
                ));
            }
        }

        // 3. Multi-step repeating cycles of period 2..=4 (e.g., [Click, TypeText] x 3)
        for period in 2..=4usize {
            let needed = period * 3;
            if len >= needed {
                let tail = &probe[len - needed..];
                let a = &tail[..period];
                let b = &tail[period..period * 2];
                let c = &tail[period * 2..];
                if a == b && b == c {
                    return Some(format!(
                        "Loop detected: repeating {period}-step action cycle 3 times"
                    ));
                }
            }
            // When the screen has not progressed for >= 2 consecutive turns, halt on the 2nd full repeat.
            if unchanged_streak >= 2 && len >= period * 2 {
                let tail = &probe[len - period * 2..];
                if tail[..period] == tail[period..] {
                    return Some(format!(
                        "Loop detected: repeating {period}-step cycle with no screen progress"
                    ));
                }
            }
        }

        None
    }

    fn record(&mut self, action: &AgentAction) {
        let sig = ActionSig::from_action(action);
        if let ActionSig::TypeText(ref txt) = sig
            && !txt.is_empty()
        {
            self.typed_texts.push(txt.clone());
        }
        self.history.push(sig);
        if self.history.len() > 32 {
            self.history.remove(0);
        }
    }
}

enum InterruptKind {
    Stopped,
    Steered,
}

enum TeachWaitInterrupt {
    Stopped,
    Steered,
    TimedOut,
}

enum ConfirmationWaitOutcome {
    Approved,
    Rejected {
        detail: String,
        redirect: Option<String>,
    },
    TimedOut,
    Stopped,
}

/// Core Swoop orchestration engine wiring together platform, model, hybrid MCP/local tools,
/// privacy masking, steering, audit writer, and policy guard.
pub struct SwoopEngine {
    platform: Arc<dyn PlatformBackend>,
    model: Arc<dyn OperatorModel>,
    policy: PolicyEngine,
    steering: Arc<SteeringController>,
    tools: Arc<ToolRegistry>,
    privacy_mask: PrivacyMaskConfig,
    audit_writer: Option<Arc<JsonlAuditWriter>>,
    observer: Option<StateObserver>,
    action_observer: Option<ActionObserver>,
    teach_observer: Option<TeachObserver>,
    confirmation_handler: Option<ConfirmationHandler>,
    aim_observer: Option<AimHook>,
    initial_history: Vec<TurnRecord>,
    user_preferences: Vec<String>,
    preference_observer: Option<PreferenceObserver>,
    live_screen: Option<tokio::sync::watch::Receiver<Option<LiveScreenObservation>>>,
    always_expose_local_tools: bool,
}

#[derive(Clone)]
pub struct LiveScreenObservation {
    pub frame: Arc<ScreenFrame>,
    pub captured_at: Instant,
    pub text: String,
}

impl SwoopEngine {
    pub fn new(
        platform: Arc<dyn PlatformBackend>,
        model: Arc<dyn OperatorModel>,
        policy: PolicyEngine,
    ) -> Self {
        Self {
            platform,
            model,
            policy,
            steering: Arc::new(SteeringController::new()),
            tools: Arc::new(ToolRegistry::new()),
            privacy_mask: PrivacyMaskConfig::default(),
            audit_writer: None,
            observer: None,
            action_observer: None,
            teach_observer: None,
            confirmation_handler: None,
            aim_observer: None,
            initial_history: Vec::new(),
            user_preferences: Vec::new(),
            preference_observer: None,
            live_screen: None,
            always_expose_local_tools: false,
        }
    }

    pub fn with_steering(mut self, steering: Arc<SteeringController>) -> Self {
        self.steering = steering;
        self
    }

    pub fn with_tool_registry(mut self, tools: Arc<ToolRegistry>) -> Self {
        self.tools = tools;
        self
    }

    pub fn with_privacy_mask(mut self, config: PrivacyMaskConfig) -> Self {
        self.privacy_mask = config;
        self
    }

    pub fn with_live_screen(
        mut self,
        observations: tokio::sync::watch::Receiver<Option<LiveScreenObservation>>,
    ) -> Self {
        self.live_screen = Some(observations);
        self
    }

    /// When `true`, expose all registered local & MCP tools on every turn instead of filtering
    /// built-in local servers dynamically via [`tool_router::route_tools`].
    pub fn with_always_expose_local_tools(mut self, enabled: bool) -> Self {
        self.always_expose_local_tools = enabled;
        self
    }

    pub fn with_audit_writer(mut self, writer: Arc<JsonlAuditWriter>) -> Self {
        self.audit_writer = Some(writer);
        self
    }

    pub fn with_observer(mut self, observer: StateObserver) -> Self {
        self.observer = Some(observer);
        self
    }

    pub fn with_action_observer(mut self, observer: ActionObserver) -> Self {
        self.action_observer = Some(observer);
        self
    }

    pub fn with_teach_observer(mut self, observer: TeachObserver) -> Self {
        self.teach_observer = Some(observer);
        self
    }

    pub fn with_confirmation_handler(mut self, handler: ConfirmationHandler) -> Self {
        self.confirmation_handler = Some(handler);
        self
    }

    pub fn with_aim_observer(mut self, observer: AimHook) -> Self {
        self.aim_observer = Some(observer);
        self
    }

    pub fn with_initial_history(mut self, history: Vec<TurnRecord>) -> Self {
        self.initial_history = history;
        self
    }

    pub fn with_user_preferences(mut self, prefs: Vec<String>) -> Self {
        self.user_preferences = prefs;
        self
    }

    pub fn with_preference_observer(mut self, observer: PreferenceObserver) -> Self {
        self.preference_observer = Some(observer);
        self
    }

    fn notify(&self, state: AgentState, detail: &str) {
        if let Some(obs) = &self.observer {
            obs(state, detail);
        }
    }

    fn notify_action(&self, action: &AgentAction) {
        if let Some(obs) = &self.action_observer {
            obs(action);
        }
    }

    fn notify_teach(&self, event: TeachEvent) {
        if let Some(obs) = &self.teach_observer {
            obs(event);
        }
    }

    fn is_stopped(&self) -> bool {
        self.platform.is_cancelled() || self.steering.is_stop_requested()
    }

    /// Wait asynchronously until emergency stop or a steering revision change occurs.
    async fn wait_for_interrupt(&self, plan_revision: u64) -> InterruptKind {
        let cancel_notify = self.platform.cancel_notify();
        let steer_notify = self.steering.notifier();
        loop {
            if self.is_stopped() {
                return InterruptKind::Stopped;
            }
            if self.steering.revision() != plan_revision {
                return InterruptKind::Steered;
            }
            tokio::select! {
                _ = async {
                    match &cancel_notify {
                        Some(n) => n.notified().await,
                        None => std::future::pending::<()>().await,
                    }
                } => {}
                _ = steer_notify.notified() => {}
                _ = tokio::time::sleep(Duration::from_millis(10)) => {}
            }
        }
    }

    /// Race any async future (model planning, waits, sleeps) against immediate stop or steering.
    async fn run_cancellable<F, T>(
        &self,
        plan_revision: u64,
        fut: F,
    ) -> std::result::Result<T, InterruptKind>
    where
        F: Future<Output = T>,
    {
        if self.is_stopped() {
            return Err(InterruptKind::Stopped);
        }
        if self.steering.revision() != plan_revision {
            return Err(InterruptKind::Steered);
        }
        tokio::select! {
            biased;
            kind = self.wait_for_interrupt(plan_revision) => Err(kind),
            val = fut => Ok(val),
        }
    }

    /// Cancellable condition-based sleep: wakes immediately on stop, steering, or timeout.
    async fn sleep_cancellable(&self, plan_revision: u64, dur: Duration) -> Option<InterruptKind> {
        self.run_cancellable(plan_revision, tokio::time::sleep(dur))
            .await
            .err()
    }

    /// Condition-based `Wait` action: instead of blindly sleeping 5-10 seconds, polls every
    /// ~120ms and returns early as soon as the foreground window changes or screen visibly updates.
    async fn execute_smart_wait(
        &self,
        millis: u64,
        plan_revision: u64,
        baseline_frame: &ScreenFrame,
        baseline_target: &InputTarget,
    ) -> Option<InterruptKind> {
        let clamped_ms = millis.clamp(50, 6000);
        let deadline = Instant::now() + Duration::from_millis(clamped_ms);
        // Always honor a tiny initial beat so animations can begin.
        let initial = Duration::from_millis(clamped_ms.min(120));
        if let Some(kind) = self.sleep_cancellable(plan_revision, initial).await {
            return Some(kind);
        }
        while Instant::now() < deadline {
            if let Ok(cur_target) = self.platform.input_target()
                && !baseline_target.same_window(&cur_target)
            {
                return None;
            }
            if baseline_frame.bytes.len() >= 16
                && let Ok(probe_raw) = self.platform.capture_primary().await
                && let Ok(probe) = probe_raw.into_comparable()
                && frame_difference(baseline_frame, &probe).is_some_and(|d| d >= 0.004)
            {
                return None;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            let step = remaining.min(Duration::from_millis(120));
            if step.is_zero() {
                break;
            }
            if let Some(kind) = self.sleep_cancellable(plan_revision, step).await {
                return Some(kind);
            }
        }
        None
    }

    /// Check whether physical user input occurred since `baseline_ms`. If `auto_resume_idle_ms`
    /// is configured, wait until the user finishes before returning `Ok(new_baseline)`.
    async fn check_user_takeover(
        &self,
        session_id: Uuid,
        options: &RunOptions,
        baseline_ms: u64,
        step_index: u32,
        total_cost_usd: f64,
        audit_events: &mut Vec<AuditEvent>,
    ) -> std::result::Result<u64, TaskReport> {
        if options.dry_run || options.teach_mode {
            return Ok(baseline_ms);
        }
        let current_user_input = self.platform.last_user_input_ms();
        if current_user_input <= baseline_ms {
            return Ok(baseline_ms);
        }

        let msg = "User physical input detected; yielded desktop control".to_string();
        info!(%session_id, "{msg}");
        audit_events.push(AuditEvent::new(
            session_id,
            AuditCategory::UserTakeover,
            msg.clone(),
        ));
        self.notify(AgentState::UserTakeover, &msg);

        if let Some(idle_ms) = options.auto_resume_idle_ms {
            let wait_start = Instant::now();
            while !self.platform.is_user_idle(idle_ms) {
                if self.is_stopped() || wait_start.elapsed() > Duration::from_secs(15) {
                    return Err(self.finalize_report(
                        session_id,
                        AgentState::UserTakeover,
                        msg,
                        step_index,
                        total_cost_usd,
                        std::mem::take(audit_events),
                    ));
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            let refreshed = self.platform.last_user_input_ms();
            info!(%session_id, "user idle; auto-resuming with fresh screen observation");
            Ok(refreshed)
        } else {
            Err(self.finalize_report(
                session_id,
                AgentState::UserTakeover,
                msg,
                step_index,
                total_cost_usd,
                std::mem::take(audit_events),
            ))
        }
    }

    /// Wait in Teach / Guide mode until the user physically clicks, scrolls, or presses a key,
    /// then wait briefly for the screen to finish settling before capturing the next observation.
    async fn wait_for_teach_user_step(
        &self,
        plan_revision: u64,
        wait_baseline_ms: u64,
        baseline_frame: &ScreenFrame,
    ) -> std::result::Result<(Option<ScreenFrame>, Option<f32>), TeachWaitInterrupt> {
        let deadline = Instant::now() + TEACH_WAIT_TIMEOUT;
        loop {
            if self.is_stopped() {
                self.notify_teach(TeachEvent::ClearGuide);
                return Err(TeachWaitInterrupt::Stopped);
            }
            if self.steering.revision() != plan_revision {
                self.notify_teach(TeachEvent::ClearGuide);
                return Err(TeachWaitInterrupt::Steered);
            }
            if self.platform.last_user_input_ms() > wait_baseline_ms {
                self.notify_teach(TeachEvent::Settling);
                // Let the user's click/key release or quick follow-up settle (bounded 1.2s).
                let idle_deadline = Instant::now() + Duration::from_millis(1200);
                while !self.platform.is_user_idle(200) && Instant::now() < idle_deadline {
                    if self.is_stopped() {
                        self.notify_teach(TeachEvent::ClearGuide);
                        return Err(TeachWaitInterrupt::Stopped);
                    }
                    if self.steering.revision() != plan_revision {
                        self.notify_teach(TeachEvent::ClearGuide);
                        return Err(TeachWaitInterrupt::Steered);
                    }
                    tokio::time::sleep(Duration::from_millis(45)).await;
                }

                // Wait for UI animation / menu / dialog opening to stabilize.
                let mut settled_frame: Option<ScreenFrame> = None;
                let mut prev_probe = baseline_frame.clone();
                let mut best_diff: Option<f32> = None;
                for attempt in 0..5 {
                    if let Some(kind) = self
                        .sleep_cancellable(plan_revision, Duration::from_millis(85))
                        .await
                    {
                        self.notify_teach(TeachEvent::ClearGuide);
                        return Err(match kind {
                            InterruptKind::Stopped => TeachWaitInterrupt::Stopped,
                            InterruptKind::Steered => TeachWaitInterrupt::Steered,
                        });
                    }
                    if let Ok(raw) = self.platform.capture_primary().await
                        && let Ok(cmp) = raw.into_comparable()
                    {
                        let d_from_start = frame_difference(baseline_frame, &cmp);
                        let d_step = frame_difference(&prev_probe, &cmp).unwrap_or(0.0);
                        if let Some(d) = d_from_start {
                            best_diff = Some(best_diff.map_or(d, |cur| cur.max(d)));
                        }
                        let empty_mock = cmp.bytes.is_empty();
                        prev_probe = cmp.clone();
                        settled_frame = Some(cmp);
                        if empty_mock || (attempt >= 1 && d_step < 0.004) {
                            break;
                        }
                    }
                }
                self.notify_teach(TeachEvent::ClearGuide);
                return Ok((settled_frame, best_diff));
            }
            if Instant::now() >= deadline {
                self.notify_teach(TeachEvent::ClearGuide);
                return Err(TeachWaitInterrupt::TimedOut);
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// Await an in-place confirmation decision while racing against `SteeringController`
    /// voice/text responses ("确认/好" or "不要/取消"), double-Esc emergency stop, and timeout.
    async fn await_confirmation(
        &self,
        handler: &ConfirmationHandler,
        req: ConfirmationRequest,
    ) -> ConfirmationWaitOutcome {
        if self.platform.is_cancelled() {
            return ConfirmationWaitOutcome::Stopped;
        }
        if self.steering.is_stop_requested() {
            self.steering.reset();
            return ConfirmationWaitOutcome::Rejected {
                detail: "cancelled via steering stop phrase".into(),
                redirect: None,
            };
        }

        let timeout_dur = req.timeout;
        let mut handler_fut = handler(req);
        let cancel_notify = self.platform.cancel_notify();
        let steer_notify = self.steering.notifier();
        let deadline = tokio::time::sleep(timeout_dur);
        tokio::pin!(deadline);

        loop {
            tokio::select! {
                biased;
                _ = async {
                    match &cancel_notify {
                        Some(n) => n.notified().await,
                        None => std::future::pending::<()>().await,
                    }
                } => {
                    if self.platform.is_cancelled() {
                        return ConfirmationWaitOutcome::Stopped;
                    }
                }
                _ = steer_notify.notified() => {
                    if self.platform.is_cancelled() {
                        return ConfirmationWaitOutcome::Stopped;
                    }
                    if self.steering.is_stop_requested() {
                        self.steering.reset();
                        return ConfirmationWaitOutcome::Rejected {
                            detail: "rejected verbally via steering cancel phrase".into(),
                            redirect: None,
                        };
                    }
                    if let Some(raw) = self.steering.take_pending_steering() {
                        let cleaned = raw
                            .strip_prefix("[CORRECTION]")
                            .map(str::trim)
                            .unwrap_or(raw.trim());
                        match parse_confirmation(cleaned) {
                            Some(true) => return ConfirmationWaitOutcome::Approved,
                            Some(false) => {
                                return ConfirmationWaitOutcome::Rejected {
                                    detail: format!("rejected verbally: {cleaned}"),
                                    redirect: None,
                                };
                            }
                            None => {
                                return ConfirmationWaitOutcome::Rejected {
                                    detail: format!("redirected by user: {cleaned}"),
                                    redirect: Some(raw),
                                };
                            }
                        }
                    }
                }
                decision = &mut handler_fut => {
                    if self.platform.is_cancelled() {
                        return ConfirmationWaitOutcome::Stopped;
                    }
                    return match decision {
                        ConfirmationDecision::Approve => ConfirmationWaitOutcome::Approved,
                        ConfirmationDecision::Reject => ConfirmationWaitOutcome::Rejected {
                            detail: "rejected by user confirmation prompt".into(),
                            redirect: None,
                        },
                        ConfirmationDecision::TimedOut => ConfirmationWaitOutcome::TimedOut,
                    };
                }
                _ = &mut deadline => {
                    return ConfirmationWaitOutcome::TimedOut;
                }
                _ = tokio::time::sleep(Duration::from_millis(15)) => {
                    if self.platform.is_cancelled() {
                        return ConfirmationWaitOutcome::Stopped;
                    }
                    if self.steering.is_stop_requested() {
                        self.steering.reset();
                        return ConfirmationWaitOutcome::Rejected {
                            detail: "rejected verbally via steering cancel phrase".into(),
                            redirect: None,
                        };
                    }
                    if let Some(raw) = self.steering.take_pending_steering() {
                        let cleaned = raw
                            .strip_prefix("[CORRECTION]")
                            .map(str::trim)
                            .unwrap_or(raw.trim());
                        match parse_confirmation(cleaned) {
                            Some(true) => return ConfirmationWaitOutcome::Approved,
                            Some(false) => {
                                return ConfirmationWaitOutcome::Rejected {
                                    detail: format!("rejected verbally: {cleaned}"),
                                    redirect: None,
                                };
                            }
                            None => {
                                return ConfirmationWaitOutcome::Rejected {
                                    detail: format!("redirected by user: {cleaned}"),
                                    redirect: Some(raw),
                                };
                            }
                        }
                    }
                }
            }
        }
    }

    fn finalize_report(
        &self,
        session_id: Uuid,
        final_state: AgentState,
        summary: String,
        steps_taken: u32,
        total_cost_usd: f64,
        audit_events: Vec<AuditEvent>,
    ) -> TaskReport {
        self.notify_teach(TeachEvent::ClearGuide);
        if let Some(writer) = &self.audit_writer {
            let _ = writer.write_batch(&audit_events);
        }
        TaskReport {
            session_id,
            final_state,
            summary,
            steps_taken,
            total_cost_usd,
            audit_events,
        }
    }

    fn finish_stopped(
        &self,
        session_id: Uuid,
        step_index: u32,
        total_cost_usd: f64,
        mut audit_events: Vec<AuditEvent>,
    ) -> TaskReport {
        let summary = "Stopped immediately by user emergency stop".to_string();
        warn!(%session_id, "task aborted by stop signal");
        audit_events.push(AuditEvent::new(
            session_id,
            AuditCategory::SessionEnded,
            summary.clone(),
        ));
        self.notify(AgentState::Paused, &summary);
        self.finalize_report(
            session_id,
            AgentState::Paused,
            summary,
            step_index,
            total_cost_usd,
            audit_events,
        )
    }

    /// Run a user instruction through the Fast-Path / Plan -> Mask -> Policy -> Verify -> Execute
    /// -> Post-Verify loop with instant async cancellation, per-action focus/policy guards,
    /// multi-step loop detection, hybrid MCP/local tools, mid-turn steering, and user takeover.
    pub async fn run_task(&self, instruction: &str, options: RunOptions) -> Result<TaskReport> {
        let session_id = Uuid::new_v4();
        self.platform.reset_cancel();
        self.steering.reset();
        let task_revision = self.steering.revision();
        let mut last_seen_user_input = self.platform.last_user_input_ms();
        let mut live_instruction = instruction.to_string();

        // Activate low-latency persistent DXGI/GDI capture only for the lifetime of this task.
        struct ActiveCaptureGuard<'a>(&'a dyn PlatformBackend, bool);
        impl Drop for ActiveCaptureGuard<'_> {
            fn drop(&mut self) {
                if self.1 {
                    self.0.set_active_capture(false);
                }
            }
        }
        let _capture_guard = if !options.dry_run {
            if self.platform.active_display_id().is_none()
                && let Ok(cursor_disp) = self.platform.display_at_cursor()
            {
                let _ = self.platform.set_active_display(Some(&cursor_disp.id));
            }
            self.platform.set_active_capture(true);
            ActiveCaptureGuard(self.platform.as_ref(), true)
        } else {
            ActiveCaptureGuard(self.platform.as_ref(), false)
        };

        let mut audit_events = vec![AuditEvent::new(
            session_id,
            AuditCategory::SessionStarted,
            format!(
                "Task started (dry_run={}, teach={}): {instruction}",
                options.dry_run, options.teach_mode
            ),
        )];

        let mut step_index: u32 = 0;
        let mut total_cost_usd: f64 = 0.0;
        let mut loop_detector = LoopDetector::default();
        let mut history: Vec<TurnRecord> = self.initial_history.clone();
        let mut working_notes: Vec<String> = Vec::new();
        let mut user_preferences: Vec<String> = self.user_preferences.clone();
        let mut next_high_res = false;
        let mut unchanged_streak: u32 = 0;
        let mut consecutive_missed_clicks: u32 = 0;
        let mut consecutive_look_closer: u32 = 0;
        let mut total_look_closer: u32 = 0;
        let mut empty_plan_retries: u32 = 0;
        let mut plan_error_retries: u32 = 0;
        let mut exec_error_streak: u32 = 0;
        let mut turn_counter: u32 = 0;
        let mut last_missed_click: Option<NormalizedPoint> = None;
        let mut last_pointer_point: Option<NormalizedPoint> = None;
        let mut reusable_frame: Option<(ScreenFrame, Instant)> = None;
        let is_admin = self.platform.is_elevated();

        // Discover registered local & MCP tools once per task; per-turn intent routing selects
        // only the descriptors relevant to the current instruction, foreground app, and state.
        let registered_servers = self.tools.server_names();
        let all_tool_descriptors = if registered_servers.is_empty() {
            Vec::new()
        } else {
            self.tools.list_all_tools().await
        };

        // Stage 2: Deterministic local fast-path for simple unambiguous single-step commands in live mode.
        if !options.dry_run
            && !options.teach_mode
            && let Some(fp) = fast_path::match_local_fast_path(instruction)
        {
            let can_run_fast = match &fp.action {
                AgentAction::InvokeTool { server, .. } => {
                    registered_servers.iter().any(|s| s == server)
                }
                _ => true,
            };
            if can_run_fast {
                let target = self.platform.input_target()?;
                let ctx = ActionContext {
                    foreground_process: target.window.process_name.clone(),
                    foreground_title: target.window.title.clone(),
                    step_index,
                    session_cost_usd: total_cost_usd,
                };
                if self.policy.check_limits(&ctx).is_ok()
                    && matches!(
                        self.policy.evaluate(&fp.action, &ctx),
                        PolicyDecision::Allow
                    )
                {
                    info!(%session_id, label = %fp.label, "executing local fast-path without LLM round-trip");
                    self.notify(AgentState::Acting, &fp.label);
                    self.notify_action(&fp.action);
                    match &fp.action {
                        AgentAction::OpenApp { app_name } => {
                            let guard_fn =
                                || !self.is_stopped() && self.steering.revision() == task_revision;
                            let result = self
                                .platform
                                .execute_checked(&fp.action, &target, &guard_fn)
                                .await;
                            let action_returned = result.is_ok();
                            let revision_is_current = self.steering.revision() == task_revision;
                            step_index += 1;
                            if action_returned {
                                self.platform.invalidate_frame_cache();
                                audit_events.push(AuditEvent::new(
                                    session_id,
                                    AuditCategory::ActionExecuted,
                                    format!("Executed {:?} (fast_path=true)", fp.action),
                                ));
                            }
                            let after = self.platform.input_target().unwrap_or_default();
                            let app_focused = action_returned
                                && self.platform.app_is_focused(app_name, &after.window);
                            if app_focused && revision_is_current {
                                let summary = format!(
                                    "{} (foreground: [{}] {})",
                                    fp.label,
                                    after.window.process_name.as_deref().unwrap_or("unknown"),
                                    after.window.title.as_deref().unwrap_or("untitled")
                                );
                                audit_events.push(AuditEvent::new(
                                    session_id,
                                    AuditCategory::UiEffectObserved,
                                    format!("Fast-path open_app focused '{app_name}'"),
                                ));
                                audit_events.push(AuditEvent::new(
                                    session_id,
                                    AuditCategory::SessionEnded,
                                    summary.clone(),
                                ));
                                self.notify(AgentState::Idle, &summary);
                                return Ok(self.finalize_report(
                                    session_id,
                                    AgentState::Idle,
                                    summary,
                                    step_index,
                                    total_cost_usd,
                                    audit_events,
                                ));
                            }
                            if !app_focused || !revision_is_current {
                                audit_events.push(AuditEvent::new(
                                    session_id,
                                    AuditCategory::ActionEffectUnknown,
                                    format!(
                                        "Fast-path open_app '{app_name}' returned={}, focused={}, task_revision_current={revision_is_current}",
                                        action_returned, app_focused
                                    ),
                                ));
                            }
                            history.push(TurnRecord {
                                thought: "Attempted direct local open_app fast-path".into(),
                                actions_summary: format!("OpenApp({app_name})"),
                                outcome: format!(
                                    "open_app returned={}, focused={}, foreground is [{}] {}. Inspect current state before continuing.{}",
                                    action_returned,
                                    app_focused,
                                    after.window.process_name.as_deref().unwrap_or("unknown"),
                                    after.window.title.as_deref().unwrap_or("untitled"),
                                    if revision_is_current {
                                        String::new()
                                    } else {
                                        " The user's instruction changed while it was running, so follow the updated instruction.".to_string()
                                    }
                                ),
                                image_data_url: None,
                                call_id: Some("call_fast_0".into()),
                                tool_name: Some("open_app".into()),
                                tool_arguments: Some(
                                    serde_json::json!({ "app_name": app_name }).to_string(),
                                ),
                            });
                        }
                        AgentAction::InvokeTool {
                            server,
                            tool_name,
                            arguments,
                        } if self.steering.revision() == task_revision => {
                            let result = self
                                .tools
                                .invoke(server, tool_name, arguments.clone())
                                .await;
                            step_index += 1;
                            match result {
                                Ok(out) => {
                                    audit_events.push(AuditEvent::new(
                                            session_id,
                                            if out.success {
                                                AuditCategory::ActionExecuted
                                            } else {
                                                AuditCategory::Error
                                            },
                                            format!(
                                                "Fast-path tool {server}:{tool_name} returned success={}",
                                                out.success
                                            ),
                                        ));
                                    if self.steering.revision() == task_revision && out.success {
                                        let summary = format!("{} — {}", fp.label, out.message);
                                        audit_events.push(AuditEvent::new(
                                            session_id,
                                            AuditCategory::SessionEnded,
                                            summary.clone(),
                                        ));
                                        self.notify(AgentState::Idle, &summary);
                                        return Ok(self.finalize_report(
                                            session_id,
                                            AgentState::Idle,
                                            summary,
                                            step_index,
                                            total_cost_usd,
                                            audit_events,
                                        ));
                                    }
                                    audit_events.push(AuditEvent::new(
                                            session_id,
                                            AuditCategory::ActionEffectUnknown,
                                            format!(
                                                "Fast-path tool {server}:{tool_name} returned success={} without task-level verification",
                                                out.success
                                            ),
                                        ));
                                    history.push(TurnRecord {
                                            thought: if self.steering.revision() != task_revision {
                                                "A user update arrived while the fast-path tool was running.".into()
                                            } else {
                                                "The fast-path tool did not report success.".into()
                                            },
                                            actions_summary: format!("{}:{tool_name}", server),
                                            outcome: format!(
                                                "Tool returned success={}: {}. Inspect current state before continuing.",
                                                out.success, out.message
                                            ),
                                            image_data_url: None,
                                            call_id: Some("call_fast_0".into()),
                                            tool_name: Some(tool_name.clone()),
                                            tool_arguments: Some(arguments.to_string()),
                                        });
                                }
                                Err(err) => {
                                    audit_events.push(AuditEvent::new(
                                            session_id,
                                            AuditCategory::ActionEffectUnknown,
                                            format!(
                                                "Fast-path tool {server}:{tool_name} failed with an unknown external effect"
                                            ),
                                        ));
                                    history.push(TurnRecord {
                                            thought: "The fast-path tool call failed after dispatch may have started.".into(),
                                            actions_summary: format!("{}:{tool_name}", server),
                                            outcome: format!(
                                                "Tool call returned an error ({err:#}); its external effect is unknown. Inspect current state before any retry."
                                            ),
                                            image_data_url: None,
                                            call_id: Some("call_fast_0".into()),
                                            tool_name: Some(tool_name.clone()),
                                            tool_arguments: Some(arguments.to_string()),
                                        });
                                }
                            }
                        }
                        AgentAction::InvokeTool { .. } => {}
                        _ => {}
                    }
                }
            }
        }

        'outer: loop {
            if self.is_stopped() {
                return Ok(self.finish_stopped(
                    session_id,
                    step_index,
                    total_cost_usd,
                    audit_events,
                ));
            }

            if let Some(update) = self.steering.take_pending_steering() {
                info!(%session_id, steering = %update, "applying mid-turn steering update");
                live_instruction = format!("{live_instruction}\nUser mid-turn update: {update}");
                reusable_frame = None;
            }

            if step_index > 0 {
                match self
                    .check_user_takeover(
                        session_id,
                        &options,
                        last_seen_user_input,
                        step_index,
                        total_cost_usd,
                        &mut audit_events,
                    )
                    .await
                {
                    Ok(updated) => last_seen_user_input = updated,
                    Err(report) => return Ok(report),
                }
            }

            let fg_target = self.platform.input_target()?;
            let fg = fg_target.window.clone();
            let top_ctx = ActionContext {
                foreground_process: fg.process_name.clone(),
                foreground_title: fg.title.clone(),
                step_index,
                session_cost_usd: total_cost_usd,
            };

            if let Err(limit_err) = self.policy.check_limits(&top_ctx) {
                warn!(%session_id, error = %limit_err, "policy limit reached");
                audit_events.push(AuditEvent::new(
                    session_id,
                    AuditCategory::PolicyBlocked,
                    limit_err.to_string(),
                ));
                self.notify(AgentState::Error, &limit_err.to_string());
                return Ok(self.finalize_report(
                    session_id,
                    AgentState::Error,
                    limit_err.to_string(),
                    step_index,
                    total_cost_usd,
                    audit_events,
                ));
            }

            let mut plan_revision = self.steering.revision();
            self.notify(AgentState::Planning, &live_instruction);

            // Reuse fresh settled frame from the previous turn if still within 150ms,
            // otherwise grab from continuous local frame cache (or fresh OS capture).
            let raw_frame = if let Some((cached, captured_at)) = reusable_frame.take()
                && captured_at.elapsed() <= Duration::from_millis(150)
                && !next_high_res
            {
                cached
            } else {
                let raw = self.platform.capture_primary_cached(80).await?;
                raw.into_comparable()?
            };

            if step_index == 0 {
                // Baseline user input right before planning so prompt Enter release is ignored,
                // while any physical click/key DURING model.plan() triggers instant UserTakeover!
                last_seen_user_input = self.platform.last_user_input_ms();
            }

            // Apply pre-upload privacy masking before any screenshot is sent to the vision model.
            let mut model_frame = raw_frame.clone();
            if self.privacy_mask.enabled
                && let Ok(visible) = self.platform.list_visible_windows()
            {
                let mask_report =
                    apply_privacy_masks(&mut model_frame, &visible, &self.privacy_mask);
                if !mask_report.masked_windows.is_empty() {
                    info!(
                        %session_id,
                        masked = ?mask_report.masked_windows,
                        "masked sensitive windows prior to model upload"
                    );
                }
            }

            let use_high_res = std::mem::take(&mut next_high_res);
            let turn_thumb = if !model_frame.bytes.is_empty() {
                model_frame
                    .to_model_image(ImageBudget::Economy, 65)
                    .ok()
                    .filter(|(_, b64)| !b64.is_empty())
                    .map(|(mime, b64)| format!("data:{mime};base64,{b64}"))
            } else {
                None
            };

            // Self-correction vision assist: if the previous click had no visible effect on its
            // target, draw a crisp red crosshair ONLY on the model-bound screenshot AND attach a
            // 2× enlarged PrecisionCrop around that region so the model can correct its aim.
            let had_missed_click = last_missed_click.is_some();
            let mut miss_cross_hint: Option<String> = None;
            let mut zoom_crop: Option<ZoomCropAttachment> = None;
            if let Some(missed_pt) = last_missed_click.take() {
                if draw_miss_cross(&mut model_frame, missed_pt) {
                    miss_cross_hint = Some(
                        "A RED CROSSHAIR on the full screenshot marks where your previous ineffective click landed. Inspect how far it missed the intended button and adjust your coordinates accordingly.".to_string(),
                    );
                }
                if let Ok(crop) = PrecisionCrop::extract(&model_frame, missed_pt, 2.0, 86) {
                    let sw = crop.source_width.max(1) as f32;
                    let sh = crop.source_height.max(1) as f32;
                    zoom_crop = Some(ZoomCropAttachment {
                        data_url: crop.encoded.to_data_url(),
                        caption:
                            "2x zoomed crop around your previous missed click (red crosshair)."
                                .to_string(),
                        region_norm: Some([
                            crop.left as f32 / sw,
                            crop.top as f32 / sh,
                            (crop.left + crop.crop_width) as f32 / sw,
                            (crop.top + crop.crop_height) as f32 / sh,
                        ]),
                    });
                }
            } else if use_high_res
                && let Some(pt) = last_pointer_point
                && let Ok(crop) = PrecisionCrop::extract(&model_frame, pt, 2.0, 88)
            {
                let sw = crop.source_width.max(1) as f32;
                let sh = crop.source_height.max(1) as f32;
                zoom_crop = Some(ZoomCropAttachment {
                    data_url: crop.encoded.to_data_url(),
                    caption: "2x zoomed crop around the recent interaction area.".to_string(),
                    region_norm: Some([
                        crop.left as f32 / sw,
                        crop.top as f32 / sh,
                        (crop.left + crop.crop_width) as f32 / sw,
                        (crop.top + crop.crop_height) as f32 / sh,
                    ]),
                });
            }

            let req_instruction = if options.teach_mode {
                format!(
                    "{live_instruction}\n[TEACH MODE: Guide the user one step at a time without controlling mouse or keyboard. Return a SINGLE next action (click/drag/scroll/type_text/press_hotkey/open_app/annotate) to highlight where the user should act, with a brief clear thought in the user's language explaining what to do. Wait for the next screenshot after the user acts. Call finish alone once the goal is reached.]"
                )
            } else {
                live_instruction.clone()
            };

            let (sent_img_w, sent_img_h) =
                self.model.sent_image_dimensions(&model_frame, use_high_res);
            let model_coord_space = self.model.coordinate_space();
            let live_screen_context = self.live_screen.as_ref().and_then(|screen| {
                let observation = screen.borrow().clone()?;
                (observation.captured_at.elapsed() <= Duration::from_secs(5)
                    && frame_difference(&model_frame, &observation.frame)
                        .is_some_and(|diff| diff < 0.002))
                .then_some(observation.text)
            });

            let turn_descriptors = if self.always_expose_local_tools {
                all_tool_descriptors.clone()
            } else {
                tool_router::route_tools(
                    &all_tool_descriptors,
                    &tool_router::ToolRoutingContext {
                        instruction: &live_instruction,
                        foreground_process: fg.process_name.as_deref(),
                        foreground_title: fg.title.as_deref(),
                        unchanged_streak,
                        had_missed_click,
                        consecutive_missed_clicks,
                        step_index,
                    },
                )
                .descriptors
            };
            let turn_available_tools: Vec<String> = turn_descriptors
                .iter()
                .map(|t| format!("{}:{} — {}", t.server, t.name, t.description))
                .collect();

            let req = PlanRequest {
                instruction: req_instruction,
                step_index,
                frame: model_frame,
                foreground_process: fg.process_name.clone(),
                foreground_title: fg.title.clone(),
                foreground_elevated: fg.is_elevated,
                is_admin,
                high_res: use_high_res,
                history: history.clone(),
                available_tools: turn_available_tools,
                tool_descriptors: turn_descriptors,
                zoom_crop,
                miss_cross_hint,
                working_notes: working_notes.clone(),
                live_screen_context,
                user_preferences: user_preferences.clone(),
                on_aim: if options.dry_run || options.teach_mode {
                    None
                } else {
                    self.aim_observer.clone()
                },
            };

            // Spawn streaming planner concurrently so completed tool calls / `act.steps` execute
            // immediately while remaining tokens are still streaming. Dropping `plan_guard` aborts
            // the in-flight HTTP stream instantly on stop, steering, takeover, or screen change.
            struct AbortOnDrop(Option<tokio::task::JoinHandle<Result<()>>>);
            impl Drop for AbortOnDrop {
                fn drop(&mut self) {
                    if let Some(h) = self.0.take() {
                        h.abort();
                    }
                }
            }
            let (stream_tx, mut stream_rx) = tokio::sync::mpsc::unbounded_channel();
            let model_for_stream = self.model.clone();
            let mut plan_guard = AbortOnDrop(Some(tokio::spawn(async move {
                model_for_stream.plan_stream(&req, stream_tx).await
            })));

            let before_batch_target = self.platform.input_target()?;
            let mut plan_thought = String::new();
            let mut received_actions: usize = 0;
            let mut turn_executed: Vec<String> = Vec::new();
            let mut turn_executed_actions: Vec<AgentAction> = Vec::new();
            let mut turn_tool_outputs: Vec<String> = Vec::new();
            let mut target_patches: Vec<PatchSnapshot> = Vec::new();
            let mut turn_last_click: Option<NormalizedPoint> = None;
            let mut opened_apps: Vec<String> = Vec::new();
            let mut turn_had_gui_action = false;
            let mut turn_dry_run = options.dry_run || options.teach_mode;
            let mut skipped_trailing_finish = false;
            let mut aborted_reason: Option<String> = None;
            let mut pending_inter_step_gap: Option<(Instant, u64)> = None;

            loop {
                let next_event = match self.run_cancellable(plan_revision, stream_rx.recv()).await {
                    Ok(Some(ev)) => ev,
                    Ok(None) => break,
                    Err(InterruptKind::Stopped) => {
                        return Ok(self.finish_stopped(
                            session_id,
                            step_index,
                            total_cost_usd,
                            audit_events,
                        ));
                    }
                    Err(InterruptKind::Steered) => {
                        info!(%session_id, "mid-turn steering interrupted in-flight stream; re-planning");
                        if turn_executed.is_empty() {
                            continue 'outer;
                        }
                        aborted_reason = Some(
                            "cancelled remaining streamed steps due to user mid-turn steering"
                                .to_string(),
                        );
                        break;
                    }
                };

                let mut action = match next_event {
                    PlanStreamEvent::Completed {
                        thought,
                        estimated_cost_usd,
                    } => {
                        plan_thought = thought;
                        total_cost_usd += estimated_cost_usd;
                        break;
                    }
                    PlanStreamEvent::Action(action) => {
                        received_actions += 1;
                        empty_plan_retries = 0;
                        plan_error_retries = 0;
                        action
                    }
                };

                if self.is_stopped() {
                    return Ok(self.finish_stopped(
                        session_id,
                        step_index,
                        total_cost_usd,
                        audit_events,
                    ));
                }

                if self.steering.revision() != plan_revision {
                    info!(%session_id, "mid-turn steering invalidated remaining queued steps; re-planning");
                    if turn_executed.is_empty() {
                        continue 'outer;
                    }
                    aborted_reason = Some(
                        "cancelled remaining streamed steps due to user mid-turn steering"
                            .to_string(),
                    );
                    break;
                }

                // The planner streams actions as soon as it has enough tokens. Before the
                // first action, verify that the desktop still matches the frame it saw. A user
                // or another app may have changed the screen while the model was thinking.
                if received_actions == 1
                    && let Ok(current_frame) = self.platform.capture_primary_cached(0).await
                    && let Ok(current_frame) = current_frame.into_comparable()
                    && frame_difference(&raw_frame, &current_frame)
                        .is_some_and(|difference| difference >= 0.004)
                {
                    info!(%session_id, "desktop changed during planning; discarding stale streamed plan");
                    continue 'outer;
                }

                // Re-check physical user takeover BEFORE EVERY SINGLE ACTION in a streamed batch!
                match self
                    .check_user_takeover(
                        session_id,
                        &options,
                        last_seen_user_input,
                        step_index,
                        total_cost_usd,
                        &mut audit_events,
                    )
                    .await
                {
                    Ok(updated) => last_seen_user_input = updated,
                    Err(report) => return Ok(report),
                }

                // Handle LookCloser with strict loop/budget protection.
                if matches!(action, AgentAction::LookCloser) {
                    consecutive_look_closer += 1;
                    total_look_closer += 1;
                    let look_cap = self.policy.config().max_steps_per_task.max(2);
                    if consecutive_look_closer > MAX_CONSECUTIVE_LOOK_CLOSER
                        || use_high_res
                        || total_look_closer >= look_cap
                    {
                        let summary =
                            "Loop detected: repeated look_closer without taking action".to_string();
                        warn!(%session_id, "{summary}");
                        audit_events.push(AuditEvent::new(
                            session_id,
                            AuditCategory::Error,
                            summary.clone(),
                        ));
                        self.notify(AgentState::Error, &summary);
                        return Ok(self.finalize_report(
                            session_id,
                            AgentState::Error,
                            summary,
                            step_index,
                            total_cost_usd,
                            audit_events,
                        ));
                    }
                    next_high_res = true;
                    turn_counter += 1;
                    push_history(
                        &mut history,
                        TurnRecord {
                            thought: plan_thought.clone(),
                            actions_summary: "LookCloser".into(),
                            outcome: "Providing a sharper high-resolution screenshot next.".into(),
                            image_data_url: None,
                            call_id: Some(format!("call_turn_{turn_counter}")),
                            tool_name: Some("look_closer".into()),
                            tool_arguments: Some("{}".into()),
                        },
                    );
                    continue 'outer;
                }
                consecutive_look_closer = 0;

                if let AgentAction::TakeNote { ref note } = action {
                    let clean = truncate_chars(note, 220);
                    if !clean.is_empty() {
                        working_notes.push(clean.clone());
                        if working_notes.len() > 10 {
                            working_notes.remove(0);
                        }
                    }
                    turn_executed_actions.push(action.clone());
                    turn_executed.push(format!("TakeNote({clean})"));
                    continue;
                }

                if let AgentAction::Remember { ref preference } = action {
                    let clean = truncate_chars(preference, 160);
                    if !clean.is_empty() && !is_sensitive_preference(&clean) {
                        if !user_preferences.iter().any(|p| p == &clean) {
                            user_preferences.push(clean.clone());
                            if user_preferences.len() > 16 {
                                user_preferences.remove(0);
                            }
                        }
                        if let Some(obs) = &self.preference_observer {
                            obs(&clean);
                        }
                    }
                    turn_executed_actions.push(action.clone());
                    turn_executed.push(format!("Remember({clean})"));
                    continue;
                }

                if let AgentAction::Blocked { summary } = action {
                    warn!(%session_id, %summary, "model reported task blocked");
                    audit_events.push(AuditEvent::new(
                        session_id,
                        AuditCategory::Error,
                        format!("Blocked: {summary}"),
                    ));
                    self.notify(AgentState::Error, &summary);
                    return Ok(self.finalize_report(
                        session_id,
                        AgentState::Error,
                        summary,
                        step_index,
                        total_cost_usd,
                        audit_events,
                    ));
                }

                if let AgentAction::Finish { summary } = action {
                    // Never accept Finish inside the same batch right after a mutating action:
                    // verify the resulting screenshot first so we never claim unverified success!
                    if !turn_executed.is_empty() {
                        skipped_trailing_finish = true;
                        break;
                    }
                    // Capture cost from any trailing Completed event already queued before returning.
                    while let Ok(ev) = stream_rx.try_recv() {
                        if let PlanStreamEvent::Completed {
                            estimated_cost_usd, ..
                        } = ev
                        {
                            total_cost_usd += estimated_cost_usd;
                        }
                    }
                    info!(%session_id, steps = step_index, "task finished");
                    audit_events.push(AuditEvent::new(
                        session_id,
                        AuditCategory::SessionEnded,
                        summary.clone(),
                    ));
                    self.notify(AgentState::Idle, &summary);
                    return Ok(self.finalize_report(
                        session_id,
                        AgentState::Idle,
                        summary,
                        step_index,
                        total_cost_usd,
                        audit_events,
                    ));
                }

                // Multi-step cycle, identical repeat, and duplicate TypeText loop guard.
                if !options.teach_mode
                    && let Some(loop_err) = loop_detector.check_before(&action, unchanged_streak)
                {
                    warn!(%session_id, "{loop_err}");
                    audit_events.push(AuditEvent::new(
                        session_id,
                        AuditCategory::Error,
                        loop_err.clone(),
                    ));
                    self.notify(AgentState::Error, &loop_err);
                    return Ok(self.finalize_report(
                        session_id,
                        AgentState::Error,
                        loop_err,
                        step_index,
                        total_cost_usd,
                        audit_events,
                    ));
                }

                // Re-query LIVE foreground window & focus BEFORE EVERY action in the batch!
                let mut live_target = self.platform.input_target()?;
                let live_ctx = ActionContext {
                    foreground_process: live_target.window.process_name.clone(),
                    foreground_title: live_target.window.title.clone(),
                    step_index,
                    session_cost_usd: total_cost_usd,
                };

                // Re-enforce max_steps_per_task and budget BEFORE EVERY action (zero batch overrun!).
                if let Err(limit_err) = self.policy.check_limits(&live_ctx) {
                    warn!(%session_id, error = %limit_err, "policy limit reached mid-batch");
                    audit_events.push(AuditEvent::new(
                        session_id,
                        AuditCategory::PolicyBlocked,
                        limit_err.to_string(),
                    ));
                    self.notify(AgentState::Error, &limit_err.to_string());
                    return Ok(self.finalize_report(
                        session_id,
                        AgentState::Error,
                        limit_err.to_string(),
                        step_index,
                        total_cost_usd,
                        audit_events,
                    ));
                }

                // Speculative open-utterance safety gate: while the user is still speaking,
                // allow only reversible actions (open app / move / scroll / annotate / read-only).
                // Hold irreversible actions until speech finalizes or abort immediately on retraction.
                if !options.dry_run
                    && !options.teach_mode
                    && !self
                        .steering
                        .is_action_allowed(action_reversibility(&action))
                {
                    let wait_deadline = Instant::now() + Duration::from_secs(12);
                    let steer_notify = self.steering.notifier();
                    let cancel_notify = self.platform.cancel_notify();
                    while !self
                        .steering
                        .is_action_allowed(action_reversibility(&action))
                    {
                        if self.is_stopped() {
                            return Ok(self.finish_stopped(
                                session_id,
                                step_index,
                                total_cost_usd,
                                audit_events,
                            ));
                        }
                        if self.steering.revision() != plan_revision {
                            info!(%session_id, "open utterance retracted or revised before irreversible step; re-planning");
                            if turn_executed.is_empty() {
                                continue 'outer;
                            }
                            aborted_reason = Some(
                                "cancelled irreversible step because the spoken instruction changed"
                                    .to_string(),
                            );
                            break;
                        }
                        let remaining = wait_deadline.saturating_duration_since(Instant::now());
                        if remaining.is_zero() {
                            aborted_reason = Some(
                                "held irreversible step while waiting for spoken utterance to finalize"
                                    .to_string(),
                            );
                            break;
                        }
                        let notified_steer = steer_notify.notified();
                        tokio::pin!(notified_steer);
                        if let Some(ref cn) = cancel_notify {
                            let notified_cancel = cn.notified();
                            tokio::pin!(notified_cancel);
                            tokio::select! {
                                biased;
                                _ = &mut notified_cancel => {}
                                _ = &mut notified_steer => {}
                                _ = tokio::time::sleep(remaining.min(Duration::from_millis(60))) => {}
                            }
                        } else {
                            tokio::select! {
                                biased;
                                _ = &mut notified_steer => {}
                                _ = tokio::time::sleep(remaining.min(Duration::from_millis(60))) => {}
                            }
                        }
                    }
                    if aborted_reason.is_some() {
                        break;
                    }
                }

                // Pre-click 2x precision zoom refinement for small/dense UI targets (`ZoomClick`).
                if let AgentAction::ZoomClick {
                    point,
                    button,
                    double,
                    target,
                } = action
                {
                    let mut refined_point = point;
                    if !options.dry_run
                        && !options.teach_mode
                        && !raw_frame.bytes.is_empty()
                        && let Ok(crop) = PrecisionCrop::extract(&raw_frame, point, 2.0, 88)
                    {
                        let sw = crop.source_width.max(1) as f32;
                        let sh = crop.source_height.max(1) as f32;
                        let region_norm = [
                            crop.left as f32 / sw,
                            crop.top as f32 / sh,
                            (crop.left + crop.crop_width) as f32 / sw,
                            (crop.top + crop.crop_height) as f32 / sh,
                        ];
                        let zoom_req = PlanRequest {
                            instruction: format!(
                                "Precision click verification: locate the exact center of '{target}' using the 2x zoomed crop and return a single `click` in full-screenshot coordinates."
                            ),
                            step_index,
                            frame: raw_frame.clone(),
                            foreground_process: live_target.window.process_name.clone(),
                            foreground_title: live_target.window.title.clone(),
                            foreground_elevated: live_target.window.is_elevated,
                            is_admin,
                            high_res: true,
                            history: Vec::new(),
                            available_tools: Vec::new(),
                            tool_descriptors: Vec::new(),
                            zoom_crop: Some(ZoomCropAttachment {
                                data_url: crop.encoded.to_data_url(),
                                caption: format!(
                                    "2x zoomed precision crop around target '{target}'."
                                ),
                                region_norm: Some(region_norm),
                            }),
                            miss_cross_hint: None,
                            working_notes: Vec::new(),
                            live_screen_context: None,
                            user_preferences: Vec::new(),
                            on_aim: None,
                        };
                        if let Ok(Ok(refine_resp)) = tokio::time::timeout(
                            Duration::from_millis(3500),
                            self.model.plan(&zoom_req),
                        )
                        .await
                        {
                            total_cost_usd += refine_resp.estimated_cost_usd;
                            if let Some(refined) =
                                refine_resp.actions.iter().find_map(|a| match a {
                                    AgentAction::Click { point: p, .. }
                                    | AgentAction::ZoomClick { point: p, .. } => Some(*p),
                                    _ => None,
                                })
                            {
                                let in_crop = refined.x >= (region_norm[0] - 0.04)
                                    && refined.x <= (region_norm[2] + 0.04)
                                    && refined.y >= (region_norm[1] - 0.04)
                                    && refined.y <= (region_norm[3] + 0.04);
                                if in_crop {
                                    info!(
                                        %session_id,
                                        %target,
                                        orig_x = point.x,
                                        orig_y = point.y,
                                        new_x = refined.x,
                                        new_y = refined.y,
                                        "2x precision zoom refined small target click"
                                    );
                                    refined_point = refined;
                                }
                            }
                        }
                    }
                    action = AgentAction::Click {
                        point: refined_point,
                        button,
                        double,
                    };
                }

                // Pre-action visual verification for clicks against the planned frame.
                if let AgentAction::Click { ref mut point, .. } = action {
                    if options.verify_before_click
                        && let Some(patch) = PatchSnapshot::capture(&raw_frame, *point, 24)
                    {
                        let fresh = self.platform.capture_primary().await?.into_comparable()?;
                        if let VerificationOutcome::Changed { similarity } =
                            patch.verify_against(&fresh, 0.80)
                        {
                            info!(
                                %session_id,
                                similarity,
                                "pre-action visual verification detected screen change; aborting remaining batch to re-plan"
                            );
                            reusable_frame = Some((fresh, Instant::now()));
                            if !turn_executed.is_empty() {
                                aborted_reason = Some(format!(
                                    "cancelled remaining streamed step(s) because target pixels changed before click (similarity={similarity:.2}); inspect updated screen before retrying"
                                ));
                                break;
                            }
                            continue 'outer;
                        }
                    }
                    if options.enable_uia_snap {
                        let platform_for_snap = self.platform.clone();
                        let pt_copy = *point;
                        if let Ok(Some(snapped)) = tokio::task::spawn_blocking(move || {
                            platform_for_snap.snap_control_at(pt_copy)
                        })
                        .await
                        {
                            *point = snapped;
                        }
                    }
                }

                // Evaluate safety policy against the LIVE foreground window right before execution!
                let action_authorized = match self.policy.evaluate(&action, &live_ctx) {
                    PolicyDecision::Allow => true,
                    PolicyDecision::RequireConfirmation { risk, reason } => {
                        audit_events.push(AuditEvent::new(
                            session_id,
                            AuditCategory::ConfirmationRequested,
                            format!("Confirmation required ({risk:?}): {reason}"),
                        ));
                        let Some(handler) = &self.confirmation_handler else {
                            let summary = format!("Paused for confirmation: {reason}");
                            self.notify(AgentState::WaitingConfirm, &summary);
                            return Ok(self.finalize_report(
                                session_id,
                                AgentState::WaitingConfirm,
                                summary,
                                step_index,
                                total_cost_usd,
                                audit_events,
                            ));
                        };

                        // Snapshot pre-confirmation window identity and local click pixels so
                        // we can re-verify nothing shifted while the user was deciding.
                        let confirm_target = live_target.clone();
                        let confirm_patch = if let AgentAction::Click { point, .. } = &action {
                            let pre_frame = self
                                .platform
                                .capture_primary()
                                .await
                                .ok()
                                .and_then(|f| f.into_comparable().ok())
                                .filter(|f| !f.bytes.is_empty())
                                .unwrap_or_else(|| raw_frame.clone());
                            PatchSnapshot::capture(&pre_frame, *point, 24)
                        } else {
                            None
                        };

                        let confirm_msg = format!("Waiting for confirmation: {reason}");
                        self.notify(AgentState::WaitingConfirm, &confirm_msg);

                        let confirm_req = ConfirmationRequest {
                            action: action.clone(),
                            risk,
                            reason: reason.clone(),
                            foreground_title: confirm_target.window.title.clone(),
                            timeout: CONFIRMATION_TIMEOUT,
                        };
                        match self.await_confirmation(handler, confirm_req).await {
                            ConfirmationWaitOutcome::Approved => {
                                audit_events.push(AuditEvent::new(
                                    session_id,
                                    AuditCategory::ConfirmationDecision,
                                    format!("Approved high-risk action ({risk:?}): {reason}"),
                                ));
                                // Refresh user-input watermark & revision so clicking the confirm
                                // button or saying "确认" does not trigger false takeover/abort.
                                last_seen_user_input = self.platform.last_user_input_ms();
                                plan_revision = self.steering.revision();

                                // Mandatory post-approval re-verification: foreground handle/title
                                // and click local pixel neighborhood must match pre-confirmation state.
                                let post_target = self.platform.input_target()?;
                                let window_unchanged = confirm_target.same_window(&post_target)
                                    && confirm_target.window.title == post_target.window.title;
                                if !window_unchanged {
                                    let msg = "Approved action aborted: foreground window changed during confirmation".to_string();
                                    warn!(%session_id, "{msg}");
                                    audit_events.push(AuditEvent::new(
                                        session_id,
                                        AuditCategory::PolicyBlocked,
                                        msg.clone(),
                                    ));
                                    if turn_executed.is_empty() {
                                        turn_counter += 1;
                                        push_history(
                                            &mut history,
                                            TurnRecord {
                                                thought: plan_thought.clone(),
                                                actions_summary: format!("Aborted({action:?})"),
                                                outcome: format!(
                                                    "{msg}. Remaining steps in this batch were cancelled; inspect the fresh screenshot before deciding next steps."
                                                ),
                                                image_data_url: turn_thumb,
                                                call_id: None,
                                                tool_name: None,
                                                tool_arguments: None,
                                            },
                                        );
                                        continue 'outer;
                                    }
                                    aborted_reason = Some(format!(
                                        "{msg}; remaining steps in this batch were cancelled"
                                    ));
                                    break;
                                }

                                if let Some(ref patch) = confirm_patch {
                                    let post_frame =
                                        self.platform.capture_primary().await?.into_comparable()?;
                                    if let VerificationOutcome::Changed { similarity } =
                                        patch.verify_against(&post_frame, 0.80)
                                    {
                                        let msg = format!(
                                            "Approved click aborted: target pixels changed during confirmation (similarity={similarity:.2})"
                                        );
                                        warn!(%session_id, "{msg}");
                                        audit_events.push(AuditEvent::new(
                                            session_id,
                                            AuditCategory::PolicyBlocked,
                                            msg.clone(),
                                        ));
                                        reusable_frame = Some((post_frame, Instant::now()));
                                        if turn_executed.is_empty() {
                                            turn_counter += 1;
                                            push_history(
                                                &mut history,
                                                TurnRecord {
                                                    thought: plan_thought.clone(),
                                                    actions_summary: format!("Aborted({action:?})"),
                                                    outcome: format!(
                                                        "{msg}. Remaining steps in this batch were cancelled; inspect the fresh screenshot before retrying."
                                                    ),
                                                    image_data_url: turn_thumb,
                                                    call_id: None,
                                                    tool_name: None,
                                                    tool_arguments: None,
                                                },
                                            );
                                            continue 'outer;
                                        }
                                        aborted_reason = Some(format!(
                                            "{msg}; remaining steps in this batch were cancelled"
                                        ));
                                        break;
                                    }
                                }

                                // Belt-and-suspenders: ensure the live target is not now strictly denied.
                                let post_ctx = ActionContext {
                                    foreground_process: post_target.window.process_name.clone(),
                                    foreground_title: post_target.window.title.clone(),
                                    step_index,
                                    session_cost_usd: total_cost_usd,
                                };
                                if let PolicyDecision::Deny {
                                    reason: deny_reason,
                                } = self.policy.evaluate(&action, &post_ctx)
                                {
                                    audit_events.push(AuditEvent::new(
                                        session_id,
                                        AuditCategory::PolicyBlocked,
                                        deny_reason.clone(),
                                    ));
                                    let summary = format!("Blocked by policy: {deny_reason}");
                                    self.notify(AgentState::Error, &summary);
                                    return Ok(self.finalize_report(
                                        session_id,
                                        AgentState::Error,
                                        summary,
                                        step_index,
                                        total_cost_usd,
                                        audit_events,
                                    ));
                                }

                                live_target = post_target;
                                // Authorize ONLY this single confirmed action; subsequent actions
                                // still pass through full policy evaluation.
                                true
                            }
                            ConfirmationWaitOutcome::Rejected { detail, redirect } => {
                                audit_events.push(AuditEvent::new(
                                    session_id,
                                    AuditCategory::ConfirmationDecision,
                                    format!(
                                        "Rejected high-risk action ({risk:?}): {reason} ({detail})"
                                    ),
                                ));
                                last_seen_user_input = self.platform.last_user_input_ms();
                                plan_revision = self.steering.revision();
                                if let Some(redir) = redirect {
                                    live_instruction = format!(
                                        "{live_instruction}\nUser mid-turn update: {redir}"
                                    );
                                }
                                let reject_note = format!(
                                    "User REJECTED high-risk action ({reason}): {detail}. Remaining actions in this batch were cleared. Do NOT retry the rejected action; choose a safe alternative or call finish/blocked."
                                );
                                if turn_executed.is_empty() {
                                    turn_counter += 1;
                                    push_history(
                                        &mut history,
                                        TurnRecord {
                                            thought: plan_thought.clone(),
                                            actions_summary: format!("Rejected({action:?})"),
                                            outcome: reject_note,
                                            image_data_url: turn_thumb,
                                            call_id: None,
                                            tool_name: None,
                                            tool_arguments: None,
                                        },
                                    );
                                    continue 'outer;
                                }
                                aborted_reason = Some(reject_note);
                                break;
                            }
                            ConfirmationWaitOutcome::TimedOut => {
                                let msg = format!("Confirmation timed out: {reason}");
                                audit_events.push(AuditEvent::new(
                                    session_id,
                                    AuditCategory::ConfirmationDecision,
                                    msg.clone(),
                                ));
                                self.notify(AgentState::Paused, &msg);
                                return Ok(self.finalize_report(
                                    session_id,
                                    AgentState::Paused,
                                    msg,
                                    step_index,
                                    total_cost_usd,
                                    audit_events,
                                ));
                            }
                            ConfirmationWaitOutcome::Stopped => {
                                audit_events.push(AuditEvent::new(
                                    session_id,
                                    AuditCategory::ConfirmationDecision,
                                    "Confirmation immediately rejected by emergency stop",
                                ));
                                return Ok(self.finish_stopped(
                                    session_id,
                                    step_index,
                                    total_cost_usd,
                                    audit_events,
                                ));
                            }
                        }
                    }
                    PolicyDecision::Deny { reason } => {
                        audit_events.push(AuditEvent::new(
                            session_id,
                            AuditCategory::PolicyBlocked,
                            reason.clone(),
                        ));
                        let summary = format!("Blocked by policy: {reason}");
                        self.notify(AgentState::Error, &summary);
                        return Ok(self.finalize_report(
                            session_id,
                            AgentState::Error,
                            summary,
                            step_index,
                            total_cost_usd,
                            audit_events,
                        ));
                    }
                };

                if action_authorized {
                    if options.teach_mode
                        && !options.dry_run
                        && !matches!(
                            action,
                            AgentAction::InvokeTool { .. } | AgentAction::Wait { .. }
                        )
                    {
                        // In Teach mode we display the model's human-readable explanation on
                        // screen, so finish reading any trailing Completed event to populate
                        // `plan_thought` before rendering the guide callout.
                        while plan_thought.is_empty() {
                            match self.run_cancellable(plan_revision, stream_rx.recv()).await {
                                Ok(Some(PlanStreamEvent::Completed {
                                    thought,
                                    estimated_cost_usd,
                                })) => {
                                    plan_thought = thought;
                                    total_cost_usd += estimated_cost_usd;
                                    break;
                                }
                                Ok(Some(PlanStreamEvent::Action(_))) => {}
                                Ok(None) => break,
                                Err(InterruptKind::Stopped) => {
                                    return Ok(self.finish_stopped(
                                        session_id,
                                        step_index,
                                        total_cost_usd,
                                        audit_events,
                                    ));
                                }
                                Err(InterruptKind::Steered) => continue 'outer,
                            }
                        }
                        let guide_text =
                            format_teach_instruction(step_index + 1, &action, &plan_thought);
                        let wait_baseline_ms = self.platform.last_user_input_ms();
                        self.notify(AgentState::WaitingConfirm, &guide_text);
                        self.notify_action(&action);
                        self.notify_teach(TeachEvent::ShowGuide {
                            step: step_index + 1,
                            action: action.clone(),
                            instruction: guide_text.clone(),
                        });

                        audit_events.push(AuditEvent::new(
                            session_id,
                            AuditCategory::ActionExecuted,
                            format!("Teach guide step {}: {}", step_index + 1, guide_text),
                        ));

                        match self
                            .wait_for_teach_user_step(plan_revision, wait_baseline_ms, &raw_frame)
                            .await
                        {
                            Ok((settled_frame, global_diff)) => {
                                last_seen_user_input = self.platform.last_user_input_ms();
                                let after_target = self.platform.input_target().unwrap_or_default();
                                let window_changed = !live_target.same_window(&after_target);
                                if let Some(after) = settled_frame {
                                    reusable_frame = Some((after, Instant::now()));
                                }
                                step_index += 1;
                                let mut outcome =
                                    format!("Guided user ({guide_text}); user performed action");
                                if window_changed {
                                    outcome.push_str(&format!(
                                        " — foreground window changed to [{}] {}",
                                        after_target
                                            .window
                                            .process_name
                                            .as_deref()
                                            .unwrap_or("unknown"),
                                        after_target.window.title.as_deref().unwrap_or("untitled")
                                    ));
                                } else if let Some(d) = global_diff
                                    && d >= 0.004
                                {
                                    outcome.push_str(&format!(
                                        " — screen visibly changed ({:.1}% diff)",
                                        d * 100.0
                                    ));
                                } else {
                                    outcome.push_str(
                                            " — inspect the new screenshot carefully to guide the next step",
                                        );
                                }
                                push_history(
                                    &mut history,
                                    TurnRecord {
                                        thought: plan_thought.clone(),
                                        actions_summary: format!("Teach({action:?})"),
                                        outcome,
                                        image_data_url: turn_thumb,
                                        call_id: None,
                                        tool_name: None,
                                        tool_arguments: None,
                                    },
                                );
                                continue 'outer;
                            }
                            Err(TeachWaitInterrupt::Stopped) => {
                                return Ok(self.finish_stopped(
                                    session_id,
                                    step_index,
                                    total_cost_usd,
                                    audit_events,
                                ));
                            }
                            Err(TeachWaitInterrupt::Steered) => {
                                info!(%session_id, "mid-turn steering interrupted teach wait; re-planning");
                                continue 'outer;
                            }
                            Err(TeachWaitInterrupt::TimedOut) => {
                                let summary =
                                    "Teach mode paused after waiting for user action".to_string();
                                audit_events.push(AuditEvent::new(
                                    session_id,
                                    AuditCategory::SessionEnded,
                                    summary.clone(),
                                ));
                                self.notify(AgentState::Paused, &summary);
                                return Ok(self.finalize_report(
                                    session_id,
                                    AgentState::Paused,
                                    summary,
                                    step_index,
                                    total_cost_usd,
                                    audit_events,
                                ));
                            }
                        }
                    }

                    self.notify(AgentState::Acting, &live_instruction);
                    self.notify_action(&action);
                    let effective_dry_run = options.dry_run || options.teach_mode;

                    // Snapshot local target neighborhood right before GUI pointer actions for post-verification.
                    match &action {
                        AgentAction::Click { point, .. } => {
                            turn_last_click = Some(*point);
                            last_pointer_point = Some(*point);
                            if let Some(patch) = PatchSnapshot::capture(&raw_frame, *point, 24) {
                                target_patches.push(patch);
                            }
                        }
                        AgentAction::Move { point } | AgentAction::Scroll { point, .. } => {
                            last_pointer_point = Some(*point);
                            if let Some(patch) = PatchSnapshot::capture(&raw_frame, *point, 24) {
                                target_patches.push(patch);
                            }
                        }
                        AgentAction::Drag { from, to } => {
                            last_pointer_point = Some(*from);
                            if let Some(p1) = PatchSnapshot::capture(&raw_frame, *from, 24) {
                                target_patches.push(p1);
                            }
                            if let Some(p2) = PatchSnapshot::capture(&raw_frame, *to, 24) {
                                target_patches.push(p2);
                            }
                        }
                        AgentAction::OpenApp { app_name } => {
                            opened_apps.push(app_name.clone());
                        }
                        _ => {}
                    }

                    if let AgentAction::InvokeTool {
                        ref server,
                        ref tool_name,
                        ref arguments,
                    } = action
                    {
                        let (output_summary, audit_category) = if effective_dry_run {
                            (
                                format!("Dry-run tool {server}:{tool_name}"),
                                AuditCategory::ActionExecuted,
                            )
                        } else {
                            match self
                                .tools
                                .invoke(server, tool_name, arguments.clone())
                                .await
                            {
                                Ok(out) => {
                                    let category = if out.success {
                                        AuditCategory::ActionExecuted
                                    } else {
                                        AuditCategory::ActionEffectUnknown
                                    };
                                    let output = if out.success {
                                        format!(
                                            "Tool {server}:{tool_name} (success=true): {}",
                                            truncate_chars(&out.message, 4000)
                                        )
                                    } else {
                                        format!(
                                            "Tool {server}:{tool_name} returned success=false. Its external effect is unknown. Inspect current state before any retry. Result: {}",
                                            truncate_chars(&out.message, 4000)
                                        )
                                    };
                                    (output, category)
                                }
                                Err(err) => {
                                    warn!(
                                        %session_id,
                                        server,
                                        tool_name,
                                        error = %err,
                                        "tool invocation failed; feeding error observation back to model"
                                    );
                                    (
                                        format!(
                                            "Tool {server}:{tool_name} failed after dispatch may have started. Its external effect is unknown. Inspect current state before any retry. Error: {err}"
                                        ),
                                        AuditCategory::ActionEffectUnknown,
                                    )
                                }
                            }
                        };
                        // Keep tool outputs strictly in structured tool-result history,
                        // NEVER mutating `live_instruction` (prevents prompt injection & bloat).
                        exec_error_streak = 0;
                        turn_tool_outputs.push(output_summary.clone());
                        loop_detector.record(&action);
                        turn_executed_actions.push(action.clone());
                        turn_executed.push(output_summary.clone());
                        step_index += 1;
                        let mut event = AuditEvent::new(
                            session_id,
                            audit_category,
                            format!("Tool {server}:{tool_name} returned"),
                        );
                        event.target_app = live_target.window.process_name.clone();
                        audit_events.push(event);
                        if self.steering.revision() != plan_revision {
                            aborted_reason = Some(
                                    "user input changed while a tool call was in flight; its result was recorded and the remaining plan was cancelled".into(),
                                );
                            break;
                        }
                    } else if let AgentAction::Wait { millis } = action {
                        turn_dry_run = effective_dry_run;
                        if !effective_dry_run
                            && let Some(kind) = self
                                .execute_smart_wait(millis, plan_revision, &raw_frame, &live_target)
                                .await
                        {
                            match kind {
                                InterruptKind::Stopped => {
                                    return Ok(self.finish_stopped(
                                        session_id,
                                        step_index,
                                        total_cost_usd,
                                        audit_events,
                                    ));
                                }
                                InterruptKind::Steered => {
                                    aborted_reason =
                                        Some("wait interrupted by mid-turn steering".to_string());
                                    break;
                                }
                            }
                        }
                        loop_detector.record(&action);
                        turn_executed_actions.push(action.clone());
                        turn_executed.push(format!("{action:?}"));
                        step_index += 1;
                        audit_events.push(AuditEvent::new(
                            session_id,
                            AuditCategory::ActionExecuted,
                            format!("Executed {:?} (dry_run={})", action, effective_dry_run),
                        ));
                    } else if matches!(action, AgentAction::Annotate { .. }) {
                        // Visual-only overlay annotation: `notify_action` already dispatched it
                        // to the desktop overlay & tracker; do not mark `turn_had_gui_action`
                        // because `WDA_EXCLUDEFROMCAPTURE` keeps screenshots unchanged.
                        loop_detector.record(&action);
                        turn_executed_actions.push(action.clone());
                        turn_executed.push(format!("{action:?}"));
                        step_index += 1;
                        audit_events.push(AuditEvent::new(
                            session_id,
                            AuditCategory::ActionExecuted,
                            format!("Executed {:?} (dry_run={})", action, effective_dry_run),
                        ));
                    } else {
                        // Apply remaining inter-step rhythm only when a second GUI action
                        // arrives faster than the UI settle beat (never sleeps after the last step!).
                        if !effective_dry_run
                            && let Some((prev_at, min_gap_ms)) = pending_inter_step_gap.take()
                        {
                            let needed =
                                Duration::from_millis(min_gap_ms).saturating_sub(prev_at.elapsed());
                            if !needed.is_zero()
                                && let Some(kind) =
                                    self.sleep_cancellable(plan_revision, needed).await
                            {
                                match kind {
                                    InterruptKind::Stopped => {
                                        return Ok(self.finish_stopped(
                                            session_id,
                                            step_index,
                                            total_cost_usd,
                                            audit_events,
                                        ));
                                    }
                                    InterruptKind::Steered => {
                                        aborted_reason = Some(
                                                "cancelled remaining streamed steps due to mid-turn steering"
                                                    .to_string(),
                                            );
                                        break;
                                    }
                                }
                            }
                        }
                        let exec_res = if effective_dry_run {
                            self.platform.execute_action(&action, true).await
                        } else {
                            let guard =
                                || !self.is_stopped() && self.steering.revision() == plan_revision;
                            let res = self
                                .platform
                                .execute_checked(&action, &live_target, &guard)
                                .await;
                            self.platform.invalidate_frame_cache();
                            res
                        };
                        if let Err(err) = exec_res {
                            if self.is_stopped() {
                                return Ok(self.finish_stopped(
                                    session_id,
                                    step_index,
                                    total_cost_usd,
                                    audit_events,
                                ));
                            }
                            if self.steering.revision() != plan_revision {
                                aborted_reason = Some(
                                    "cancelled remaining streamed steps due to mid-turn steering"
                                        .to_string(),
                                );
                                break;
                            }
                            exec_error_streak += 1;
                            warn!(
                                %session_id,
                                streak = exec_error_streak,
                                error = %err,
                                "action execution interrupted; returning observation to model for re-planning"
                            );
                            audit_events.push(AuditEvent::new(
                                session_id,
                                AuditCategory::Error,
                                format!("Action {:?} interrupted: {err}", action),
                            ));
                            if exec_error_streak >= MAX_EXEC_ERROR_STREAK {
                                let summary = format!(
                                    "Action repeatedly blocked or interrupted ({MAX_EXEC_ERROR_STREAK} times): {err}"
                                );
                                self.notify(AgentState::Error, &summary);
                                return Ok(self.finalize_report(
                                    session_id,
                                    AgentState::Error,
                                    summary,
                                    step_index,
                                    total_cost_usd,
                                    audit_events,
                                ));
                            }
                            if turn_executed.is_empty() {
                                turn_executed.push(format!("{action:?} (interrupted)"));
                            }
                            aborted_reason = Some(format!(
                                "action {:?} was interrupted ({err}); inspect the fresh screenshot and live foreground window before continuing",
                                action
                            ));
                            break;
                        }
                        exec_error_streak = 0;
                        turn_dry_run = effective_dry_run;
                        turn_had_gui_action = true;
                        loop_detector.record(&action);
                        turn_executed_actions.push(action.clone());
                        turn_executed.push(format!("{action:?}"));
                        step_index += 1;
                        audit_events.push(AuditEvent::new(
                            session_id,
                            AuditCategory::ActionExecuted,
                            format!("Executed {:?} (dry_run={})", action, effective_dry_run),
                        ));

                        let gap_ms = match &action {
                            AgentAction::Click { .. }
                            | AgentAction::Drag { .. }
                            | AgentAction::Scroll { .. }
                            | AgentAction::PressHotkey { .. } => 55,
                            AgentAction::TypeText { .. } => 45,
                            AgentAction::OpenApp { .. } => 140,
                            _ => 0,
                        };
                        if !effective_dry_run && gap_ms > 0 {
                            pending_inter_step_gap = Some((Instant::now(), gap_ms));
                        }
                    }
                }
            }

            // Reconcile the background streaming planner task after the receive loop ends.
            if aborted_reason.is_none()
                && !skipped_trailing_finish
                && let Some(handle) = plan_guard.0.take()
            {
                match self.run_cancellable(plan_revision, handle).await {
                    Ok(Ok(Ok(()))) => {}
                    Ok(Ok(Err(err))) => {
                        if received_actions == 0 {
                            let msg = format!("{err:#}");
                            if is_recoverable_plan_error(&msg)
                                && plan_error_retries < MAX_PLAN_ERROR_RETRIES
                            {
                                plan_error_retries += 1;
                                warn!(
                                    %session_id,
                                    retry = plan_error_retries,
                                    error = %msg,
                                    "recoverable model output error; feeding observation back to re-plan"
                                );
                                push_history(
                                    &mut history,
                                    TurnRecord {
                                        thought: String::new(),
                                        actions_summary: "(invalid tool call)".into(),
                                        outcome: format!(
                                            "ERROR: Your previous response could not be parsed or executed ({msg}). Return a valid tool call with coordinates strictly inside the declared coordinate space."
                                        ),
                                        image_data_url: None,
                                        call_id: None,
                                        tool_name: None,
                                        tool_arguments: None,
                                    },
                                );
                                continue 'outer;
                            }
                            return Err(err);
                        }
                        aborted_reason = Some(format!(
                            "model stream ended with error after executing {} step(s) ({err})",
                            turn_executed.len()
                        ));
                    }
                    Ok(Err(join_err)) => {
                        if received_actions == 0 {
                            return Err(anyhow::anyhow!("planner task panicked: {join_err}"));
                        }
                        aborted_reason = Some(format!("planner task ended early ({join_err})"));
                    }
                    Err(InterruptKind::Stopped) => {
                        return Ok(self.finish_stopped(
                            session_id,
                            step_index,
                            total_cost_usd,
                            audit_events,
                        ));
                    }
                    Err(InterruptKind::Steered) => {
                        if turn_executed.is_empty() {
                            continue 'outer;
                        }
                        aborted_reason = Some("interrupted by user mid-turn steering".to_string());
                    }
                }
            }
            // Drop `plan_guard` explicitly to abort any still-open HTTP SSE stream immediately.
            drop(plan_guard);

            // Guard against empty action responses so missing tool calls NEVER count as finished.
            if received_actions == 0 && aborted_reason.is_none() {
                empty_plan_retries += 1;
                if empty_plan_retries > MAX_EMPTY_PLAN_RETRIES {
                    let summary = "Model returned no executable tool calls; task aborted without claiming success".to_string();
                    audit_events.push(AuditEvent::new(
                        session_id,
                        AuditCategory::Error,
                        summary.clone(),
                    ));
                    self.notify(AgentState::Error, &summary);
                    return Ok(self.finalize_report(
                        session_id,
                        AgentState::Error,
                        summary,
                        step_index,
                        total_cost_usd,
                        audit_events,
                    ));
                }
                push_history(
                    &mut history,
                    TurnRecord {
                        thought: plan_thought.clone(),
                        actions_summary: "(no tool called)".into(),
                        outcome: "ERROR: You returned no tool call. Call an action tool, blocked, or finish (alone, only after verification).".into(),
                        image_data_url: None,
                        call_id: None,
                        tool_name: None,
                        tool_arguments: None,
                    },
                );
                continue 'outer;
            }

            // Honest post-action verification: combine dense local target patch diff +
            // foreground window/focus transition + global diff, with fast adaptive settle.
            let mut ui_effect_observed = None;
            if !turn_executed.is_empty() {
                let mut outcome = if let Some(reason) = aborted_reason {
                    format!(
                        "partially executed {} step(s); {reason}",
                        turn_executed.len()
                    )
                } else if turn_had_gui_action && !turn_dry_run {
                    let initial_settle_ms = if !opened_apps.is_empty() { 110 } else { 55 };
                    if let Some(InterruptKind::Stopped) = self
                        .sleep_cancellable(plan_revision, Duration::from_millis(initial_settle_ms))
                        .await
                    {
                        return Ok(self.finish_stopped(
                            session_id,
                            step_index,
                            total_cost_usd,
                            audit_events,
                        ));
                    }

                    let mut settled_frame = self
                        .platform
                        .capture_primary()
                        .await
                        .ok()
                        .and_then(|f| f.into_comparable().ok());

                    // Optional single follow-up check only if first probe showed motion still settling.
                    if let Some(ref first_after) = settled_frame {
                        let initial_global =
                            frame_difference(&raw_frame, first_after).unwrap_or(0.0);
                        let initial_local: usize = target_patches
                            .iter()
                            .filter_map(|p| p.changed_pixels(first_after))
                            .max()
                            .unwrap_or(0);
                        if initial_global >= 0.004 || initial_local >= 4 {
                            if let Some(InterruptKind::Stopped) = self
                                .sleep_cancellable(plan_revision, Duration::from_millis(65))
                                .await
                            {
                                return Ok(self.finish_stopped(
                                    session_id,
                                    step_index,
                                    total_cost_usd,
                                    audit_events,
                                ));
                            }
                            if let Ok(raw2) = self.platform.capture_primary().await
                                && let Ok(cmp2) = raw2.into_comparable()
                            {
                                settled_frame = Some(cmp2);
                            }
                        }
                    }

                    let after_target = self.platform.input_target().unwrap_or_default();
                    let window_changed = !before_batch_target.same_window(&after_target);
                    let focus_or_caret_changed = !before_batch_target.same_recipient(&after_target)
                        || before_batch_target.caret != after_target.caret;

                    let (global_diff, max_target_px) = if let Some(ref after) = settled_frame {
                        let gd = frame_difference(&raw_frame, after);
                        let local_px = target_patches
                            .iter()
                            .filter_map(|p| p.changed_pixels(after))
                            .max();
                        (gd, local_px)
                    } else {
                        (None, None)
                    };

                    // Cache settled frame so the next turn starts immediately without a duplicate capture.
                    if let Some(after) = settled_frame {
                        reusable_frame = Some((after, Instant::now()));
                    }

                    let mut parts = vec![format!("executed {} step(s)", turn_executed.len())];

                    // Explicit OpenApp focus verification.
                    let mut open_app_verified = false;
                    for app in &opened_apps {
                        if self.platform.app_is_focused(app, &after_target.window) {
                            open_app_verified = true;
                            parts.push(format!(
                                "app '{app}' is now focused ([{}] {})",
                                after_target
                                    .window
                                    .process_name
                                    .as_deref()
                                    .unwrap_or("unknown"),
                                after_target.window.title.as_deref().unwrap_or("untitled")
                            ));
                        } else {
                            parts.push(format!(
                                "WARNING: requested app '{app}' is NOT in foreground (current: [{}] {}); inspect the live screenshot or try another visible entry point",
                                after_target
                                    .window
                                    .process_name
                                    .as_deref()
                                    .unwrap_or("unknown"),
                                after_target
                                    .window
                                    .title
                                    .as_deref()
                                    .unwrap_or("untitled")
                            ));
                        }
                    }

                    let effective_change = if !target_patches.is_empty() {
                        let target_px = max_target_px.unwrap_or(0);
                        let g_pct = global_diff.unwrap_or(0.0) * 100.0;
                        if target_px >= 4 {
                            parts.push(format!(
                                "target area changed ({target_px} px near click; {g_pct:.1}% full-screen diff)"
                            ));
                            true
                        } else if window_changed {
                            parts.push(format!(
                                "foreground window changed to [{}] {}",
                                after_target
                                    .window
                                    .process_name
                                    .as_deref()
                                    .unwrap_or("unknown"),
                                after_target.window.title.as_deref().unwrap_or("untitled")
                            ));
                            true
                        } else if focus_or_caret_changed {
                            parts.push(format!(
                                "input focus/caret changed ({g_pct:.1}% full-screen diff)"
                            ));
                            true
                        } else if global_diff.is_some_and(|d| d >= 0.002) {
                            // Clicking a button (e.g. Send / tab / sidebar item) commonly updates
                            // another area of the window while the button itself stays static.
                            // Report the observed change objectively; NEVER flag as missed or draw a red cross!
                            parts.push(format!(
                                "full screen changed ({g_pct:.1}% diff; {target_px} px near click) — inspect the new screenshot to verify the effect"
                            ));
                            true
                        } else {
                            unchanged_streak += 1;
                            parts.push(format!(
                                "no visible screen or focus change detected ({g_pct:.2}% full-screen diff, {target_px} px near click; attempt #{unchanged_streak}) — adjust target, try a hotkey, or call look_closer"
                            ));
                            false
                        }
                    } else if open_app_verified || window_changed || focus_or_caret_changed {
                        if window_changed && opened_apps.is_empty() {
                            parts.push(format!(
                                "foreground window changed to [{}] {}",
                                after_target
                                    .window
                                    .process_name
                                    .as_deref()
                                    .unwrap_or("unknown"),
                                after_target.window.title.as_deref().unwrap_or("untitled")
                            ));
                        }
                        true
                    } else if let Some(d) = global_diff
                        && d >= 0.001
                    {
                        parts.push(format!("screen changed ({:.1}% diff)", d * 100.0));
                        true
                    } else {
                        unchanged_streak += 1;
                        parts.push(format!(
                            "no visible screen or focus change detected (attempt #{unchanged_streak})"
                        ));
                        false
                    };
                    ui_effect_observed = Some(effective_change);

                    if effective_change {
                        unchanged_streak = 0;
                        consecutive_missed_clicks = 0;
                        last_missed_click = None;
                    } else if let Some(pt) = turn_last_click {
                        // Only draw a red crosshair + attach 2x crop when truly nothing changed.
                        consecutive_missed_clicks = consecutive_missed_clicks.saturating_add(1);
                        last_missed_click = Some(pt);
                    }

                    if !turn_tool_outputs.is_empty() {
                        parts.push(turn_tool_outputs.join("\n"));
                    }
                    parts.join("; ")
                } else if !turn_tool_outputs.is_empty() {
                    turn_tool_outputs.join("\n")
                } else {
                    format!(
                        "executed {} step(s){}",
                        turn_executed.len(),
                        if turn_dry_run { " (dry_run=true)" } else { "" }
                    )
                };

                if turn_had_gui_action && !turn_dry_run {
                    let (category, status) = match ui_effect_observed {
                        Some(true) => (
                            AuditCategory::UiEffectObserved,
                            "UI changed after the action batch; goal completion still requires task-level verification",
                        ),
                        Some(false) | None => (
                            AuditCategory::ActionEffectUnknown,
                            "No reliable UI effect was observed after the action batch; inspect current state before retrying",
                        ),
                    };
                    let mut event = AuditEvent::new(
                        session_id,
                        category,
                        format!("GUI action batch: {status}"),
                    );
                    event.target_app = before_batch_target.window.process_name.clone();
                    audit_events.push(event);
                }

                if skipped_trailing_finish {
                    outcome.push_str(
                        "; trailing finish was deferred until the updated screenshot is verified — call finish ALONE if the goal is visibly complete",
                    );
                }

                turn_counter += 1;
                let (tool_name, tool_arguments) = serialize_turn_call(
                    &turn_executed_actions,
                    sent_img_w,
                    sent_img_h,
                    model_coord_space,
                );
                push_history(
                    &mut history,
                    TurnRecord {
                        thought: plan_thought.clone(),
                        actions_summary: turn_executed.join(" -> "),
                        outcome,
                        image_data_url: turn_thumb,
                        call_id: tool_name
                            .as_ref()
                            .map(|_| format!("call_turn_{turn_counter}")),
                        tool_name,
                        tool_arguments,
                    },
                );

                // Stagnation circuit breaker: do not burn 30 steps when repeated turns change nothing.
                if !turn_dry_run && unchanged_streak >= MAX_UNCHANGED_STREAK {
                    let summary = format!(
                        "Loop detected: {MAX_UNCHANGED_STREAK} consecutive turns produced no target or focus progress"
                    );
                    warn!(%session_id, "{summary}");
                    audit_events.push(AuditEvent::new(
                        session_id,
                        AuditCategory::Error,
                        summary.clone(),
                    ));
                    self.notify(AgentState::Error, &summary);
                    return Ok(self.finalize_report(
                        session_id,
                        AgentState::Error,
                        summary,
                        step_index,
                        total_cost_usd,
                        audit_events,
                    ));
                }
            }
        }
    }
}

fn push_history(history: &mut Vec<TurnRecord>, record: TurnRecord) {
    history.push(record);
    if history.len() > 8 {
        history.remove(0);
    }
}

fn is_sensitive_preference(text: &str) -> bool {
    let lower = text.to_lowercase();
    [
        "sk-",
        "api_key",
        "apikey",
        "password",
        "passwd",
        "secret",
        "token",
        "密码",
        "密钥",
        "验证码",
        "银行卡",
    ]
    .iter()
    .any(|kw| lower.contains(kw))
}

fn is_recoverable_plan_error(msg: &str) -> bool {
    let lower = msg.to_ascii_lowercase();
    [
        "invalid json arguments",
        "tool arguments must be an object",
        "unknown desktop tool",
        "unsupported step in act",
        "missing '",
        "missing completion summary",
        "empty action batch",
        "empty hotkey",
        "empty app name",
        "invalid screen coordinates",
        "outside the current",
        "outside 0..1000",
        "normalized coordinate out of range",
        "模型未返回有效工具调用",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

fn project_model_coord(
    pt: NormalizedPoint,
    img_w: u32,
    img_h: u32,
    space: CoordinateSpace,
) -> Option<(u32, u32)> {
    match space {
        CoordinateSpace::Normalized1000 => Some((
            (pt.x.clamp(0.0, 1.0) * 1000.0).round() as u32,
            (pt.y.clamp(0.0, 1.0) * 1000.0).round() as u32,
        )),
        CoordinateSpace::Pixel => {
            if img_w == 0 || img_h == 0 {
                return None;
            }
            let x = (pt.x.clamp(0.0, 1.0) * img_w.saturating_sub(1).max(1) as f32).round() as u32;
            let y = (pt.y.clamp(0.0, 1.0) * img_h.saturating_sub(1).max(1) as f32).round() as u32;
            Some((x, y))
        }
    }
}

fn serialize_act_step(
    action: &AgentAction,
    img_w: u32,
    img_h: u32,
    space: CoordinateSpace,
) -> Option<serde_json::Value> {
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
            let (x, y) = project_model_coord(*point, img_w, img_h, space)?;
            let kind = if *double {
                "double_click"
            } else if *button == MouseButton::Right {
                "right_click"
            } else {
                "click"
            };
            Some(serde_json::json!({ "action": kind, "x": x, "y": y }))
        }
        AgentAction::Move { point } => {
            let (x, y) = project_model_coord(*point, img_w, img_h, space)?;
            Some(serde_json::json!({ "action": "move", "x": x, "y": y }))
        }
        AgentAction::Drag { from, to } => {
            let (fx, fy) = project_model_coord(*from, img_w, img_h, space)?;
            let (tx, ty) = project_model_coord(*to, img_w, img_h, space)?;
            Some(serde_json::json!({
                "action": "drag",
                "x": fx,
                "y": fy,
                "to_x": tx,
                "to_y": ty
            }))
        }
        AgentAction::Scroll {
            point,
            delta_x,
            delta_y,
        } => {
            let (x, y) = project_model_coord(*point, img_w, img_h, space)?;
            Some(serde_json::json!({
                "action": "scroll",
                "x": x,
                "y": y,
                "delta_x": delta_x,
                "delta_y": delta_y
            }))
        }
        AgentAction::TypeText { text } => {
            Some(serde_json::json!({ "action": "type_text", "text": text }))
        }
        AgentAction::PressHotkey { keys } => {
            Some(serde_json::json!({ "action": "press_hotkey", "keys": keys }))
        }
        AgentAction::OpenApp { app_name } => {
            Some(serde_json::json!({ "action": "open_app", "app_name": app_name }))
        }
        AgentAction::Wait { millis } => {
            Some(serde_json::json!({ "action": "wait", "millis": millis }))
        }
        AgentAction::Annotate {
            point,
            label,
            duration_ms,
        } => {
            let (x, y) = project_model_coord(*point, img_w, img_h, space)?;
            let (shape, clean_label) = swoop_models::schema::split_annotate_shape_prefix(label);
            Some(serde_json::json!({
                "action": "annotate",
                "x": x,
                "y": y,
                "label": clean_label,
                "shape": shape,
                "duration_ms": duration_ms
            }))
        }
        AgentAction::LookCloser => Some(serde_json::json!({ "action": "look_closer" })),
        _ => None,
    }
}

/// Convert executed actions into a strictly schema-compliant `(tool_name, json_arguments)` pair
/// projected into the exact `(img_w, img_h, space)` sent on that turn — never leaking internal
/// `0.0..1.0` normalized floats or Rust enum serialization into assistant tool-call history.
fn serialize_turn_call(
    actions: &[AgentAction],
    img_w: u32,
    img_h: u32,
    space: CoordinateSpace,
) -> (Option<String>, Option<String>) {
    if actions.is_empty() {
        return (None, None);
    }
    if actions.len() == 1 {
        let (name, val) = match &actions[0] {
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
                let Some((x, y)) = project_model_coord(*point, img_w, img_h, space) else {
                    return (None, None);
                };
                (
                    "click".to_string(),
                    serde_json::json!({ "x": x, "y": y, "button": button, "double": double }),
                )
            }
            AgentAction::Move { point } => {
                let Some((x, y)) = project_model_coord(*point, img_w, img_h, space) else {
                    return (None, None);
                };
                ("move".to_string(), serde_json::json!({ "x": x, "y": y }))
            }
            AgentAction::Drag { from, to } => {
                let (Some((fx, fy)), Some((tx, ty))) = (
                    project_model_coord(*from, img_w, img_h, space),
                    project_model_coord(*to, img_w, img_h, space),
                ) else {
                    return (None, None);
                };
                (
                    "drag".to_string(),
                    serde_json::json!({ "from_x": fx, "from_y": fy, "to_x": tx, "to_y": ty }),
                )
            }
            AgentAction::Scroll {
                point,
                delta_x,
                delta_y,
            } => {
                let Some((x, y)) = project_model_coord(*point, img_w, img_h, space) else {
                    return (None, None);
                };
                (
                    "scroll".to_string(),
                    serde_json::json!({ "x": x, "y": y, "delta_x": delta_x, "delta_y": delta_y }),
                )
            }
            AgentAction::TypeText { text } => {
                ("type_text".to_string(), serde_json::json!({ "text": text }))
            }
            AgentAction::PressHotkey { keys } => (
                "press_hotkey".to_string(),
                serde_json::json!({ "keys": keys }),
            ),
            AgentAction::OpenApp { app_name } => (
                "open_app".to_string(),
                serde_json::json!({ "app_name": app_name }),
            ),
            AgentAction::Wait { millis } => {
                ("wait".to_string(), serde_json::json!({ "millis": millis }))
            }
            AgentAction::Annotate {
                point,
                label,
                duration_ms,
            } => {
                let Some((x, y)) = project_model_coord(*point, img_w, img_h, space) else {
                    return (None, None);
                };
                let (shape, clean_label) = swoop_models::schema::split_annotate_shape_prefix(label);
                (
                    "annotate".to_string(),
                    serde_json::json!({
                        "x": x,
                        "y": y,
                        "label": clean_label,
                        "shape": shape,
                        "duration_ms": duration_ms
                    }),
                )
            }
            AgentAction::InvokeTool {
                server,
                tool_name,
                arguments,
            } => (
                swoop_models::schema::qualified_tool_name(server, tool_name),
                arguments.clone(),
            ),
            AgentAction::TakeNote { note } => {
                ("take_note".to_string(), serde_json::json!({ "note": note }))
            }
            AgentAction::Remember { preference } => (
                "remember".to_string(),
                serde_json::json!({ "preference": preference }),
            ),
            _ => return (None, None),
        };
        return (Some(name), Some(val.to_string()));
    }
    let steps: Vec<serde_json::Value> = actions
        .iter()
        .filter_map(|a| serialize_act_step(a, img_w, img_h, space))
        .collect();
    if steps.is_empty() {
        return (None, None);
    }
    (
        Some("act".to_string()),
        Some(serde_json::json!({ "steps": steps }).to_string()),
    )
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    let trimmed = s.trim();
    if trimmed.chars().count() <= max_chars {
        return trimmed.to_string();
    }
    let mut out: String = trimmed.chars().take(max_chars.saturating_sub(1)).collect();
    out.push('…');
    out
}

fn format_teach_instruction(step: u32, action: &AgentAction, thought: &str) -> String {
    let action_hint = match action {
        AgentAction::Annotate { label, .. } => {
            let (_, clean) = swoop_models::schema::split_annotate_shape_prefix(label);
            if !clean.trim().is_empty() {
                return format!("第 {step} 步：{}", truncate_chars(clean, 72));
            }
            "查看此处".to_string()
        }
        AgentAction::Click { double: true, .. } | AgentAction::ZoomClick { double: true, .. } => {
            "双击此处".to_string()
        }
        AgentAction::Click {
            button: MouseButton::Right,
            ..
        }
        | AgentAction::ZoomClick {
            button: MouseButton::Right,
            ..
        } => "右键点击此处".to_string(),
        AgentAction::Click { .. } | AgentAction::ZoomClick { .. } => "点击此处".to_string(),
        AgentAction::Drag { .. } => "按住此处拖拽到目标".to_string(),
        AgentAction::Scroll { delta_y, .. } => {
            if *delta_y >= 0 {
                "在此处向上滚动".to_string()
            } else {
                "在此处向下滚动".to_string()
            }
        }
        AgentAction::TypeText { text } => format!("输入「{}」", truncate_chars(text, 24)),
        AgentAction::PressHotkey { keys } => format!("按快捷键 {}", keys.join("+")),
        AgentAction::OpenApp { app_name } => format!("打开或切换到「{app_name}」"),
        _ => "按提示操作".to_string(),
    };

    let clean_thought = thought.trim();
    if !clean_thought.is_empty() && !clean_thought.starts_with('{') {
        format!(
            "第 {step} 步 · {action_hint}：{}",
            truncate_chars(clean_thought, 60)
        )
    } else {
        format!("第 {step} 步 · {action_hint}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use swoop_models::{MockOperatorModel, ModelProfile, PlanResponse, ProviderKind, SpeedTier};
    use swoop_platform::MockPlatform;
    use swoop_policy::PolicyConfig;
    use swoop_tools::{MouseButton, ToolDescriptor, ToolOutput, ToolProvider};
    use swoop_vision::{
        DisplayInfo, FrameFormat, NormalizedPoint, ScreenFrame, ScreenRect, WindowRegion,
    };

    fn test_profile(name: &str) -> ModelProfile {
        ModelProfile {
            name: name.into(),
            provider: ProviderKind::OpenAiCompatible,
            base_url: "http://localhost".into(),
            model_id: name.into(),
            tier: SpeedTier::Fast,
        }
    }

    #[tokio::test]
    async fn runs_mock_task_end_to_end() {
        let engine = SwoopEngine::new(
            Arc::new(MockPlatform::default()),
            Arc::new(MockOperatorModel::default()),
            PolicyEngine::new(PolicyConfig::default()),
        );

        let report = engine
            .run_task("打开记事本", RunOptions::default())
            .await
            .unwrap();

        assert_eq!(report.final_state, AgentState::Idle);
        assert!(report.summary.contains("打开记事本"));
        assert_eq!(report.audit_events.len(), 2);
    }

    #[tokio::test]
    async fn detects_repeated_action_loop() {
        struct LoopingModel {
            profile: ModelProfile,
        }
        #[async_trait]
        impl OperatorModel for LoopingModel {
            fn profile(&self) -> &ModelProfile {
                &self.profile
            }
            async fn plan(&self, _request: &PlanRequest) -> Result<PlanResponse> {
                Ok(PlanResponse {
                    thought: "click again".into(),
                    actions: vec![AgentAction::Click {
                        point: NormalizedPoint { x: 0.5, y: 0.5 },
                        button: MouseButton::Left,
                        double: false,
                    }],
                    estimated_cost_usd: 0.0,
                })
            }
        }

        let engine = SwoopEngine::new(
            Arc::new(MockPlatform::default()),
            Arc::new(LoopingModel {
                profile: test_profile("loop"),
            }),
            PolicyEngine::new(PolicyConfig::default()),
        );

        let report = engine
            .run_task("Keep clicking", RunOptions::default())
            .await
            .unwrap();

        assert_eq!(report.final_state, AgentState::Error);
        assert!(report.summary.contains("Loop detected"));
        assert_eq!(report.steps_taken, 2);
    }

    #[tokio::test]
    async fn detects_multi_step_alternating_loop_and_caps_batch_steps() {
        struct BatchOverrunModel {
            profile: ModelProfile,
        }
        #[async_trait]
        impl OperatorModel for BatchOverrunModel {
            fn profile(&self) -> &ModelProfile {
                &self.profile
            }
            async fn plan(&self, _request: &PlanRequest) -> Result<PlanResponse> {
                Ok(PlanResponse {
                    thought: "run 4 steps".into(),
                    actions: vec![
                        AgentAction::Click {
                            point: NormalizedPoint { x: 0.2, y: 0.2 },
                            button: MouseButton::Left,
                            double: false,
                        },
                        AgentAction::TypeText { text: "hi".into() },
                        AgentAction::Click {
                            point: NormalizedPoint { x: 0.8, y: 0.8 },
                            button: MouseButton::Left,
                            double: false,
                        },
                    ],
                    estimated_cost_usd: 0.0,
                })
            }
        }

        let platform = Arc::new(MockPlatform::default());
        let engine = SwoopEngine::new(
            platform.clone(),
            Arc::new(BatchOverrunModel {
                profile: test_profile("cap"),
            }),
            PolicyEngine::new(PolicyConfig {
                max_steps_per_task: 2,
                ..Default::default()
            }),
        );

        let report = engine
            .run_task(
                "respect step limit",
                RunOptions {
                    dry_run: false,
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        assert_eq!(report.final_state, AgentState::Error);
        assert_eq!(report.steps_taken, 2);
        assert_eq!(platform.recorded_actions().len(), 2);
    }

    #[tokio::test]
    async fn aborts_in_flight_plan_quickly_on_emergency_stop() {
        let platform = Arc::new(MockPlatform::default());
        let p_clone = platform.clone();

        struct SlowModel {
            profile: ModelProfile,
            platform: Arc<MockPlatform>,
        }
        #[async_trait]
        impl OperatorModel for SlowModel {
            fn profile(&self) -> &ModelProfile {
                &self.profile
            }
            async fn plan(&self, _req: &PlanRequest) -> Result<PlanResponse> {
                let p = self.platform.clone();
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_millis(30)).await;
                    p.trigger_cancel();
                });
                tokio::time::sleep(Duration::from_millis(500)).await;
                Ok(PlanResponse {
                    thought: "too late".into(),
                    actions: vec![AgentAction::TypeText { text: "no".into() }],
                    estimated_cost_usd: 0.0,
                })
            }
        }

        let start = Instant::now();
        let engine = SwoopEngine::new(
            platform.clone(),
            Arc::new(SlowModel {
                profile: test_profile("slow"),
                platform: p_clone,
            }),
            PolicyEngine::new(PolicyConfig::default()),
        );
        let report = engine
            .run_task(
                "slow work",
                RunOptions {
                    dry_run: false,
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        assert_eq!(report.final_state, AgentState::Paused);
        assert!(platform.recorded_actions().is_empty());
        assert!(
            start.elapsed() < Duration::from_millis(200),
            "cancellation took {:?}",
            start.elapsed()
        );
    }

    #[tokio::test]
    async fn yields_immediately_on_user_physical_input() {
        let platform = Arc::new(MockPlatform::default());
        let p_clone = platform.clone();

        struct TriggerInputModel {
            profile: ModelProfile,
            platform: Arc<MockPlatform>,
        }
        #[async_trait]
        impl OperatorModel for TriggerInputModel {
            fn profile(&self) -> &ModelProfile {
                &self.profile
            }
            async fn plan(&self, _req: &PlanRequest) -> Result<PlanResponse> {
                self.platform.simulate_user_input(999_999);
                Ok(PlanResponse {
                    thought: "step 1".into(),
                    actions: vec![AgentAction::TypeText {
                        text: "must not execute".into(),
                    }],
                    estimated_cost_usd: 0.0,
                })
            }
        }

        let engine = SwoopEngine::new(
            platform.clone(),
            Arc::new(TriggerInputModel {
                profile: test_profile("takeover"),
                platform: p_clone,
            }),
            PolicyEngine::new(PolicyConfig::default()),
        );
        let report = engine
            .run_task(
                "Do work",
                RunOptions {
                    dry_run: false,
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        assert_eq!(report.final_state, AgentState::UserTakeover);
        assert!(platform.recorded_actions().is_empty());
    }

    #[tokio::test]
    async fn mid_turn_steering_discards_stale_queue_and_redirects() {
        let steering = Arc::new(SteeringController::new());
        let steering_in_model = steering.clone();
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_in_model = calls.clone();

        struct SteerableModel {
            profile: ModelProfile,
            steering: Arc<SteeringController>,
            calls: Arc<AtomicUsize>,
        }
        #[async_trait]
        impl OperatorModel for SteerableModel {
            fn profile(&self) -> &ModelProfile {
                &self.profile
            }
            async fn plan(&self, req: &PlanRequest) -> Result<PlanResponse> {
                let n = self.calls.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    self.steering.submit_live_input("不对，改去设置页");
                    Ok(PlanResponse {
                        thought: "old plan".into(),
                        actions: vec![
                            AgentAction::Wait { millis: 1 },
                            AgentAction::TypeText {
                                text: "should never run".into(),
                            },
                        ],
                        estimated_cost_usd: 0.0,
                    })
                } else {
                    assert!(req.instruction.contains("不对，改去设置页"));
                    Ok(PlanResponse {
                        thought: "redirected".into(),
                        actions: vec![AgentAction::Finish {
                            summary: "Redirected to Settings".into(),
                        }],
                        estimated_cost_usd: 0.0,
                    })
                }
            }
        }

        let platform = Arc::new(MockPlatform::default());
        let engine = SwoopEngine::new(
            platform.clone(),
            Arc::new(SteerableModel {
                profile: test_profile("steer"),
                steering: steering_in_model,
                calls: calls_in_model,
            }),
            PolicyEngine::new(PolicyConfig::default()),
        )
        .with_steering(steering);

        let report = engine
            .run_task("打开首页", RunOptions::default())
            .await
            .unwrap();

        assert_eq!(report.final_state, AgentState::Idle);
        assert_eq!(report.summary, "Redirected to Settings");
        assert!(platform.recorded_actions().is_empty());
    }

    #[tokio::test]
    async fn steering_between_precheck_and_input_injection_blocks_stale_action() {
        let steering = Arc::new(SteeringController::new());
        let triggered = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let triggered_in_platform = triggered.clone();

        struct SteerAtInjectionPlatform {
            inner: MockPlatform,
            steering: Arc<SteeringController>,
            triggered: Arc<std::sync::atomic::AtomicBool>,
        }
        #[async_trait]
        impl PlatformBackend for SteerAtInjectionPlatform {
            fn list_displays(&self) -> Result<Vec<DisplayInfo>> {
                self.inner.list_displays()
            }
            async fn capture_primary(&self) -> Result<ScreenFrame> {
                self.inner.capture_primary().await
            }
            fn foreground_window(&self) -> Result<swoop_platform::ForegroundWindow> {
                self.inner.foreground_window()
            }
            async fn execute_action(&self, action: &AgentAction, dry_run: bool) -> Result<()> {
                self.inner.execute_action(action, dry_run).await
            }
            async fn execute_checked(
                &self,
                action: &AgentAction,
                target: &InputTarget,
                current: &(dyn Fn() -> bool + Send + Sync),
            ) -> Result<()> {
                self.triggered.store(true, Ordering::SeqCst);
                self.steering.submit_live_input("改成只查看，不要点击");
                self.inner.execute_checked(action, target, current).await
            }
        }

        let platform = Arc::new(SteerAtInjectionPlatform {
            inner: MockPlatform::default(),
            steering: steering.clone(),
            triggered: triggered_in_platform,
        });
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_in_model = calls.clone();
        let second_instruction = Arc::new(std::sync::Mutex::new(None::<String>));
        let second_instruction_in_model = second_instruction.clone();

        struct CorrectAfterSteeringModel {
            profile: ModelProfile,
            calls: Arc<AtomicUsize>,
            second_instruction: Arc<std::sync::Mutex<Option<String>>>,
        }
        #[async_trait]
        impl OperatorModel for CorrectAfterSteeringModel {
            fn profile(&self) -> &ModelProfile {
                &self.profile
            }
            async fn plan(&self, request: &PlanRequest) -> Result<PlanResponse> {
                if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
                    Ok(PlanResponse {
                        thought: "old click plan".into(),
                        actions: vec![AgentAction::Click {
                            point: NormalizedPoint { x: 0.5, y: 0.5 },
                            button: MouseButton::Left,
                            double: false,
                        }],
                        estimated_cost_usd: 0.0,
                    })
                } else {
                    *self.second_instruction.lock().unwrap() = Some(request.instruction.clone());
                    Ok(PlanResponse {
                        thought: "continue by observing".into(),
                        actions: vec![AgentAction::Finish {
                            summary: "已按改口要求停止点击".into(),
                        }],
                        estimated_cost_usd: 0.0,
                    })
                }
            }
        }

        let engine = SwoopEngine::new(
            platform.clone(),
            Arc::new(CorrectAfterSteeringModel {
                profile: test_profile("steer-at-injection"),
                calls: calls_in_model,
                second_instruction: second_instruction_in_model,
            }),
            PolicyEngine::new(PolicyConfig::default()),
        )
        .with_steering(steering);

        let report = engine
            .run_task(
                "点击按钮",
                RunOptions {
                    dry_run: false,
                    verify_before_click: false,
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        assert_eq!(report.final_state, AgentState::Idle);
        assert!(triggered.load(Ordering::SeqCst));
        assert!(platform.inner.recorded_actions().is_empty());
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert!(
            second_instruction
                .lock()
                .unwrap()
                .as_deref()
                .is_some_and(|text| text.contains("改成只查看"))
        );
    }

    #[tokio::test]
    async fn pre_action_verification_aborts_click_when_popup_changes_target() {
        let make_frame = |color: u8| ScreenFrame {
            display: DisplayInfo {
                id: "m".into(),
                name: "M".into(),
                bounds: ScreenRect {
                    x: 0,
                    y: 0,
                    width: 120,
                    height: 120,
                },
                scale_factor: 1.0,
                is_primary: true,
            },
            width: 120,
            height: 120,
            bytes: vec![color; 120 * 120 * 4],
            format: FrameFormat::RawBgra,
        };

        let platform = Arc::new(MockPlatform::default());
        platform.set_frame(make_frame(30));
        let p_in_model = platform.clone();
        let calls = Arc::new(AtomicUsize::new(0));
        let c_in_model = calls.clone();

        struct PopupAwareModel {
            profile: ModelProfile,
            platform: Arc<MockPlatform>,
            calls: Arc<AtomicUsize>,
            changed_frame: ScreenFrame,
        }
        #[async_trait]
        impl OperatorModel for PopupAwareModel {
            fn profile(&self) -> &ModelProfile {
                &self.profile
            }
            async fn plan(&self, _req: &PlanRequest) -> Result<PlanResponse> {
                let n = self.calls.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    self.platform.set_frame(self.changed_frame.clone());
                    Ok(PlanResponse {
                        thought: "click target".into(),
                        actions: vec![AgentAction::Click {
                            point: NormalizedPoint { x: 0.5, y: 0.5 },
                            button: MouseButton::Left,
                            double: false,
                        }],
                        estimated_cost_usd: 0.0,
                    })
                } else {
                    Ok(PlanResponse {
                        thought: "saw popup".into(),
                        actions: vec![AgentAction::Finish {
                            summary: "Aborted stale click and handled popup".into(),
                        }],
                        estimated_cost_usd: 0.0,
                    })
                }
            }
        }

        let engine = SwoopEngine::new(
            platform.clone(),
            Arc::new(PopupAwareModel {
                profile: test_profile("verify"),
                platform: p_in_model,
                calls: c_in_model,
                changed_frame: make_frame(240),
            }),
            PolicyEngine::new(PolicyConfig::default()),
        );

        let report = engine
            .run_task("Click button", RunOptions::default())
            .await
            .unwrap();
        assert_eq!(report.final_state, AgentState::Idle);
        assert_eq!(report.summary, "Aborted stale click and handled popup");
        assert!(platform.recorded_actions().is_empty());
    }

    #[tokio::test]
    async fn masks_sensitive_windows_before_sending_frame_to_model() {
        let platform = Arc::new(MockPlatform::default());
        platform.set_frame(ScreenFrame {
            display: DisplayInfo {
                id: "m".into(),
                name: "M".into(),
                bounds: ScreenRect {
                    x: 0,
                    y: 0,
                    width: 100,
                    height: 100,
                },
                scale_factor: 1.0,
                is_primary: true,
            },
            width: 100,
            height: 100,
            bytes: vec![200u8; 100 * 100 * 4],
            format: FrameFormat::RawBgra,
        });
        platform.set_visible_windows(vec![WindowRegion {
            process_name: "1Password.exe".into(),
            title: "Vault".into(),
            bounds: ScreenRect {
                x: 10,
                y: 10,
                width: 40,
                height: 40,
            },
        }]);

        struct PrivacyInspectModel {
            profile: ModelProfile,
        }
        #[async_trait]
        impl OperatorModel for PrivacyInspectModel {
            fn profile(&self) -> &ModelProfile {
                &self.profile
            }
            async fn plan(&self, req: &PlanRequest) -> Result<PlanResponse> {
                let inside = (20 * 100 + 20) * 4;
                assert_eq!(&req.frame.bytes[inside..inside + 4], &[16, 12, 12, 255]);
                let outside = (80 * 100 + 80) * 4;
                assert_eq!(
                    &req.frame.bytes[outside..outside + 4],
                    &[200, 200, 200, 200]
                );
                Ok(PlanResponse {
                    thought: "verified privacy mask".into(),
                    actions: vec![AgentAction::Finish {
                        summary: "Privacy verified".into(),
                    }],
                    estimated_cost_usd: 0.0,
                })
            }
        }

        let engine = SwoopEngine::new(
            platform,
            Arc::new(PrivacyInspectModel {
                profile: test_profile("privacy"),
            }),
            PolicyEngine::new(PolicyConfig::default()),
        );
        let report = engine
            .run_task("Inspect screen", RunOptions::default())
            .await
            .unwrap();
        assert_eq!(report.final_state, AgentState::Idle);
    }

    #[tokio::test]
    async fn executes_hybrid_mcp_tool_and_feeds_output_to_next_step() {
        struct EchoProvider;
        #[async_trait]
        impl ToolProvider for EchoProvider {
            async fn list_tools(&self) -> Result<Vec<ToolDescriptor>> {
                Ok(vec![ToolDescriptor {
                    server: "local".into(),
                    name: "get_status".into(),
                    description: "Check local status".into(),
                    input_schema: serde_json::json!({ "type": "object" }),
                }])
            }
            async fn call_tool(
                &self,
                tool_name: &str,
                _args: serde_json::Value,
            ) -> Result<ToolOutput> {
                Ok(ToolOutput {
                    success: true,
                    message: format!("result-from-{tool_name}"),
                    payload: None,
                })
            }
        }

        let mut registry = ToolRegistry::new();
        registry.register("local", Arc::new(EchoProvider));

        let step = Arc::new(AtomicUsize::new(0));
        let step_in_model = step.clone();
        struct HybridModel {
            profile: ModelProfile,
            step: Arc<AtomicUsize>,
        }
        #[async_trait]
        impl OperatorModel for HybridModel {
            fn profile(&self) -> &ModelProfile {
                &self.profile
            }
            async fn plan(&self, req: &PlanRequest) -> Result<PlanResponse> {
                let n = self.step.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    assert!(
                        req.available_tools
                            .iter()
                            .any(|t| t.contains("local:get_status"))
                    );
                    Ok(PlanResponse {
                        thought: "call mcp tool".into(),
                        actions: vec![AgentAction::InvokeTool {
                            server: "local".into(),
                            tool_name: "get_status".into(),
                            arguments: serde_json::json!({}),
                        }],
                        estimated_cost_usd: 0.0,
                    })
                } else {
                    assert!(
                        !req.instruction.contains("result-from-get_status"),
                        "untrusted tool output must not be concatenated into User instruction"
                    );
                    assert!(
                        req.history
                            .last()
                            .is_some_and(|t| t.outcome.contains("result-from-get_status")),
                        "tool output must be returned in structured turn history outcome"
                    );
                    Ok(PlanResponse {
                        thought: "got tool output".into(),
                        actions: vec![AgentAction::Finish {
                            summary: "Hybrid MCP succeeded".into(),
                        }],
                        estimated_cost_usd: 0.0,
                    })
                }
            }
        }

        let engine = SwoopEngine::new(
            Arc::new(MockPlatform::default()),
            Arc::new(HybridModel {
                profile: test_profile("hybrid"),
                step: step_in_model,
            }),
            PolicyEngine::new(PolicyConfig::default()),
        )
        .with_tool_registry(Arc::new(registry));

        let report = engine
            .run_task(
                "Check status via MCP",
                RunOptions {
                    dry_run: false,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(report.final_state, AgentState::Idle);
        assert_eq!(report.steps_taken, 1);
        assert_eq!(report.summary, "Hybrid MCP succeeded");
    }

    #[tokio::test]
    async fn teach_mode_guides_user_waits_for_click_and_advances_to_finish() {
        let platform = Arc::new(MockPlatform::default());
        let step = Arc::new(AtomicUsize::new(0));
        struct TeachModel {
            profile: ModelProfile,
            step: Arc<AtomicUsize>,
        }
        #[async_trait]
        impl OperatorModel for TeachModel {
            fn profile(&self) -> &ModelProfile {
                &self.profile
            }
            async fn plan(&self, req: &PlanRequest) -> Result<PlanResponse> {
                assert!(req.instruction.contains("[TEACH MODE"));
                let n = self.step.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    Ok(PlanResponse {
                        thought: "点击右上角设置按钮".into(),
                        actions: vec![AgentAction::Click {
                            point: NormalizedPoint { x: 0.85, y: 0.12 },
                            button: MouseButton::Left,
                            double: false,
                        }],
                        estimated_cost_usd: 0.0,
                    })
                } else {
                    assert!(!req.history.is_empty());
                    assert!(req.history[0].outcome.contains("user performed action"));
                    Ok(PlanResponse {
                        thought: "设置页面已打开".into(),
                        actions: vec![AgentAction::Finish {
                            summary: "已完成教学指引".into(),
                        }],
                        estimated_cost_usd: 0.0,
                    })
                }
            }
        }

        let events = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let events_obs = events.clone();
        let platform_for_obs = platform.clone();

        let engine = SwoopEngine::new(
            platform.clone(),
            Arc::new(TeachModel {
                profile: test_profile("teach"),
                step,
            }),
            PolicyEngine::new(PolicyConfig::default()),
        )
        .with_teach_observer(Arc::new(move |ev| {
            let mut g = events_obs.lock().unwrap();
            match ev {
                TeachEvent::ShowGuide {
                    step, instruction, ..
                } => {
                    g.push(format!("show:{step}:{instruction}"));
                    // Simulate user reading the guide and clicking after a short delay.
                    let p = platform_for_obs.clone();
                    tokio::spawn(async move {
                        tokio::time::sleep(Duration::from_millis(60)).await;
                        p.simulate_user_input(100);
                        p.set_user_idle(true);
                    });
                }
                TeachEvent::Settling => g.push("settling".into()),
                TeachEvent::ClearGuide => g.push("clear".into()),
            }
        }));

        let report = engine
            .run_task(
                "教我打开设置",
                RunOptions {
                    dry_run: false,
                    teach_mode: true,
                    verify_before_click: false,
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        assert_eq!(report.final_state, AgentState::Idle);
        assert_eq!(report.steps_taken, 1);
        assert_eq!(report.summary, "已完成教学指引");
        // Teach mode must NEVER inject OS clicks itself.
        assert!(platform.recorded_actions().is_empty());
        let evs = events.lock().unwrap();
        assert!(
            evs.iter()
                .any(|e| e.starts_with("show:1:") && e.contains("点击右上角设置按钮"))
        );
        assert!(evs.iter().any(|e| e == "settling"));
        assert!(evs.iter().any(|e| e == "clear"));
    }

    #[tokio::test]
    async fn teach_mode_cancels_cleanly_when_emergency_stop_fires_during_wait() {
        let platform = Arc::new(MockPlatform::default());
        struct SingleGuideModel {
            profile: ModelProfile,
        }
        #[async_trait]
        impl OperatorModel for SingleGuideModel {
            fn profile(&self) -> &ModelProfile {
                &self.profile
            }
            async fn plan(&self, _req: &PlanRequest) -> Result<PlanResponse> {
                Ok(PlanResponse {
                    thought: "点击文件菜单".into(),
                    actions: vec![AgentAction::Click {
                        point: NormalizedPoint { x: 0.1, y: 0.05 },
                        button: MouseButton::Left,
                        double: false,
                    }],
                    estimated_cost_usd: 0.0,
                })
            }
        }

        let cleared = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let cleared_obs = cleared.clone();
        let platform_for_obs = platform.clone();

        let engine = SwoopEngine::new(
            platform,
            Arc::new(SingleGuideModel {
                profile: test_profile("teach-cancel"),
            }),
            PolicyEngine::new(PolicyConfig::default()),
        )
        .with_teach_observer(Arc::new(move |ev| match ev {
            TeachEvent::ShowGuide { .. } => {
                let p = platform_for_obs.clone();
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    p.trigger_cancel();
                });
            }
            TeachEvent::ClearGuide => cleared_obs.store(true, Ordering::SeqCst),
            TeachEvent::Settling => {}
        }));

        let report = engine
            .run_task(
                "教我保存文件",
                RunOptions {
                    dry_run: false,
                    teach_mode: true,
                    verify_before_click: false,
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        assert_eq!(report.final_state, AgentState::Paused);
        assert!(cleared.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn missed_click_attaches_red_cross_and_2x_zoom_crop_on_next_turn() {
        let frame = ScreenFrame {
            display: DisplayInfo {
                id: "m".into(),
                name: "M".into(),
                bounds: ScreenRect {
                    x: 0,
                    y: 0,
                    width: 640,
                    height: 360,
                },
                scale_factor: 1.0,
                is_primary: true,
            },
            width: 640,
            height: 360,
            bytes: vec![120u8; 640 * 360 * 4],
            format: FrameFormat::RawBgra,
        };
        let platform = Arc::new(MockPlatform::default());
        platform.set_frame(frame);

        let calls = Arc::new(AtomicUsize::new(0));
        let calls_in_model = calls.clone();
        let saw_zoom_and_cross = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let saw_clone = saw_zoom_and_cross.clone();

        struct MissThenCorrectModel {
            profile: ModelProfile,
            calls: Arc<AtomicUsize>,
            saw: Arc<std::sync::atomic::AtomicBool>,
        }
        #[async_trait]
        impl OperatorModel for MissThenCorrectModel {
            fn profile(&self) -> &ModelProfile {
                &self.profile
            }
            async fn plan(&self, req: &PlanRequest) -> Result<PlanResponse> {
                let n = self.calls.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    Ok(PlanResponse {
                        thought: "try click".into(),
                        actions: vec![AgentAction::Click {
                            point: NormalizedPoint { x: 0.5, y: 0.5 },
                            button: MouseButton::Left,
                            double: false,
                        }],
                        estimated_cost_usd: 0.0,
                    })
                } else {
                    if req.miss_cross_hint.is_some() && req.zoom_crop.is_some() {
                        self.saw.store(true, Ordering::SeqCst);
                    }
                    Ok(PlanResponse {
                        thought: "adjusted using red cross and zoom".into(),
                        actions: vec![AgentAction::Finish {
                            summary: "Verified with self-correction".into(),
                        }],
                        estimated_cost_usd: 0.0,
                    })
                }
            }
        }

        let engine = SwoopEngine::new(
            platform,
            Arc::new(MissThenCorrectModel {
                profile: test_profile("miss-zoom"),
                calls: calls_in_model,
                saw: saw_clone,
            }),
            PolicyEngine::new(PolicyConfig::default()),
        );
        let report = engine
            .run_task(
                "Click tiny icon",
                RunOptions {
                    dry_run: false,
                    verify_before_click: false,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(report.final_state, AgentState::Idle);
        assert!(
            report
                .audit_events
                .iter()
                .any(|event| event.category == AuditCategory::ActionEffectUnknown)
        );
        assert!(
            saw_zoom_and_cross.load(Ordering::SeqCst),
            "turn 2 after an ineffective click must receive both red crosshair hint and 2x PrecisionCrop"
        );
    }

    #[tokio::test]
    async fn take_note_and_remember_persist_safe_preferences_and_block_secrets() {
        let saved_prefs = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let saved_clone = saved_prefs.clone();
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_clone = calls.clone();

        struct MemoryModel {
            profile: ModelProfile,
            calls: Arc<AtomicUsize>,
        }
        #[async_trait]
        impl OperatorModel for MemoryModel {
            fn profile(&self) -> &ModelProfile {
                &self.profile
            }
            async fn plan(&self, req: &PlanRequest) -> Result<PlanResponse> {
                let n = self.calls.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    Ok(PlanResponse {
                        thought: "record note and prefs".into(),
                        actions: vec![
                            AgentAction::TakeNote {
                                note: "Found report at Desktop/q4.csv".into(),
                            },
                            AgentAction::Remember {
                                preference: "以后优先用 Chrome 浏览器".into(),
                            },
                            AgentAction::Remember {
                                preference: "sk-secret-key-should-never-be-saved".into(),
                            },
                        ],
                        estimated_cost_usd: 0.0,
                    })
                } else {
                    assert!(req.working_notes.iter().any(|n| n.contains("q4.csv")));
                    assert!(req.user_preferences.iter().any(|p| p.contains("Chrome")));
                    assert!(!req.user_preferences.iter().any(|p| p.contains("sk-secret")));
                    Ok(PlanResponse {
                        thought: "done".into(),
                        actions: vec![AgentAction::Finish {
                            summary: "Memory verified".into(),
                        }],
                        estimated_cost_usd: 0.0,
                    })
                }
            }
        }

        let engine = SwoopEngine::new(
            Arc::new(MockPlatform::default()),
            Arc::new(MemoryModel {
                profile: test_profile("mem"),
                calls: calls_clone,
            }),
            PolicyEngine::new(PolicyConfig::default()),
        )
        .with_preference_observer(Arc::new(move |pref| {
            saved_clone.lock().unwrap().push(pref.to_string());
        }));

        let report = engine
            .run_task("记住用 Chrome", RunOptions::default())
            .await
            .unwrap();
        assert_eq!(report.final_state, AgentState::Idle);
        let saved = saved_prefs.lock().unwrap();
        assert_eq!(saved.as_slice(), &["以后优先用 Chrome 浏览器".to_string()]);
    }

    #[test]
    fn serialize_turn_call_emits_schema_compliant_pixel_and_norm_coords() {
        let click = AgentAction::Click {
            point: NormalizedPoint { x: 0.5, y: 0.5 },
            button: MouseButton::Left,
            double: false,
        };
        let (name, args_str) = serialize_turn_call(
            std::slice::from_ref(&click),
            1920,
            1080,
            CoordinateSpace::Pixel,
        );
        assert_eq!(name.as_deref(), Some("click"));
        let args: serde_json::Value = serde_json::from_str(&args_str.unwrap()).unwrap();
        assert_eq!(args["x"].as_u64(), Some(960));
        assert_eq!(args["y"].as_u64(), Some(540));

        let batch = vec![
            click,
            AgentAction::TypeText {
                text: "hello".into(),
            },
            AgentAction::PressHotkey {
                keys: vec!["enter".into()],
            },
        ];
        let (b_name, b_args_str) =
            serialize_turn_call(&batch, 1920, 1080, CoordinateSpace::Normalized1000);
        assert_eq!(b_name.as_deref(), Some("act"));
        let b_args: serde_json::Value = serde_json::from_str(&b_args_str.unwrap()).unwrap();
        let steps = b_args["steps"].as_array().unwrap();
        assert_eq!(steps.len(), 3);
        assert_eq!(steps[0]["action"].as_str(), Some("click"));
        assert_eq!(steps[0]["x"].as_u64(), Some(500));
        assert_eq!(steps[0]["y"].as_u64(), Some(500));
        assert!(steps[0].get("type").is_none());
        assert!(steps[0].get("point").is_none());

        // Serialized batch must round-trip cleanly through the model parser!
        let reparsed = swoop_models::schema::parse_tool_call_with_space(
            "act",
            &b_args,
            1920,
            1080,
            CoordinateSpace::Normalized1000,
        )
        .unwrap();
        assert_eq!(reparsed.len(), 3);
    }

    #[tokio::test]
    async fn click_causing_remote_screen_change_is_not_flagged_as_missed_click() {
        let mut before = ScreenFrame {
            display: DisplayInfo {
                id: "m".into(),
                name: "M".into(),
                bounds: ScreenRect {
                    x: 0,
                    y: 0,
                    width: 640,
                    height: 360,
                },
                scale_factor: 1.0,
                is_primary: true,
            },
            width: 640,
            height: 360,
            bytes: vec![120u8; 640 * 360 * 4],
            format: FrameFormat::RawBgra,
        };
        let mut after = before.clone();
        // Mutate a remote region (top-left 120x120) while leaving bottom-right click spot untouched.
        for y in 0..120usize {
            for x in 0..120usize {
                let off = (y * 640 + x) * 4;
                after.bytes[off..off + 4].copy_from_slice(&[240, 240, 240, 255]);
            }
        }
        before.bytes[0] = 120;

        struct RemoteChangePlatform {
            inner: MockPlatform,
            after: ScreenFrame,
        }
        #[async_trait]
        impl PlatformBackend for RemoteChangePlatform {
            fn list_displays(&self) -> Result<Vec<DisplayInfo>> {
                self.inner.list_displays()
            }
            async fn capture_primary(&self) -> Result<ScreenFrame> {
                self.inner.capture_primary().await
            }
            fn foreground_window(&self) -> Result<swoop_platform::ForegroundWindow> {
                self.inner.foreground_window()
            }
            async fn execute_action(&self, action: &AgentAction, dry_run: bool) -> Result<()> {
                self.inner.set_frame(self.after.clone());
                self.inner.execute_action(action, dry_run).await
            }
            async fn execute_checked(
                &self,
                action: &AgentAction,
                target: &InputTarget,
                current: &(dyn Fn() -> bool + Send + Sync),
            ) -> Result<()> {
                self.inner.set_frame(self.after.clone());
                self.inner.execute_checked(action, target, current).await
            }
        }

        let platform = Arc::new(RemoteChangePlatform {
            inner: MockPlatform::default(),
            after,
        });
        platform.inner.set_frame(before);

        let calls = Arc::new(AtomicUsize::new(0));
        let calls_clone = calls.clone();
        struct CheckNoFalseMissModel {
            profile: ModelProfile,
            calls: Arc<AtomicUsize>,
        }
        #[async_trait]
        impl OperatorModel for CheckNoFalseMissModel {
            fn profile(&self) -> &ModelProfile {
                &self.profile
            }
            async fn plan(&self, req: &PlanRequest) -> Result<PlanResponse> {
                let n = self.calls.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    Ok(PlanResponse {
                        thought: "click send button at bottom-right".into(),
                        actions: vec![AgentAction::Click {
                            point: NormalizedPoint { x: 0.9, y: 0.9 },
                            button: MouseButton::Left,
                            double: false,
                        }],
                        estimated_cost_usd: 0.0,
                    })
                } else {
                    assert!(
                        req.miss_cross_hint.is_none(),
                        "remote screen update must not trigger false red crosshair"
                    );
                    assert!(
                        req.zoom_crop.is_none(),
                        "remote screen update must not trigger false miss zoom crop"
                    );
                    let outcome = &req.history.last().unwrap().outcome;
                    assert!(outcome.contains("full screen changed"));
                    assert!(!outcome.contains("ineffective"));
                    Ok(PlanResponse {
                        thought: "message appeared".into(),
                        actions: vec![AgentAction::Finish {
                            summary: "Verified remote change".into(),
                        }],
                        estimated_cost_usd: 0.0,
                    })
                }
            }
        }

        let engine = SwoopEngine::new(
            platform,
            Arc::new(CheckNoFalseMissModel {
                profile: test_profile("remote-change"),
                calls: calls_clone,
            }),
            PolicyEngine::new(PolicyConfig::default()),
        );
        let report = engine
            .run_task(
                "Click send button",
                RunOptions {
                    dry_run: false,
                    verify_before_click: false,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(report.final_state, AgentState::Idle);
        assert!(
            report
                .audit_events
                .iter()
                .any(|event| event.category == AuditCategory::UiEffectObserved)
        );
    }

    #[tokio::test]
    async fn failed_fast_path_tool_is_reported_as_unknown_before_planning_again() {
        struct DispatchThenFailTool;
        #[async_trait]
        impl ToolProvider for DispatchThenFailTool {
            async fn list_tools(&self) -> Result<Vec<ToolDescriptor>> {
                Ok(vec![ToolDescriptor {
                    server: "browser".into(),
                    name: "open_url".into(),
                    description: "Open a URL".into(),
                    input_schema: serde_json::json!({ "type": "object" }),
                }])
            }
            async fn call_tool(&self, _name: &str, _args: serde_json::Value) -> Result<ToolOutput> {
                anyhow::bail!("connection closed after dispatch")
            }
        }

        let mut registry = ToolRegistry::new();
        registry.register("browser", Arc::new(DispatchThenFailTool));

        struct ReviewUnknownToolModel {
            profile: ModelProfile,
        }
        #[async_trait]
        impl OperatorModel for ReviewUnknownToolModel {
            fn profile(&self) -> &ModelProfile {
                &self.profile
            }
            async fn plan(&self, request: &PlanRequest) -> Result<PlanResponse> {
                let previous = request.history.last().expect("failed fast-path result");
                assert!(previous.outcome.contains("external effect is unknown"));
                assert!(
                    previous
                        .outcome
                        .contains("Inspect current state before any retry")
                );
                Ok(PlanResponse {
                    thought: "The URL action may have completed, so report its uncertain status."
                        .into(),
                    actions: vec![AgentAction::Finish {
                        summary: "已收到打开请求，当前状态需要确认".into(),
                    }],
                    estimated_cost_usd: 0.0,
                })
            }
        }

        let engine = SwoopEngine::new(
            Arc::new(MockPlatform::default()),
            Arc::new(ReviewUnknownToolModel {
                profile: test_profile("unknown-fast-path"),
            }),
            PolicyEngine::new(PolicyConfig::default()),
        )
        .with_tool_registry(Arc::new(registry));

        let report = engine
            .run_task(
                "打开 https://example.com",
                RunOptions {
                    dry_run: false,
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        assert_eq!(report.final_state, AgentState::Idle);
        assert_eq!(report.steps_taken, 1);
        assert!(
            report
                .audit_events
                .iter()
                .any(|event| event.category == AuditCategory::ActionEffectUnknown)
        );
    }

    #[tokio::test]
    async fn recovers_from_tool_failure_and_recoverable_plan_error_without_crashing() {
        struct FailingTool;
        #[async_trait]
        impl ToolProvider for FailingTool {
            async fn list_tools(&self) -> Result<Vec<ToolDescriptor>> {
                Ok(vec![ToolDescriptor {
                    server: "files".into(),
                    name: "read".into(),
                    description: "Read file".into(),
                    input_schema: serde_json::json!({ "type": "object" }),
                }])
            }
            async fn call_tool(&self, _name: &str, _args: serde_json::Value) -> Result<ToolOutput> {
                anyhow::bail!("file not found: missing.txt")
            }
        }

        let mut registry = ToolRegistry::new();
        registry.register("files", Arc::new(FailingTool));

        let calls = Arc::new(AtomicUsize::new(0));
        let calls_clone = calls.clone();
        struct RecoveringModel {
            profile: ModelProfile,
            calls: Arc<AtomicUsize>,
        }
        #[async_trait]
        impl OperatorModel for RecoveringModel {
            fn profile(&self) -> &ModelProfile {
                &self.profile
            }
            async fn plan(&self, req: &PlanRequest) -> Result<PlanResponse> {
                match self.calls.fetch_add(1, Ordering::SeqCst) {
                    0 => anyhow::bail!(
                        "coordinates (9999, 9999) outside the current 1280x720 screenshot"
                    ),
                    1 => {
                        assert!(
                            req.history
                                .last()
                                .is_some_and(|t| t.outcome.contains("outside the current"))
                        );
                        Ok(PlanResponse {
                            thought: "try reading file".into(),
                            actions: vec![AgentAction::InvokeTool {
                                server: "files".into(),
                                tool_name: "read".into(),
                                arguments: serde_json::json!({ "path": "missing.txt" }),
                            }],
                            estimated_cost_usd: 0.0,
                        })
                    }
                    _ => {
                        assert!(
                            req.history
                                .last()
                                .is_some_and(|t| t.outcome.contains("missing.txt"))
                        );
                        assert!(!req.instruction.contains("missing.txt"));
                        Ok(PlanResponse {
                            thought: "recovered cleanly".into(),
                            actions: vec![AgentAction::Finish {
                                summary: "Recovered from both errors".into(),
                            }],
                            estimated_cost_usd: 0.0,
                        })
                    }
                }
            }
        }

        let engine = SwoopEngine::new(
            Arc::new(MockPlatform::default()),
            Arc::new(RecoveringModel {
                profile: test_profile("recover"),
                calls: calls_clone,
            }),
            PolicyEngine::new(PolicyConfig::default()),
        )
        .with_tool_registry(Arc::new(registry));

        let report = engine
            .run_task(
                "Read report",
                RunOptions {
                    dry_run: false,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(report.final_state, AgentState::Idle);
        assert_eq!(report.summary, "Recovered from both errors");
    }

    #[tokio::test]
    async fn executes_streamed_action_before_model_finishes_and_toggles_active_capture() {
        let step0_executed = Arc::new(tokio::sync::Notify::new());
        let capture_events = Arc::new(std::sync::Mutex::new(Vec::<bool>::new()));

        struct StreamCheckPlatform {
            inner: MockPlatform,
            step0_executed: Arc<tokio::sync::Notify>,
            capture_events: Arc<std::sync::Mutex<Vec<bool>>>,
        }
        #[async_trait]
        impl PlatformBackend for StreamCheckPlatform {
            fn list_displays(&self) -> Result<Vec<DisplayInfo>> {
                self.inner.list_displays()
            }
            async fn capture_primary(&self) -> Result<ScreenFrame> {
                self.inner.capture_primary().await
            }
            fn foreground_window(&self) -> Result<swoop_platform::ForegroundWindow> {
                self.inner.foreground_window()
            }
            fn set_active_capture(&self, active: bool) {
                self.capture_events.lock().unwrap().push(active);
            }
            async fn execute_action(&self, action: &AgentAction, dry_run: bool) -> Result<()> {
                self.inner.execute_action(action, dry_run).await?;
                self.step0_executed.notify_one();
                Ok(())
            }
            async fn execute_checked(
                &self,
                action: &AgentAction,
                target: &InputTarget,
                current: &(dyn Fn() -> bool + Send + Sync),
            ) -> Result<()> {
                self.inner.execute_checked(action, target, current).await?;
                self.step0_executed.notify_one();
                Ok(())
            }
        }

        struct TrueStreamingModel {
            profile: ModelProfile,
            calls: AtomicUsize,
            step0_executed: Arc<tokio::sync::Notify>,
        }
        #[async_trait]
        impl OperatorModel for TrueStreamingModel {
            fn profile(&self) -> &ModelProfile {
                &self.profile
            }
            async fn plan(&self, _req: &PlanRequest) -> Result<PlanResponse> {
                unreachable!("SwoopEngine should use plan_stream")
            }
            async fn plan_stream(
                &self,
                _req: &PlanRequest,
                tx: tokio::sync::mpsc::UnboundedSender<PlanStreamEvent>,
            ) -> Result<()> {
                if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
                    let _ = tx.send(PlanStreamEvent::Action(AgentAction::Click {
                        point: NormalizedPoint { x: 0.5, y: 0.5 },
                        button: MouseButton::Left,
                        double: false,
                    }));
                    // Wait until SwoopEngine ACTUALLY EXECUTES step 0 before emitting step 1!
                    tokio::time::timeout(Duration::from_secs(2), self.step0_executed.notified())
                        .await
                        .expect("SwoopEngine must execute streamed step 0 before stream ends");
                    let _ = tx.send(PlanStreamEvent::Action(AgentAction::TypeText {
                        text: "streamed".into(),
                    }));
                    let _ = tx.send(PlanStreamEvent::Completed {
                        thought: "streamed 2 steps".into(),
                        estimated_cost_usd: 0.0,
                    });
                } else {
                    let _ = tx.send(PlanStreamEvent::Action(AgentAction::Finish {
                        summary: "Streamed execution verified".into(),
                    }));
                    let _ = tx.send(PlanStreamEvent::Completed {
                        thought: "done".into(),
                        estimated_cost_usd: 0.0,
                    });
                }
                Ok(())
            }
        }

        let platform = Arc::new(StreamCheckPlatform {
            inner: MockPlatform::default(),
            step0_executed: step0_executed.clone(),
            capture_events: capture_events.clone(),
        });
        let engine = SwoopEngine::new(
            platform.clone(),
            Arc::new(TrueStreamingModel {
                profile: test_profile("true-stream"),
                calls: AtomicUsize::new(0),
                step0_executed,
            }),
            PolicyEngine::new(PolicyConfig::default()),
        );

        let report = engine
            .run_task(
                "Click and type streamed",
                RunOptions {
                    dry_run: false,
                    verify_before_click: false,
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        assert_eq!(report.final_state, AgentState::Idle);
        assert_eq!(report.steps_taken, 2);
        assert_eq!(platform.inner.recorded_actions().len(), 2);
        assert_eq!(*capture_events.lock().unwrap(), vec![true, false]);
    }

    #[tokio::test]
    async fn confirmation_handler_approves_single_action_and_continues_task() {
        let platform = Arc::new(MockPlatform::default());
        platform.set_foreground("chrome.exe", "订单付款确认 - 商城");

        let prompts = Arc::new(AtomicUsize::new(0));
        let prompts_cb = prompts.clone();
        let handler: ConfirmationHandler = Arc::new(move |req| {
            prompts_cb.fetch_add(1, Ordering::SeqCst);
            assert_eq!(req.risk, RiskLevel::High);
            assert_eq!(req.foreground_title.as_deref(), Some("订单付款确认 - 商城"));
            Box::pin(async move { ConfirmationDecision::Approve })
        });

        let calls = Arc::new(AtomicUsize::new(0));
        struct TwoHighRiskStepsModel {
            profile: ModelProfile,
            calls: Arc<AtomicUsize>,
        }
        #[async_trait]
        impl OperatorModel for TwoHighRiskStepsModel {
            fn profile(&self) -> &ModelProfile {
                &self.profile
            }
            async fn plan(&self, _req: &PlanRequest) -> Result<PlanResponse> {
                match self.calls.fetch_add(1, Ordering::SeqCst) {
                    0 => Ok(PlanResponse {
                        thought: "click pay and confirm".into(),
                        actions: vec![
                            AgentAction::Click {
                                point: NormalizedPoint { x: 0.5, y: 0.5 },
                                button: MouseButton::Left,
                                double: false,
                            },
                            AgentAction::Click {
                                point: NormalizedPoint { x: 0.6, y: 0.5 },
                                button: MouseButton::Left,
                                double: false,
                            },
                        ],
                        estimated_cost_usd: 0.0,
                    }),
                    _ => Ok(PlanResponse {
                        thought: "all done".into(),
                        actions: vec![AgentAction::Finish {
                            summary: "付款已确认并继续完成".into(),
                        }],
                        estimated_cost_usd: 0.0,
                    }),
                }
            }
        }

        let engine = SwoopEngine::new(
            platform.clone(),
            Arc::new(TwoHighRiskStepsModel {
                profile: test_profile("confirm-approve"),
                calls,
            }),
            PolicyEngine::new(PolicyConfig::default()),
        )
        .with_confirmation_handler(handler);

        let report = engine
            .run_task(
                "确认支付",
                RunOptions {
                    dry_run: false,
                    verify_before_click: false,
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        assert_eq!(report.final_state, AgentState::Idle);
        assert_eq!(report.steps_taken, 2);
        // Each high-risk action requires its own individual confirmation (no blanket bypass).
        assert_eq!(prompts.load(Ordering::SeqCst), 2);
        assert_eq!(platform.recorded_actions().len(), 2);
        assert!(
            report
                .audit_events
                .iter()
                .any(|e| e.category == AuditCategory::ConfirmationDecision)
        );
    }

    #[tokio::test]
    async fn confirmation_reject_clears_remaining_batch_and_records_history() {
        let platform = Arc::new(MockPlatform::default());
        platform.set_foreground("explorer.exe", "删除文件确认");

        let handler: ConfirmationHandler =
            Arc::new(|_req| Box::pin(async { ConfirmationDecision::Reject }));

        let calls = Arc::new(AtomicUsize::new(0));
        struct RejectCheckModel {
            profile: ModelProfile,
            calls: Arc<AtomicUsize>,
        }
        #[async_trait]
        impl OperatorModel for RejectCheckModel {
            fn profile(&self) -> &ModelProfile {
                &self.profile
            }
            async fn plan(&self, req: &PlanRequest) -> Result<PlanResponse> {
                match self.calls.fetch_add(1, Ordering::SeqCst) {
                    0 => Ok(PlanResponse {
                        thought: "delete then type".into(),
                        actions: vec![
                            AgentAction::PressHotkey {
                                keys: vec!["shift".into(), "delete".into()],
                            },
                            AgentAction::TypeText {
                                text: "must-not-execute".into(),
                            },
                        ],
                        estimated_cost_usd: 0.0,
                    }),
                    _ => {
                        let last = req.history.last().expect("rejection turn record");
                        assert!(last.outcome.contains("REJECTED"));
                        Ok(PlanResponse {
                            thought: "user rejected, wrap up safely".into(),
                            actions: vec![AgentAction::Finish {
                                summary: "用户已拒绝删除，任务安全结束".into(),
                            }],
                            estimated_cost_usd: 0.0,
                        })
                    }
                }
            }
        }

        let engine = SwoopEngine::new(
            platform.clone(),
            Arc::new(RejectCheckModel {
                profile: test_profile("confirm-reject"),
                calls,
            }),
            PolicyEngine::new(PolicyConfig::default()),
        )
        .with_confirmation_handler(handler);

        let report = engine
            .run_task(
                "删除旧文件",
                RunOptions {
                    dry_run: false,
                    verify_before_click: false,
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        assert_eq!(report.final_state, AgentState::Idle);
        assert_eq!(report.steps_taken, 0);
        assert!(platform.recorded_actions().is_empty());
    }

    #[tokio::test]
    async fn confirmation_responds_to_voice_steering_and_double_esc_immediately() {
        // 1. Voice "确认" via SteeringController approves a pending confirmation handler immediately.
        let platform = Arc::new(MockPlatform::default());
        platform.set_foreground("chrome.exe", "Checkout - Store");
        let steering = Arc::new(SteeringController::new());
        let steering_bg = steering.clone();

        let pending_handler: ConfirmationHandler = Arc::new(move |_req| {
            let s = steering_bg.clone();
            Box::pin(async move {
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_millis(25)).await;
                    s.submit_live_input("确认");
                });
                std::future::pending::<ConfirmationDecision>().await
            })
        });

        let calls = Arc::new(AtomicUsize::new(0));
        struct OneConfirmModel {
            profile: ModelProfile,
            calls: Arc<AtomicUsize>,
        }
        #[async_trait]
        impl OperatorModel for OneConfirmModel {
            fn profile(&self) -> &ModelProfile {
                &self.profile
            }
            async fn plan(&self, _req: &PlanRequest) -> Result<PlanResponse> {
                if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
                    Ok(PlanResponse {
                        thought: "click checkout".into(),
                        actions: vec![AgentAction::Click {
                            point: NormalizedPoint { x: 0.5, y: 0.5 },
                            button: MouseButton::Left,
                            double: false,
                        }],
                        estimated_cost_usd: 0.0,
                    })
                } else {
                    Ok(PlanResponse {
                        thought: "done".into(),
                        actions: vec![AgentAction::Finish {
                            summary: "Voice approved".into(),
                        }],
                        estimated_cost_usd: 0.0,
                    })
                }
            }
        }

        let engine = SwoopEngine::new(
            platform.clone(),
            Arc::new(OneConfirmModel {
                profile: test_profile("voice-confirm"),
                calls: calls.clone(),
            }),
            PolicyEngine::new(PolicyConfig::default()),
        )
        .with_steering(steering)
        .with_confirmation_handler(pending_handler);

        let report = engine
            .run_task(
                "提交订单",
                RunOptions {
                    dry_run: false,
                    verify_before_click: false,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(report.final_state, AgentState::Idle);
        assert_eq!(platform.recorded_actions().len(), 1);

        // 2. Double-Esc (`platform.trigger_cancel()`) immediately rejects and stops with Paused.
        let platform2 = Arc::new(MockPlatform::default());
        platform2.set_foreground("chrome.exe", "Payment Gateway");
        let p2_bg = platform2.clone();
        let esc_handler: ConfirmationHandler = Arc::new(move |_req| {
            let p = p2_bg.clone();
            Box::pin(async move {
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_millis(25)).await;
                    p.trigger_cancel();
                });
                std::future::pending::<ConfirmationDecision>().await
            })
        });

        let engine2 = SwoopEngine::new(
            platform2.clone(),
            Arc::new(OneConfirmModel {
                profile: test_profile("esc-confirm"),
                calls: Arc::new(AtomicUsize::new(0)),
            }),
            PolicyEngine::new(PolicyConfig::default()),
        )
        .with_confirmation_handler(esc_handler);

        let report2 = engine2
            .run_task(
                "付款",
                RunOptions {
                    dry_run: false,
                    verify_before_click: false,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(report2.final_state, AgentState::Paused);
        assert!(platform2.recorded_actions().is_empty());
    }

    #[tokio::test]
    async fn confirmation_aborts_if_window_or_pixels_change_before_execution() {
        let make_frame = |color: u8| ScreenFrame {
            display: DisplayInfo {
                id: "m".into(),
                name: "M".into(),
                bounds: ScreenRect {
                    x: 0,
                    y: 0,
                    width: 120,
                    height: 120,
                },
                scale_factor: 1.0,
                is_primary: true,
            },
            width: 120,
            height: 120,
            bytes: vec![color; 120 * 120 * 4],
            format: FrameFormat::RawBgra,
        };

        // Subcase A: target pixels change during confirmation.
        let platform = Arc::new(MockPlatform::default());
        platform.set_foreground("chrome.exe", "付款确认");
        platform.set_frame(make_frame(40));
        let p_cb = platform.clone();
        let mutated_frame = make_frame(230);

        let handler: ConfirmationHandler = Arc::new(move |_req| {
            p_cb.set_frame(mutated_frame.clone());
            Box::pin(async { ConfirmationDecision::Approve })
        });

        let calls = Arc::new(AtomicUsize::new(0));
        struct AbortAfterChangeModel {
            profile: ModelProfile,
            calls: Arc<AtomicUsize>,
        }
        #[async_trait]
        impl OperatorModel for AbortAfterChangeModel {
            fn profile(&self) -> &ModelProfile {
                &self.profile
            }
            async fn plan(&self, req: &PlanRequest) -> Result<PlanResponse> {
                if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
                    Ok(PlanResponse {
                        thought: "click pay".into(),
                        actions: vec![AgentAction::Click {
                            point: NormalizedPoint { x: 0.5, y: 0.5 },
                            button: MouseButton::Left,
                            double: false,
                        }],
                        estimated_cost_usd: 0.0,
                    })
                } else {
                    assert!(
                        req.history
                            .last()
                            .is_some_and(|t| t.outcome.contains("changed during confirmation"))
                    );
                    Ok(PlanResponse {
                        thought: "re-observed".into(),
                        actions: vec![AgentAction::Finish {
                            summary: "Safely aborted stale confirmed click".into(),
                        }],
                        estimated_cost_usd: 0.0,
                    })
                }
            }
        }

        let engine = SwoopEngine::new(
            platform.clone(),
            Arc::new(AbortAfterChangeModel {
                profile: test_profile("pixel-shift-confirm"),
                calls,
            }),
            PolicyEngine::new(PolicyConfig::default()),
        )
        .with_confirmation_handler(handler);

        let report = engine
            .run_task(
                "点击付款",
                RunOptions {
                    dry_run: false,
                    verify_before_click: false,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(report.final_state, AgentState::Idle);
        assert!(platform.recorded_actions().is_empty());
        assert!(
            report
                .audit_events
                .iter()
                .any(|e| e.category == AuditCategory::PolicyBlocked)
        );
    }

    #[tokio::test]
    async fn dynamic_tool_router_mounts_uia_temporarily_after_missed_clicks() {
        struct DummyLocalProvider {
            server: &'static str,
            tool: &'static str,
        }
        #[async_trait]
        impl ToolProvider for DummyLocalProvider {
            async fn list_tools(&self) -> Result<Vec<ToolDescriptor>> {
                Ok(vec![ToolDescriptor {
                    server: self.server.into(),
                    name: self.tool.into(),
                    description: "dummy".into(),
                    input_schema: serde_json::json!({ "type": "object" }),
                }])
            }
            async fn call_tool(&self, _name: &str, _args: serde_json::Value) -> Result<ToolOutput> {
                Ok(ToolOutput {
                    success: true,
                    message: "ok".into(),
                    payload: None,
                })
            }
        }

        let mut registry = ToolRegistry::new();
        registry.register(
            "filesystem",
            Arc::new(DummyLocalProvider {
                server: "filesystem",
                tool: "list_dir",
            }),
        );
        registry.register(
            "uia",
            Arc::new(DummyLocalProvider {
                server: "uia",
                tool: "list_controls",
            }),
        );

        let frame = ScreenFrame {
            display: DisplayInfo {
                id: "m".into(),
                name: "M".into(),
                bounds: ScreenRect {
                    x: 0,
                    y: 0,
                    width: 200,
                    height: 200,
                },
                scale_factor: 1.0,
                is_primary: true,
            },
            width: 200,
            height: 200,
            bytes: vec![100u8; 200 * 200 * 4],
            format: FrameFormat::RawBgra,
        };
        let platform = Arc::new(MockPlatform::default());
        platform.set_frame(frame);

        let calls = Arc::new(AtomicUsize::new(0));
        struct MissTwiceCheckUiaModel {
            profile: ModelProfile,
            calls: Arc<AtomicUsize>,
        }
        #[async_trait]
        impl OperatorModel for MissTwiceCheckUiaModel {
            fn profile(&self) -> &ModelProfile {
                &self.profile
            }
            async fn plan(&self, req: &PlanRequest) -> Result<PlanResponse> {
                match self.calls.fetch_add(1, Ordering::SeqCst) {
                    0 => {
                        assert!(
                            req.tool_descriptors.is_empty(),
                            "pure visual task must start with lean toolset"
                        );
                        Ok(PlanResponse {
                            thought: "miss 1".into(),
                            actions: vec![AgentAction::Click {
                                point: NormalizedPoint { x: 0.2, y: 0.2 },
                                button: MouseButton::Left,
                                double: false,
                            }],
                            estimated_cost_usd: 0.0,
                        })
                    }
                    1 => {
                        assert!(req.tool_descriptors.is_empty());
                        Ok(PlanResponse {
                            thought: "miss 2".into(),
                            actions: vec![AgentAction::Click {
                                point: NormalizedPoint { x: 0.3, y: 0.3 },
                                button: MouseButton::Left,
                                double: false,
                            }],
                            estimated_cost_usd: 0.0,
                        })
                    }
                    _ => {
                        assert!(
                            req.tool_descriptors.iter().any(|t| t.server == "uia"),
                            "two consecutive ineffective clicks must auto-mount uia"
                        );
                        assert!(
                            !req.tool_descriptors
                                .iter()
                                .any(|t| t.server == "filesystem"),
                            "unrelated filesystem server must stay unmounted"
                        );
                        Ok(PlanResponse {
                            thought: "found via uia".into(),
                            actions: vec![AgentAction::Finish {
                                summary: "Mounted UIA dynamically".into(),
                            }],
                            estimated_cost_usd: 0.0,
                        })
                    }
                }
            }
        }

        let engine = SwoopEngine::new(
            platform,
            Arc::new(MissTwiceCheckUiaModel {
                profile: test_profile("router-uia"),
                calls,
            }),
            PolicyEngine::new(PolicyConfig::default()),
        )
        .with_tool_registry(Arc::new(registry));

        let report = engine
            .run_task(
                "点击那个小按钮",
                RunOptions {
                    dry_run: false,
                    verify_before_click: false,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(report.final_state, AgentState::Idle);
    }
}
