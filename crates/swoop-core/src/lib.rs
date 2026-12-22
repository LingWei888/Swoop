//! Core Agent state machine, deterministic execution loop, mid-turn steering,
//! pre-action visual verification, pre-upload privacy masking, hybrid MCP tool execution,
//! auto-resume after user takeover, and policy guard.

use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use std::time::{Duration, Instant};
use swoop_models::{OperatorModel, PlanRequest, TurnRecord};
use swoop_platform::PlatformBackend;
use swoop_policy::{ActionContext, PolicyDecision, PolicyEngine};
use swoop_telemetry::{AuditCategory, AuditEvent, JsonlAuditWriter};
use swoop_tools::{AgentAction, ToolRegistry};
use swoop_vision::{
    ImageBudget, PatchSnapshot, PrivacyMaskConfig, VerificationOutcome, apply_privacy_masks,
    frame_diff_ratio,
};
use swoop_voice::SteeringController;
use tracing::{info, warn};
use uuid::Uuid;

const REPEATED_ACTION_LIMIT: u32 = 3;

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

/// Core Swoop orchestration engine wiring together platform, model, hybrid MCP tools,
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

    fn finalize_report(
        &self,
        session_id: Uuid,
        final_state: AgentState,
        summary: String,
        steps_taken: u32,
        total_cost_usd: f64,
        audit_events: Vec<AuditEvent>,
    ) -> TaskReport {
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

    /// Run a user instruction through the Plan -> Mask -> Policy -> Verify -> Execute loop,
    /// supporting hybrid GUI + MCP tools, mid-turn steering, pre-action visual checks, and takeover.
    pub async fn run_task(&self, instruction: &str, options: RunOptions) -> Result<TaskReport> {
        let session_id = Uuid::new_v4();
        self.platform.reset_cancel();
        self.steering.reset();
        let mut last_seen_user_input = self.platform.last_user_input_ms();
        let mut live_instruction = instruction.to_string();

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
        let mut last_action: Option<AgentAction> = None;
        let mut repeat_count: u32 = 0;
        let mut history: Vec<TurnRecord> = Vec::new();
        let mut next_high_res = false;
        let mut unchanged_streak: u32 = 0;
        let is_admin = self.platform.is_elevated();

        'outer: loop {
            if self.platform.is_cancelled() || self.steering.is_stop_requested() {
                let summary = "Stopped immediately by user emergency stop".to_string();
                warn!(%session_id, "task aborted by stop signal");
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

            if let Some(update) = self.steering.take_pending_steering() {
                info!(%session_id, steering = %update, "applying mid-turn steering update");
                live_instruction = format!("{live_instruction}\nUser mid-turn update: {update}");
            }

            let current_user_input = self.platform.last_user_input_ms();
            if !options.dry_run && step_index > 0 && current_user_input > last_seen_user_input {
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
                        if self.platform.is_cancelled()
                            || self.steering.is_stop_requested()
                            || wait_start.elapsed() > Duration::from_secs(15)
                        {
                            return Ok(self.finalize_report(
                                session_id,
                                AgentState::UserTakeover,
                                msg,
                                step_index,
                                total_cost_usd,
                                audit_events,
                            ));
                        }
                        tokio::time::sleep(Duration::from_millis(60)).await;
                    }
                    last_seen_user_input = self.platform.last_user_input_ms();
                    info!(%session_id, "user idle; auto-resuming with fresh screen observation");
                } else {
                    return Ok(self.finalize_report(
                        session_id,
                        AgentState::UserTakeover,
                        msg,
                        step_index,
                        total_cost_usd,
                        audit_events,
                    ));
                }
            }

            let fg = self.platform.foreground_window()?;
            let ctx = ActionContext {
                foreground_process: fg.process_name.clone(),
                foreground_title: fg.title.clone(),
                step_index,
                session_cost_usd: total_cost_usd,
            };

            if let Err(limit_err) = self.policy.check_limits(&ctx) {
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

            let plan_revision = self.steering.revision();
            self.notify(AgentState::Planning, &live_instruction);
            let raw_frame = self.platform.capture_primary().await?;
            if step_index == 0 {
                // Baseline user input after prompt submission so Enter/Send release does not trigger false takeover.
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

            let plan = self
                .model
                .plan(&PlanRequest {
                    instruction: live_instruction.clone(),
                    step_index,
                    frame: model_frame,
                    foreground_process: fg.process_name.clone(),
                    foreground_title: fg.title.clone(),
                    foreground_elevated: fg.is_elevated,
                    is_admin,
                    high_res: use_high_res,
                    history: history.clone(),
                })
                .await?;

            total_cost_usd += plan.estimated_cost_usd;

            let mut turn_executed: Vec<String> = Vec::new();
            let mut turn_had_gui_action = false;
            let mut turn_dry_run = options.dry_run || options.teach_mode;

            for mut action in plan.actions {
                if self.platform.is_cancelled() || self.steering.is_stop_requested() {
                    let summary = "Stopped immediately by user emergency stop".to_string();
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

                if self.steering.revision() != plan_revision {
                    info!(%session_id, "mid-turn steering invalidated remaining queued steps; re-planning");
                    continue 'outer;
                }

                if matches!(action, AgentAction::LookCloser) {
                    next_high_res = true;
                    turn_executed.push("LookCloser".into());
                    history.push(TurnRecord {
                        thought: plan.thought.clone(),
                        actions_summary: "LookCloser".into(),
                        outcome: "Providing a sharper high-resolution screenshot next.".into(),
                        image_data_url: None,
                    });
                    if history.len() > 8 {
                        history.remove(0);
                    }
                    continue 'outer;
                }

                if let AgentAction::Finish { summary } = action {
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

                if last_action.as_ref() == Some(&action) {
                    repeat_count += 1;
                    if repeat_count >= REPEATED_ACTION_LIMIT {
                        let summary = format!(
                            "Loop detected: repeated identical action {REPEATED_ACTION_LIMIT} times"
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
                } else {
                    last_action = Some(action.clone());
                    repeat_count = 1;
                }

                if let AgentAction::Click { ref mut point, .. } = action {
                    if options.verify_before_click
                        && let Some(patch) = PatchSnapshot::capture(&raw_frame, *point, 24)
                    {
                        let fresh = self.platform.capture_primary().await?;
                        if let VerificationOutcome::Changed { similarity } =
                            patch.verify_against(&fresh, 0.80)
                        {
                            info!(
                                %session_id,
                                similarity,
                                "pre-action visual verification detected screen change; re-planning"
                            );
                            continue 'outer;
                        }
                    }
                    if options.enable_uia_snap
                        && let Some(snapped) = self.platform.snap_control_at(*point)
                    {
                        *point = snapped;
                    }
                }

                match self.policy.evaluate(&action, &ctx) {
                    PolicyDecision::Allow => {
                        self.notify(AgentState::Acting, &live_instruction);
                        self.notify_action(&action);
                        let effective_dry_run = options.dry_run || options.teach_mode;

                        if let AgentAction::InvokeTool {
                            ref server,
                            ref tool_name,
                            ref arguments,
                        } = action
                        {
                            let output_summary = if effective_dry_run {
                                format!("Dry-run MCP tool {server}:{tool_name}")
                            } else {
                                let out = self
                                    .tools
                                    .invoke(server, tool_name, arguments.clone())
                                    .await?;
                                format!(
                                    "Tool {server}:{tool_name} (success={}): {}",
                                    out.success, out.message
                                )
                            };
                            live_instruction =
                                format!("{live_instruction}\nTool result: {output_summary}");
                            turn_executed.push(output_summary.clone());
                            step_index += 1;
                            audit_events.push(AuditEvent::new(
                                session_id,
                                AuditCategory::ActionExecuted,
                                output_summary,
                            ));
                        } else {
                            self.platform
                                .execute_action(&action, effective_dry_run)
                                .await?;
                            turn_dry_run = effective_dry_run;
                            turn_had_gui_action = true;
                            if !effective_dry_run {
                                // Brief inter-step rhythm for multi-step `act` batches.
                                let step_gap_ms = match &action {
                                    AgentAction::Click { .. }
                                    | AgentAction::Drag { .. }
                                    | AgentAction::Scroll { .. }
                                    | AgentAction::PressHotkey { .. } => 90,
                                    AgentAction::TypeText { .. } => 70,
                                    AgentAction::OpenApp { .. } => 250,
                                    _ => 0,
                                };
                                if step_gap_ms > 0 {
                                    tokio::time::sleep(Duration::from_millis(step_gap_ms)).await;
                                }
                            }
                            turn_executed.push(format!("{action:?}"));
                            step_index += 1;
                            audit_events.push(AuditEvent::new(
                                session_id,
                                AuditCategory::ActionExecuted,
                                format!("Executed {:?} (dry_run={})", action, effective_dry_run),
                            ));
                        }
                    }
                    PolicyDecision::RequireConfirmation { risk, reason } => {
                        audit_events.push(AuditEvent::new(
                            session_id,
                            AuditCategory::ConfirmationRequested,
                            format!("Confirmation required ({risk:?}): {reason}"),
                        ));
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
                }
            }

            // Dynamic screen settle + honest screen-diff feedback into multi-turn conversation history.
            if !turn_executed.is_empty() {
                let outcome = if turn_had_gui_action && !turn_dry_run {
                    let mut best_diff = 0.0_f32;
                    let mut prev_probe = raw_frame.clone();
                    for attempt in 0..4 {
                        tokio::time::sleep(Duration::from_millis(85)).await;
                        if let Ok(after) = self.platform.capture_primary().await {
                            let d_from_start = frame_diff_ratio(&raw_frame, &after);
                            let d_step = frame_diff_ratio(&prev_probe, &after);
                            best_diff = best_diff.max(d_from_start);
                            prev_probe = after;
                            // Once screen visibly changed AND stabilized, stop waiting immediately!
                            if attempt >= 1 && best_diff >= 0.006 && d_step < 0.004 {
                                break;
                            }
                        }
                    }
                    if best_diff >= 0.004 {
                        unchanged_streak = 0;
                        format!(
                            "done ({} step(s)); screen visibly changed ({:.1}% diff).",
                            turn_executed.len(),
                            best_diff * 100.0
                        )
                    } else {
                        unchanged_streak += 1;
                        format!(
                            "done ({} step(s)), WARNING: screen UNCHANGED (ineffective attempt #{unchanged_streak}). Do NOT repeat the exact same click — adjust target, use open_app, try a hotkey, or call look_closer.",
                            turn_executed.len()
                        )
                    }
                } else {
                    format!(
                        "done ({} step(s){})",
                        turn_executed.len(),
                        if turn_dry_run { ", dry_run=true" } else { "" }
                    )
                };

                history.push(TurnRecord {
                    thought: plan.thought.clone(),
                    actions_summary: turn_executed.join(" -> "),
                    outcome,
                    image_data_url: turn_thumb,
                });
                if history.len() > 8 {
                    history.remove(0);
                }
            }
        }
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
                    actions: vec![AgentAction::Wait { millis: 1 }],
                    estimated_cost_usd: 0.0,
                })
            }
        }

        let engine = SwoopEngine::new(
            platform,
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
                // Inside masked 1Password rect (20, 20) must be blacked out before upload!
                let inside = (20 * 100 + 20) * 4;
                assert_eq!(&req.frame.bytes[inside..inside + 4], &[16, 12, 12, 255]);
                // Outside (80, 80) remains visible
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
                Ok(Vec::new())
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
                    assert!(req.instruction.contains("result-from-get_status"));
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
}
