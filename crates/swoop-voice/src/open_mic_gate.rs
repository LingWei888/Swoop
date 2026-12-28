//! Continuous-listening bystander filter gate (`OpenMicGate`).
//!
//! Combines local VAD silence segmentation (`LocalVad`), a rolling recent-N dialogue window
//! distinguishing user utterances from assistant replies, and an async [`AddressedJudge`] trait
//! (with both a zero-latency local rule implementation and pluggable external small-model
//! support):
//! - **Idle mode**: filters bystander chatter and self-talk using `AddressedJudge`.
//! - **TaskRunning & post-task Standby window**: bypasses bystander filtering and routes speech
//!   directly into [`SteeringController`].

use crate::phrases::parse_confirmation;
use crate::steering::{SteeringController, SteeringEvent};
use crate::vad::{LocalVad, SpeechSegment, VadConfig};
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tracing::warn;

/// Default number of recent conversation turns kept in the rolling context window.
pub const DEFAULT_MAX_CONTEXT_TURNS: usize = 8;
/// Default post-task standby pass-through window (15 seconds).
pub const DEFAULT_STANDBY_DURATION: Duration = Duration::from_secs(15);
/// Default timeout for an injected external small-model judge inside [`HybridAddressedJudge`].
pub const DEFAULT_EXTERNAL_JUDGE_TIMEOUT: Duration = Duration::from_millis(1500);

/// Speaker role tracked in the rolling dialogue context window.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SpeakerRole {
    User,
    Assistant,
}

/// One dialogue turn retained in [`OpenMicGate`]'s rolling context window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConversationTurn {
    pub role: SpeakerRole,
    pub text: String,
    pub recorded_at: Instant,
}

impl ConversationTurn {
    pub fn user(text: impl Into<String>) -> Self {
        Self {
            role: SpeakerRole::User,
            text: text.into(),
            recorded_at: Instant::now(),
        }
    }

    pub fn assistant(text: impl Into<String>) -> Self {
        Self {
            role: SpeakerRole::Assistant,
            text: text.into(),
            recorded_at: Instant::now(),
        }
    }
}

/// Active routing mode of [`OpenMicGate`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GateMode {
    /// No active task and standby window expired: run [`AddressedJudge`] to filter bystanders.
    Idle,
    /// Task actively executing: bypass bystander filtering and pass straight to [`SteeringController`].
    TaskRunning,
    /// Post-task follow-up window until `until`: bypass bystander filtering and pass straight to [`SteeringController`].
    Standby { until: Instant },
}

/// Context passed to [`AddressedJudge`] when deciding whether an idle utterance is directed at
/// the assistant.
#[derive(Debug, Clone)]
pub struct AddressedJudgeInput {
    pub utterance: String,
    pub recent_turns: Vec<ConversationTurn>,
    pub wake_words: Vec<String>,
}

/// Decision returned by [`AddressedJudge`].
#[derive(Debug, Clone, PartialEq)]
pub struct AddressedDecision {
    pub addressed: bool,
    pub confidence: f32,
    pub reason: String,
}

impl AddressedDecision {
    pub fn addressed(confidence: f32, reason: impl Into<String>) -> Self {
        Self {
            addressed: true,
            confidence: confidence.clamp(0.0, 1.0),
            reason: reason.into(),
        }
    }

    pub fn ignored(confidence: f32, reason: impl Into<String>) -> Self {
        Self {
            addressed: false,
            confidence: confidence.clamp(0.0, 1.0),
            reason: reason.into(),
        }
    }
}

/// Boxed async future returned by [`AddressedJudge::judge`] for object safety (`Arc<dyn AddressedJudge>`).
pub type JudgeFuture<'a> = Pin<Box<dyn Future<Output = Result<AddressedDecision>> + Send + 'a>>;

/// Async classifier deciding whether an idle spoken utterance is addressed to the assistant
/// rather than bystander conversation or self-talk.
pub trait AddressedJudge: Send + Sync {
    fn judge<'a>(&'a self, input: &'a AddressedJudgeInput) -> JudgeFuture<'a>;
}

/// Pure-local, zero-latency heuristic [`AddressedJudge`] used by default when no external small
/// model is configured (and as a fallback if an external model fails or times out).
#[derive(Debug, Clone, Default)]
pub struct LocalRuleAddressedJudge;

impl LocalRuleAddressedJudge {
    pub fn new() -> Self {
        Self
    }

    /// Synchronous rule evaluation for direct use or pre-filtering.
    pub fn evaluate(&self, input: &AddressedJudgeInput) -> AddressedDecision {
        let trimmed = input.utterance.trim();
        if trimmed.is_empty() {
            return AddressedDecision::ignored(1.0, "empty_utterance");
        }

        let lower = trimmed.to_lowercase();
        let stripped = lower.trim_matches(|c: char| !c.is_alphanumeric()).trim();

        // 1. Filter out meaningless filler sounds or single-syllable interjections.
        if stripped.is_empty() || is_filler_noise(stripped) {
            return AddressedDecision::ignored(0.95, "filler_or_noise");
        }

        // 2. Explicit wake word always counts as addressed.
        if input
            .wake_words
            .iter()
            .filter(|w| !w.trim().is_empty())
            .any(|w| contains_phrase(&lower, &w.trim().to_lowercase()))
        {
            return AddressedDecision::addressed(0.98, "wake_word");
        }

        // 3. Explicit bystander chatter or self-talk cues (when no wake word was used).
        if is_bystander_chatter(&lower) {
            return AddressedDecision::ignored(0.92, "bystander_chatter");
        }
        if is_self_talk(&lower) {
            return AddressedDecision::ignored(0.90, "self_talk");
        }

        // 4. Direct assistant/desktop command cues.
        if is_direct_command(&lower) {
            return AddressedDecision::addressed(0.86, "direct_command");
        }

        // 5. Contextual follow-up when the assistant just asked a question.
        if let Some(last_turn) = input.recent_turns.last()
            && last_turn.role == SpeakerRole::Assistant
            && assistant_asked_question(&last_turn.text)
            && is_plausible_followup(&lower)
        {
            return AddressedDecision::addressed(0.84, "assistant_followup");
        }

        // 6. Default conservative rejection in idle mode to prevent false activations from background speech.
        AddressedDecision::ignored(0.75, "unaddressed_idle_speech")
    }
}

impl AddressedJudge for LocalRuleAddressedJudge {
    fn judge<'a>(&'a self, input: &'a AddressedJudgeInput) -> JudgeFuture<'a> {
        let decision = self.evaluate(input);
        Box::pin(async move { Ok(decision) })
    }
}

/// Convenience adapter allowing closures or async callbacks to implement [`AddressedJudge`].
pub struct FnAddressedJudge<F> {
    func: F,
}

impl<F> FnAddressedJudge<F>
where
    F: Fn(&AddressedJudgeInput) -> JudgeFuture<'_> + Send + Sync,
{
    pub fn new(func: F) -> Self {
        Self { func }
    }
}

impl<F> AddressedJudge for FnAddressedJudge<F>
where
    F: Fn(&AddressedJudgeInput) -> JudgeFuture<'_> + Send + Sync,
{
    fn judge<'a>(&'a self, input: &'a AddressedJudgeInput) -> JudgeFuture<'a> {
        (self.func)(input)
    }
}

/// Two-stage judge: fast local rules handle unambiguous wake words and filler noise immediately,
/// while ambiguous idle speech is delegated to an injected external small-model [`AddressedJudge`]
/// with bounded timeout and automatic fallback to [`LocalRuleAddressedJudge`].
pub struct HybridAddressedJudge {
    local: LocalRuleAddressedJudge,
    external: Arc<dyn AddressedJudge>,
    external_timeout: Duration,
}

impl HybridAddressedJudge {
    pub fn new(external: Arc<dyn AddressedJudge>) -> Self {
        Self {
            local: LocalRuleAddressedJudge::new(),
            external,
            external_timeout: DEFAULT_EXTERNAL_JUDGE_TIMEOUT,
        }
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.external_timeout = timeout.max(Duration::from_millis(20));
        self
    }
}

impl AddressedJudge for HybridAddressedJudge {
    fn judge<'a>(&'a self, input: &'a AddressedJudgeInput) -> JudgeFuture<'a> {
        Box::pin(async move {
            let local_decision = self.local.evaluate(input);
            // Short-circuit obvious wake word or empty/filler noise without external model latency.
            if matches!(
                local_decision.reason.as_str(),
                "wake_word" | "empty_utterance" | "filler_or_noise"
            ) {
                return Ok(local_decision);
            }

            match tokio::time::timeout(self.external_timeout, self.external.judge(input)).await {
                Ok(Ok(decision)) => Ok(decision),
                Ok(Err(err)) => {
                    warn!(error = %err, "external AddressedJudge failed; falling back to local rules");
                    Ok(local_decision)
                }
                Err(_) => {
                    warn!("external AddressedJudge timed out; falling back to local rules");
                    Ok(local_decision)
                }
            }
        })
    }
}

/// Configuration for [`OpenMicGate`].
#[derive(Debug, Clone)]
pub struct OpenMicGateConfig {
    pub vad: VadConfig,
    /// Maximum number of recent user/assistant turns retained for context-aware gating.
    pub max_context_turns: usize,
    /// Post-task standby window during which utterances pass straight through to [`SteeringController`].
    pub standby_duration: Duration,
    /// Wake words / assistant names recognized by [`LocalRuleAddressedJudge`] and passed to external judges.
    pub wake_words: Vec<String>,
}

impl Default for OpenMicGateConfig {
    fn default() -> Self {
        Self {
            vad: VadConfig::default(),
            max_context_turns: DEFAULT_MAX_CONTEXT_TURNS,
            standby_duration: DEFAULT_STANDBY_DURATION,
            wake_words: vec!["swoop".into(), "小翼".into(), "助手".into()],
        }
    }
}

impl OpenMicGateConfig {
    pub fn with_vad(mut self, vad: VadConfig) -> Self {
        self.vad = vad;
        self
    }

    pub fn with_max_context_turns(mut self, max_turns: usize) -> Self {
        self.max_context_turns = max_turns.max(1);
        self
    }

    pub fn with_standby_duration(mut self, duration: Duration) -> Self {
        self.standby_duration = duration;
        self
    }

    pub fn with_wake_words(mut self, words: Vec<String>) -> Self {
        self.wake_words = words;
        self
    }
}

/// Routing result produced by [`OpenMicGate`] for a spoken transcript.
#[derive(Debug, Clone, PartialEq)]
pub enum GateOutcome {
    /// Idle utterance classified as bystander chatter or self-talk; ignored.
    Filtered { decision: AddressedDecision },
    /// Idle utterance classified as addressed to the assistant; ready to start a task.
    AcceptedIdle {
        utterance: String,
        decision: AddressedDecision,
    },
    /// Active task or Standby-window utterance passed straight through to [`SteeringController`].
    Forwarded {
        mode: GateMode,
        utterance: String,
        steering_event: SteeringEvent,
    },
}

/// Continuous-listening gate combining [`LocalVad`] silence segmentation, a rolling recent-N
/// conversation window, and [`AddressedJudge`] bystander filtering with direct pass-through to
/// [`SteeringController`] during task execution and post-task Standby windows.
pub struct OpenMicGate {
    config: OpenMicGateConfig,
    vad: LocalVad,
    history: VecDeque<ConversationTurn>,
    mode: GateMode,
    steering: Arc<SteeringController>,
    judge: Arc<dyn AddressedJudge>,
}

impl OpenMicGate {
    /// Create a gate using the default pure-local [`LocalRuleAddressedJudge`].
    pub fn new(config: OpenMicGateConfig, steering: Arc<SteeringController>) -> Self {
        Self::with_judge(config, steering, Arc::new(LocalRuleAddressedJudge::new()))
    }

    /// Create a gate with an injected custom or external small-model [`AddressedJudge`].
    pub fn with_judge(
        config: OpenMicGateConfig,
        steering: Arc<SteeringController>,
        judge: Arc<dyn AddressedJudge>,
    ) -> Self {
        let vad = LocalVad::new(config.vad.clone());
        let cap = config.max_context_turns;
        Self {
            config,
            vad,
            history: VecDeque::with_capacity(cap),
            mode: GateMode::Idle,
            steering,
            judge,
        }
    }

    /// Feed mono PCM16 audio into the internal [`LocalVad`]; emits a [`SpeechSegment`] when
    /// trailing silence closes an utterance.
    pub fn push_audio(&mut self, pcm16: &[i16]) -> Option<SpeechSegment> {
        self.vad.push(pcm16)
    }

    /// Flush any in-progress speech segment from the internal [`LocalVad`].
    pub fn flush_audio(&mut self) -> Option<SpeechSegment> {
        self.vad.finish()
    }

    /// True while [`LocalVad`] detects active speech.
    pub fn is_speaking(&self) -> bool {
        self.vad.is_speaking()
    }

    /// Record a user utterance in the rolling context window.
    pub fn record_user_utterance(&mut self, text: impl Into<String>) {
        self.push_turn(SpeakerRole::User, text.into(), Instant::now());
    }

    /// Record an assistant reply in the rolling context window.
    pub fn record_assistant_reply(&mut self, text: impl Into<String>) {
        self.push_turn(SpeakerRole::Assistant, text.into(), Instant::now());
    }

    /// Snapshot of the rolling recent-N dialogue turns (oldest to newest).
    pub fn recent_turns(&self) -> Vec<ConversationTurn> {
        self.history.iter().cloned().collect()
    }

    /// Clear the rolling conversation history window.
    pub fn clear_history(&mut self) {
        self.history.clear();
    }

    /// Mark that a desktop task has started executing (enables direct pass-through to `SteeringController`).
    pub fn enter_task_running(&mut self) {
        self.mode = GateMode::TaskRunning;
    }

    /// Mark that a task has ended and open the post-task Standby pass-through window.
    pub fn enter_standby(&mut self) {
        self.enter_standby_at(Instant::now());
    }

    /// Deterministic variant of [`Self::enter_standby`] using caller-supplied timestamp `now`.
    pub fn enter_standby_at(&mut self, now: Instant) {
        if self.config.standby_duration.is_zero() {
            self.mode = GateMode::Idle;
        } else {
            self.mode = GateMode::Standby {
                until: now + self.config.standby_duration,
            };
        }
    }

    /// Explicitly return the gate to [`GateMode::Idle`].
    pub fn enter_idle(&mut self) {
        self.mode = GateMode::Idle;
    }

    /// Current effective mode, automatically reverting expired `Standby` back to `Idle`.
    pub fn effective_mode(&self) -> GateMode {
        self.effective_mode_at(Instant::now())
    }

    /// Deterministic variant of [`Self::effective_mode`] evaluated at timestamp `now`.
    pub fn effective_mode_at(&self, now: Instant) -> GateMode {
        match self.mode {
            GateMode::Standby { until } if now >= until => GateMode::Idle,
            other => other,
        }
    }

    /// Access the underlying [`SteeringController`].
    pub fn steering(&self) -> &Arc<SteeringController> {
        &self.steering
    }

    /// Process a completed transcribed utterance against the gate.
    ///
    /// - In `TaskRunning` or `Standby`, bypasses [`AddressedJudge`] and passes directly to
    ///   [`SteeringController::submit_live_input`].
    /// - In `Idle`, invokes [`AddressedJudge`] with the rolling conversation window to filter
    ///   bystander chatter and self-talk.
    pub async fn handle_transcript(&mut self, text: &str) -> GateOutcome {
        self.handle_transcript_at(text, Instant::now()).await
    }

    /// Deterministic timestamp variant of [`Self::handle_transcript`].
    pub async fn handle_transcript_at(&mut self, text: &str, now: Instant) -> GateOutcome {
        let trimmed = text.trim();
        let mode = self.sync_mode(now);

        match mode {
            GateMode::TaskRunning | GateMode::Standby { .. } => {
                if !trimmed.is_empty() {
                    self.push_turn(SpeakerRole::User, trimmed.to_string(), now);
                }
                let steering_event = self.steering.submit_live_input(trimmed);
                GateOutcome::Forwarded {
                    mode,
                    utterance: trimmed.to_string(),
                    steering_event,
                }
            }
            GateMode::Idle => self.evaluate_idle(trimmed, now).await,
        }
    }

    /// Process incremental partial ASR speech during streaming capture.
    ///
    /// - In `TaskRunning` or `Standby`, bypasses bystander filtering and feeds directly into
    ///   [`SteeringController::submit_partial_speech`] for speculative early-launch.
    /// - In `Idle`, checks whether the partial utterance is already addressed (e.g. wake word or
    ///   clear command) without polluting history until finalized.
    pub async fn handle_partial_transcript(&mut self, text: &str) -> GateOutcome {
        self.handle_partial_transcript_at(text, Instant::now())
            .await
    }

    /// Deterministic timestamp variant of [`Self::handle_partial_transcript`].
    pub async fn handle_partial_transcript_at(&mut self, text: &str, now: Instant) -> GateOutcome {
        let trimmed = text.trim();
        let mode = self.sync_mode(now);

        match mode {
            GateMode::TaskRunning | GateMode::Standby { .. } => {
                let steering_event = self.steering.submit_partial_speech(trimmed);
                GateOutcome::Forwarded {
                    mode,
                    utterance: trimmed.to_string(),
                    steering_event,
                }
            }
            GateMode::Idle => {
                let decision = self.run_judge(trimmed).await;
                if decision.addressed {
                    GateOutcome::AcceptedIdle {
                        utterance: trimmed.to_string(),
                        decision,
                    }
                } else {
                    GateOutcome::Filtered { decision }
                }
            }
        }
    }

    /// Process a finalized streaming ASR utterance.
    ///
    /// - In `TaskRunning` or `Standby`, bypasses bystander filtering and routes directly into
    ///   [`SteeringController::finish_speech`].
    /// - In `Idle`, runs [`AddressedJudge`] and records accepted utterances into history.
    pub async fn handle_final_transcript(&mut self, text: &str) -> GateOutcome {
        self.handle_final_transcript_at(text, Instant::now()).await
    }

    /// Deterministic timestamp variant of [`Self::handle_final_transcript`].
    pub async fn handle_final_transcript_at(&mut self, text: &str, now: Instant) -> GateOutcome {
        let trimmed = text.trim();
        let mode = self.sync_mode(now);

        match mode {
            GateMode::TaskRunning | GateMode::Standby { .. } => {
                if !trimmed.is_empty() {
                    self.push_turn(SpeakerRole::User, trimmed.to_string(), now);
                }
                let steering_event = self.steering.finish_speech(trimmed);
                GateOutcome::Forwarded {
                    mode,
                    utterance: trimmed.to_string(),
                    steering_event,
                }
            }
            GateMode::Idle => self.evaluate_idle(trimmed, now).await,
        }
    }

    async fn evaluate_idle(&mut self, trimmed: &str, now: Instant) -> GateOutcome {
        let decision = self.run_judge(trimmed).await;
        if decision.addressed {
            self.push_turn(SpeakerRole::User, trimmed.to_string(), now);
            GateOutcome::AcceptedIdle {
                utterance: trimmed.to_string(),
                decision,
            }
        } else {
            GateOutcome::Filtered { decision }
        }
    }

    async fn run_judge(&self, trimmed: &str) -> AddressedDecision {
        let input = AddressedJudgeInput {
            utterance: trimmed.to_string(),
            recent_turns: self.recent_turns(),
            wake_words: self.config.wake_words.clone(),
        };
        match self.judge.judge(&input).await {
            Ok(decision) => decision,
            Err(err) => {
                warn!(error = %err, "AddressedJudge returned error; falling back to local rules");
                LocalRuleAddressedJudge::new().evaluate(&input)
            }
        }
    }

    fn sync_mode(&mut self, now: Instant) -> GateMode {
        let mode = self.effective_mode_at(now);
        self.mode = mode;
        mode
    }

    fn push_turn(&mut self, role: SpeakerRole, text: String, recorded_at: Instant) {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return;
        }
        while self.history.len() >= self.config.max_context_turns {
            self.history.pop_front();
        }
        self.history.push_back(ConversationTurn {
            role,
            text: trimmed.to_string(),
            recorded_at,
        });
    }
}

fn is_filler_noise(stripped: &str) -> bool {
    matches!(
        stripped,
        "嗯" | "嗯嗯"
            | "啊"
            | "呃"
            | "哦"
            | "噢"
            | "唉"
            | "哎"
            | "哈"
            | "哈哈"
            | "呵呵"
            | "uh"
            | "um"
            | "hmm"
            | "mm"
            | "ah"
            | "oh"
            | "eh"
            | "haha"
    )
}

fn is_bystander_chatter(lower: &str) -> bool {
    let cues = [
        // Chinese office / bystander / phone chatter
        "喂你",
        "喂，你",
        "你听我说",
        "他刚说",
        "她刚说",
        "他们说",
        "中午吃什么",
        "晚上吃什么",
        "去吃饭",
        "点外卖",
        "开会了",
        "帮我拿一下快递",
        "你觉得怎么样",
        "昨天那个",
        // English bystander chatter
        "hey guys",
        "did you see",
        "what's for lunch",
        "whats for lunch",
        "call him",
        "tell her",
        "bro ",
        "dude ",
        "you guys",
    ];
    cues.iter().any(|cue| contains_phrase(lower, cue))
}

fn is_self_talk(lower: &str) -> bool {
    let cues = [
        // Chinese muttering / self-talk
        "奇怪",
        "怎么回事",
        "真烦",
        "好累",
        "困死了",
        "忘了放哪",
        "哦对了",
        "哎呀",
        "算了算了",
        "等会儿再说",
        "我想想",
        "让我看看放哪了",
        // English self-talk
        "hmm let me think",
        "let me think",
        "where did i put",
        "oh man",
        "what the heck",
        "talking to myself",
        "so tired",
    ];
    cues.iter().any(|cue| contains_phrase(lower, cue))
}

fn is_direct_command(lower: &str) -> bool {
    let zh_prefixes = [
        "帮我",
        "请帮我",
        "请你",
        "麻烦",
        "给我",
        "打开",
        "关闭",
        "切到",
        "切换",
        "搜索",
        "搜一下",
        "查一下",
        "找一下",
        "新建",
        "保存",
        "发送",
        "整理",
        "截图",
        "点击",
        "运行",
        "总结",
        "翻译",
        "写一个",
        "看看屏幕",
        "把",
    ];
    if zh_prefixes.iter().any(|p| lower.starts_with(p)) {
        return true;
    }

    let en_prefixes = [
        "help me",
        "please ",
        "open ",
        "close ",
        "switch to",
        "search ",
        "find ",
        "create ",
        "save ",
        "send ",
        "click ",
        "run ",
        "summarize ",
        "translate ",
        "check my ",
        "look at ",
        "show me ",
    ];
    en_prefixes.iter().any(|p| lower.starts_with(p))
}

fn assistant_asked_question(assistant_text: &str) -> bool {
    let t = assistant_text.trim();
    t.ends_with('?')
        || t.ends_with('？')
        || t.contains("是否")
        || t.contains("需要我")
        || t.contains("确认")
        || t.to_lowercase().contains("would you like")
        || t.to_lowercase().contains("do you want")
        || t.to_lowercase().contains("confirm")
}

fn is_plausible_followup(lower: &str) -> bool {
    if parse_confirmation(lower).is_some() {
        return true;
    }
    let short_answers = [
        "第一个",
        "第二个",
        "第三个",
        "选a",
        "选b",
        "就这个",
        "那个",
        "发吧",
        "the first",
        "the second",
        "option a",
        "option b",
        "that one",
        "do it",
    ];
    short_answers.iter().any(|p| contains_phrase(lower, p))
}

fn contains_phrase(lower: &str, phrase: &str) -> bool {
    let cjk = phrase.chars().any(|c| {
        matches!(
            c as u32,
            0x3040..=0x30FF | 0x3400..=0x4DBF | 0x4E00..=0x9FFF | 0xAC00..=0xD7AF
        )
    });
    if cjk {
        return lower.contains(phrase);
    }
    let mut cursor = 0;
    while let Some(rel) = lower[cursor..].find(phrase) {
        let start = cursor + rel;
        let end = start + phrase.len();
        let left_ok = lower[..start]
            .chars()
            .next_back()
            .is_none_or(|c| !c.is_alphanumeric());
        let right_ok = phrase.ends_with(|c: char| !c.is_alphanumeric())
            || lower[end..]
                .chars()
                .next()
                .is_none_or(|c| !c.is_alphanumeric());
        if left_ok && right_ok {
            return true;
        }
        cursor = end;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn vad_segmentation_and_rolling_window_preserve_recent_n_turns() {
        let steering = Arc::new(SteeringController::new());
        let config = OpenMicGateConfig::default()
            .with_vad(VadConfig {
                sample_rate: 16_000,
                energy_threshold: 0.02,
                pre_roll_ms: 100,
                hangover_ms: 150,
                min_speech_ms: 100,
            })
            .with_max_context_turns(3);

        let mut gate = OpenMicGate::new(config, steering);

        // Synthetic PCM: quiet pre-roll -> loud speech -> trailing silence triggers segment.
        assert!(gate.push_audio(&vec![40i16; 1600]).is_none());
        assert!(!gate.is_speaking());
        assert!(gate.push_audio(&vec![4500i16; 3200]).is_none());
        assert!(gate.is_speaking());
        let seg = gate
            .push_audio(&vec![0i16; 3200])
            .expect("silence hangover should emit speech segment");
        assert_eq!(seg.duration_ms, 500);
        assert!(!gate.is_speaking());

        // Rolling N=3 window distinguishes User vs Assistant turns and evicts oldest.
        gate.record_user_utterance("第一句");
        gate.record_assistant_reply("好的，已处理第一句");
        gate.record_user_utterance("第二句");
        gate.record_assistant_reply("需要我继续保存吗？");

        let turns = gate.recent_turns();
        assert_eq!(turns.len(), 3);
        assert_eq!(turns[0].role, SpeakerRole::Assistant);
        assert_eq!(turns[0].text, "好的，已处理第一句");
        assert_eq!(turns[1].role, SpeakerRole::User);
        assert_eq!(turns[1].text, "第二句");
        assert_eq!(turns[2].role, SpeakerRole::Assistant);
        assert_eq!(turns[2].text, "需要我继续保存吗？");
    }

    #[tokio::test]
    async fn idle_mode_filters_bystander_chatter_and_self_talk_but_accepts_addressed_speech() {
        let steering = Arc::new(SteeringController::new());
        let mut gate = OpenMicGate::new(OpenMicGateConfig::default(), steering.clone());

        // Bystander chatter is filtered in idle mode.
        let bystander = gate.handle_transcript("中午吃什么呀，要不点外卖").await;
        assert!(matches!(
            bystander,
            GateOutcome::Filtered { decision } if !decision.addressed && decision.reason == "bystander_chatter"
        ));
        assert_eq!(steering.revision(), 0);

        // Self-talk is filtered in idle mode.
        let self_talk = gate.handle_transcript("奇怪，刚才文件忘了放哪了").await;
        assert!(matches!(
            self_talk,
            GateOutcome::Filtered { decision } if !decision.addressed && decision.reason == "self_talk"
        ));

        // Ambiguous background comment is filtered in idle mode.
        let ambient = gate.handle_transcript("今天外面风真大").await;
        assert!(matches!(ambient, GateOutcome::Filtered { .. }));

        // Explicit wake word is accepted.
        let wake = gate.handle_transcript("Swoop，看看今天日程").await;
        assert!(matches!(
            wake,
            GateOutcome::AcceptedIdle { decision, .. } if decision.addressed && decision.reason == "wake_word"
        ));

        // Direct command is accepted.
        let cmd = gate.handle_transcript("帮我打开浏览器查一下天气").await;
        assert!(matches!(
            cmd,
            GateOutcome::AcceptedIdle { decision, .. } if decision.addressed && decision.reason == "direct_command"
        ));

        // Follow-up confirmation after assistant asks a question is accepted using rolling history.
        gate.record_assistant_reply("确认发送这封邮件给张三吗？");
        let followup = gate.handle_transcript("好的").await;
        assert!(matches!(
            followup,
            GateOutcome::AcceptedIdle { decision, .. } if decision.addressed && decision.reason == "assistant_followup"
        ));
    }

    #[tokio::test]
    async fn task_running_and_standby_bypass_judge_and_forward_directly_to_steering() {
        let judge_calls = Arc::new(AtomicUsize::new(0));
        let judge_calls_clone = judge_calls.clone();
        let counting_judge: Arc<dyn AddressedJudge> = Arc::new(FnAddressedJudge::new(move |_| {
            judge_calls_clone.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { Ok(AddressedDecision::ignored(0.99, "always_reject")) })
        }));

        let steering = Arc::new(SteeringController::new());
        let config = OpenMicGateConfig::default().with_standby_duration(Duration::from_secs(10));
        let mut gate = OpenMicGate::with_judge(config, steering.clone(), counting_judge);
        let t0 = Instant::now();

        // 1. TaskRunning: bypasses judge completely and forwards directly to SteeringController.
        gate.enter_task_running();
        let running_out = gate.handle_transcript_at("不对，点旁边那个按钮", t0).await;
        assert_eq!(judge_calls.load(Ordering::SeqCst), 0);
        assert!(matches!(
            running_out,
            GateOutcome::Forwarded {
                mode: GateMode::TaskRunning,
                steering_event: SteeringEvent::Redirected { revision: 1, .. },
                ..
            }
        ));
        assert_eq!(steering.revision(), 1);

        // 2. Post-task Standby window: bypasses judge and forwards streaming partial/final straight to steering.
        gate.enter_standby_at(t0);
        let standby_partial = gate
            .handle_partial_transcript_at("再把字体调大一点", t0 + Duration::from_secs(4))
            .await;
        assert_eq!(judge_calls.load(Ordering::SeqCst), 0);
        assert!(matches!(
            standby_partial,
            GateOutcome::Forwarded {
                mode: GateMode::Standby { .. },
                steering_event: SteeringEvent::SpeculativeUpdate { .. },
                ..
            }
        ));

        let standby_final = gate
            .handle_final_transcript_at("再把字体调大一点并保存", t0 + Duration::from_secs(5))
            .await;
        assert_eq!(judge_calls.load(Ordering::SeqCst), 0);
        assert!(matches!(
            standby_final,
            GateOutcome::Forwarded {
                mode: GateMode::Standby { .. },
                steering_event: SteeringEvent::Finalized {
                    continued_from_speculative: true,
                    ..
                },
                ..
            }
        ));

        // 3. After Standby expires (t0 + 11s > 10s), gate returns to Idle and invokes AddressedJudge again.
        let after_standby = gate
            .handle_transcript_at("再把字体调大一点", t0 + Duration::from_secs(11))
            .await;
        assert_eq!(
            gate.effective_mode_at(t0 + Duration::from_secs(11)),
            GateMode::Idle
        );
        assert_eq!(judge_calls.load(Ordering::SeqCst), 1);
        assert!(matches!(after_standby, GateOutcome::Filtered { .. }));
    }

    #[tokio::test]
    async fn injectable_external_small_model_and_hybrid_fallback_work_offline() {
        let external_calls = Arc::new(AtomicUsize::new(0));
        let ext_clone = external_calls.clone();

        // Mock external small model that sees full rolling conversation context.
        let mock_small_model: Arc<dyn AddressedJudge> =
            Arc::new(FnAddressedJudge::new(move |input| {
                ext_clone.fetch_add(1, Ordering::SeqCst);
                let has_assistant_context = input
                    .recent_turns
                    .iter()
                    .any(|t| t.role == SpeakerRole::Assistant && t.text.contains("报表"));
                let addressed = has_assistant_context && input.utterance.contains("导出");
                Box::pin(async move {
                    Ok(if addressed {
                        AddressedDecision::addressed(0.93, "external_small_model")
                    } else {
                        AddressedDecision::ignored(0.88, "external_small_model")
                    })
                })
            }));

        let hybrid = Arc::new(HybridAddressedJudge::new(mock_small_model));
        let steering = Arc::new(SteeringController::new());
        let mut gate = OpenMicGate::with_judge(OpenMicGateConfig::default(), steering, hybrid);

        // Wake word short-circuits locally without calling external model.
        let wake = gate.handle_transcript("Swoop，启动").await;
        assert!(matches!(wake, GateOutcome::AcceptedIdle { .. }));
        assert_eq!(external_calls.load(Ordering::SeqCst), 0);

        // Ambiguous utterance delegates to external small model using rolling assistant context.
        gate.record_assistant_reply("季度报表已经整理好了。");
        let contextual = gate.handle_transcript("导出成表格吧").await;
        assert_eq!(external_calls.load(Ordering::SeqCst), 1);
        assert!(matches!(
            contextual,
            GateOutcome::AcceptedIdle { decision, .. } if decision.reason == "external_small_model"
        ));

        // Failing external judge safely falls back to local rules instead of panicking.
        let failing_external: Arc<dyn AddressedJudge> = Arc::new(FnAddressedJudge::new(|_| {
            Box::pin(async { Err(anyhow::anyhow!("mock small-model offline error")) })
        }));
        let fallback_hybrid = Arc::new(HybridAddressedJudge::new(failing_external));
        let mut fallback_gate = OpenMicGate::with_judge(
            OpenMicGateConfig::default(),
            Arc::new(SteeringController::new()),
            fallback_hybrid,
        );
        let fallback_res = fallback_gate.handle_transcript("帮我打开计算器").await;
        assert!(matches!(
            fallback_res,
            GateOutcome::AcceptedIdle { decision, .. } if decision.reason == "direct_command"
        ));
    }
}
