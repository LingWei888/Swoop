//! Mid-turn steering & speculative early-launch coordinator.
//!
//! Supports two complementary capabilities:
//! 1. **Mid-turn steering**: redirect or stop an active desktop task while it is running
//!    without losing context or restarting from scratch.
//! 2. **Speculative early-launch**: distinguish an in-progress `open_utterance` (where only
//!    reversible actions such as opening/focusing/prewarming an app are allowed and irreversible
//!    actions are strictly forbidden) from a `finalized_utterance`. Retraction/correction phrases
//!    across 7 languages immediately bump `revision` and emit [`SteeringEvent::SpeculativeCancelled`]
//!    to discard unexecuted speculative steps, while semantically consistent final transcripts
//!    continue smoothly without repeating work.

use crate::phrases::{find_retraction_after, is_correction_phrase, is_stop_phrase};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::Notify;

/// Lifecycle phase of the current spoken utterance.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum UtterancePhase {
    /// No utterance is currently active.
    #[default]
    Idle,
    /// User is still speaking (`open_utterance`): only reversible actions are permitted.
    Open,
    /// User finished speaking (`finalized_utterance`): irreversible actions are unblocked.
    Finalized,
}

/// Reversibility tier used to gate actions while the user is still speaking.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActionReversibility {
    /// Safe for speculative early-launch during `open_utterance` (open app, focus, prewarm).
    Reversible,
    /// Strictly forbidden during `open_utterance` (send, delete, submit, confirm, pay).
    Irreversible,
}

/// Outcome of injecting live text, partial speech, or finalized speech into [`SteeringController`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SteeringEvent {
    /// Immediate stop requested; caller should abort queued steps at once.
    StopRequested,
    /// Redirect the active task with updated instructions (invalidates queued actions).
    Redirected { revision: u64, instruction: String },
    /// Partial speech update while the user is still talking (`open_utterance`).
    /// Only reversible actions (open app / prewarm / focus) are permitted while `reversible_only` is `true`.
    SpeculativeUpdate {
        revision: u64,
        open_utterance: String,
        reversible_only: bool,
    },
    /// A 7-language retraction/correction phrase or semantic divergence invalidated the
    /// speculative plan; `revision` has been incremented so unexecuted speculative steps are discarded.
    SpeculativeCancelled {
        revision: u64,
        trigger: String,
        partial_text: String,
    },
    /// Utterance completed (`finalized_utterance`).
    /// When `continued_from_speculative` is `true`, the finalized text is semantically consistent
    /// with the already-speculated prefix so callers smoothly continue without repeating executed steps.
    Finalized {
        revision: u64,
        finalized_utterance: String,
        continued_from_speculative: bool,
        speculative_prefix: Option<String>,
        remaining_suffix: Option<String>,
    },
    /// Empty or redundant partial update requiring no planner action.
    Ignored,
}

#[derive(Debug, Default)]
struct UtteranceRuntime {
    phase: UtterancePhase,
    open_utterance: Option<String>,
    finalized_utterance: Option<String>,
    speculative_prefix: Option<String>,
    speculative_revision: Option<u64>,
    handled_retraction_end: usize,
    speculative_cancelled: bool,
}

impl UtteranceRuntime {
    fn clear(&mut self) {
        self.phase = UtterancePhase::Idle;
        self.open_utterance = None;
        self.finalized_utterance = None;
        self.speculative_prefix = None;
        self.speculative_revision = None;
        self.handled_retraction_end = 0;
        self.speculative_cancelled = false;
    }

    fn begin_fresh_open(&mut self) {
        self.phase = UtterancePhase::Open;
        self.open_utterance = None;
        self.finalized_utterance = None;
        self.speculative_prefix = None;
        self.speculative_revision = None;
        self.handled_retraction_end = 0;
        self.speculative_cancelled = false;
    }
}

/// Thread-safe turn revision, speculative early-launch gate, and mid-turn steering channel
/// shared between UI/voice and `swoop-core`.
pub struct SteeringController {
    revision: AtomicU64,
    stop_requested: AtomicBool,
    pending_update: Mutex<Option<String>>,
    utterance: Mutex<UtteranceRuntime>,
    notify: Arc<Notify>,
}

impl Default for SteeringController {
    fn default() -> Self {
        Self {
            revision: AtomicU64::new(0),
            stop_requested: AtomicBool::new(false),
            pending_update: Mutex::new(None),
            utterance: Mutex::new(UtteranceRuntime::default()),
            notify: Arc::new(Notify::new()),
        }
    }
}

impl SteeringController {
    pub fn new() -> Self {
        Self::default()
    }

    /// Async notification triggered immediately on any stop, speculative cancellation,
    /// finalization, or mid-turn steering update.
    pub fn notifier(&self) -> Arc<Notify> {
        self.notify.clone()
    }

    /// Current turn revision; increments whenever a mid-turn correction, stop, or speculative
    /// cancellation invalidates queued steps.
    pub fn revision(&self) -> u64 {
        self.revision.load(Ordering::SeqCst)
    }

    /// Reset stop latch, pending steering, and utterance state before starting a fresh task.
    pub fn reset(&self) {
        self.stop_requested.store(false, Ordering::SeqCst);
        if let Ok(mut g) = self.pending_update.lock() {
            *g = None;
        }
        if let Ok(mut u) = self.utterance.lock() {
            u.clear();
        }
    }

    /// Submit a live voice or text utterance while a task is running.
    pub fn submit_live_input(&self, text: &str) -> SteeringEvent {
        if is_stop_phrase(text) {
            self.stop_requested.store(true, Ordering::SeqCst);
            self.revision.fetch_add(1, Ordering::SeqCst);
            if let Ok(mut u) = self.utterance.lock() {
                u.clear();
            }
            self.notify.notify_waiters();
            return SteeringEvent::StopRequested;
        }
        let rev = self.revision.fetch_add(1, Ordering::SeqCst) + 1;
        let tagged = if is_correction_phrase(text) {
            format!("[CORRECTION] {}", text.trim())
        } else {
            text.trim().to_string()
        };
        if let Ok(mut g) = self.pending_update.lock() {
            *g = Some(tagged.clone());
        }
        self.notify.notify_waiters();
        SteeringEvent::Redirected {
            revision: rev,
            instruction: tagged,
        }
    }

    /// Submit incremental partial ASR text while the user is still speaking (`open_utterance`).
    ///
    /// - Marks the controller as `UtterancePhase::Open`, permitting only reversible actions
    ///   (open app / prewarm / focus) and strictly forbidding irreversible actions.
    /// - Immediately increments `revision` and emits [`SteeringEvent::SpeculativeCancelled`]
    ///   when a 7-language retraction/correction phrase (e.g. `"不对"`, `"算了"`, `"等等"`,
    ///   `"别点"`, `"wait"`, `"scratch that"`) or semantic hypothesis reversal is detected.
    /// - Preserves the active speculative `revision` while partial text grows consistently so
    ///   in-flight reversible prewarm actions are not cancelled unnecessarily.
    pub fn submit_partial_speech(&self, text: &str) -> SteeringEvent {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return SteeringEvent::Ignored;
        }

        let mut rt = match self.utterance.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };

        // Starting a new open utterance after Idle or a previous Finalized utterance.
        if rt.phase != UtterancePhase::Open {
            rt.begin_fresh_open();
        }

        if rt.open_utterance.as_deref() == Some(trimmed) {
            return SteeringEvent::Ignored;
        }

        // Check for any newly spoken 7-language retraction/correction phrase.
        if let Some((phrase, end_byte)) = find_retraction_after(trimmed, rt.handled_retraction_end)
        {
            let rev = self.revision.fetch_add(1, Ordering::SeqCst) + 1;
            rt.handled_retraction_end = end_byte;
            rt.speculative_cancelled = true;
            rt.speculative_prefix = None;
            rt.speculative_revision = None;
            rt.open_utterance = Some(trimmed.to_string());
            drop(rt);
            self.notify.notify_waiters();
            return SteeringEvent::SpeculativeCancelled {
                revision: rev,
                trigger: phrase.to_string(),
                partial_text: trimmed.to_string(),
            };
        }

        // If speculation was already cancelled during this open utterance, keep recording the
        // latest partial text without re-launching speculative actions until `finish_speech`.
        if rt.speculative_cancelled {
            rt.open_utterance = Some(trimmed.to_string());
            return SteeringEvent::Ignored;
        }

        // If an uncancelled speculative prefix already exists, check whether this new partial
        // is a semantically consistent extension or an ASR hypothesis reversal.
        if let Some(prev_prefix) = rt.speculative_prefix.as_deref() {
            if check_semantic_continuation(prev_prefix, trimmed).is_some() {
                let rev = rt
                    .speculative_revision
                    .unwrap_or_else(|| self.revision.load(Ordering::SeqCst));
                rt.open_utterance = Some(trimmed.to_string());
                rt.speculative_prefix = Some(trimmed.to_string());
                drop(rt);
                self.notify.notify_waiters();
                return SteeringEvent::SpeculativeUpdate {
                    revision: rev,
                    open_utterance: trimmed.to_string(),
                    reversible_only: true,
                };
            }

            // Semantic divergence without an explicit keyword: cancel stale speculation immediately.
            let rev = self.revision.fetch_add(1, Ordering::SeqCst) + 1;
            rt.speculative_cancelled = true;
            rt.speculative_prefix = None;
            rt.speculative_revision = None;
            rt.open_utterance = Some(trimmed.to_string());
            drop(rt);
            self.notify.notify_waiters();
            return SteeringEvent::SpeculativeCancelled {
                revision: rev,
                trigger: "semantic_divergence".to_string(),
                partial_text: trimmed.to_string(),
            };
        }

        // First clean partial of this utterance: launch speculative early execution at a fresh revision.
        let rev = self.revision.fetch_add(1, Ordering::SeqCst) + 1;
        rt.open_utterance = Some(trimmed.to_string());
        rt.speculative_prefix = Some(trimmed.to_string());
        rt.speculative_revision = Some(rev);
        drop(rt);
        self.notify.notify_waiters();
        SteeringEvent::SpeculativeUpdate {
            revision: rev,
            open_utterance: trimmed.to_string(),
            reversible_only: true,
        }
    }

    /// Finalize the user's spoken utterance (`finalized_utterance`), unlocking irreversible actions.
    ///
    /// - If `text` is a standalone stop phrase, sets `stop_requested`, increments `revision`, and
    ///   returns [`SteeringEvent::StopRequested`].
    /// - If an uncancelled speculative plan was active and `text` is semantically consistent with
    ///   the speculated prefix, keeps the same `revision` and returns [`SteeringEvent::Finalized`]
    ///   with `continued_from_speculative = true` and `remaining_suffix` so callers smoothly
    ///   continue without repeating already-executed reversible actions.
    /// - Otherwise increments `revision` (invalidating any stale speculative work) and returns
    ///   [`SteeringEvent::Finalized`] with `continued_from_speculative = false`.
    pub fn finish_speech(&self, text: &str) -> SteeringEvent {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            if let Ok(mut rt) = self.utterance.lock() {
                rt.clear();
            }
            return SteeringEvent::Ignored;
        }

        if is_stop_phrase(trimmed) {
            self.stop_requested.store(true, Ordering::SeqCst);
            self.revision.fetch_add(1, Ordering::SeqCst);
            if let Ok(mut rt) = self.utterance.lock() {
                rt.clear();
            }
            self.notify.notify_waiters();
            return SteeringEvent::StopRequested;
        }

        let mut rt = match self.utterance.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };

        // Determine if we can smoothly continue from an active, uncancelled speculative prefix.
        let continuation = if rt.phase == UtterancePhase::Open && !rt.speculative_cancelled {
            // Also guard against a retraction phrase appearing only in the final transcript.
            let has_retraction = find_retraction_after(trimmed, 0).is_some();
            if !has_retraction {
                rt.speculative_prefix.as_deref().and_then(|prefix| {
                    check_semantic_continuation(prefix, trimmed).map(|suffix| {
                        (
                            rt.speculative_revision
                                .unwrap_or_else(|| self.revision.load(Ordering::SeqCst)),
                            prefix.to_string(),
                            suffix,
                        )
                    })
                })
            } else {
                None
            }
        } else {
            None
        };

        let event = match continuation {
            Some((spec_rev, spec_prefix, remaining_suffix)) => {
                rt.phase = UtterancePhase::Finalized;
                rt.open_utterance = None;
                rt.finalized_utterance = Some(trimmed.to_string());
                rt.speculative_prefix = None;
                rt.speculative_revision = None;
                rt.handled_retraction_end = 0;
                rt.speculative_cancelled = false;
                SteeringEvent::Finalized {
                    revision: spec_rev,
                    finalized_utterance: trimmed.to_string(),
                    continued_from_speculative: true,
                    speculative_prefix: Some(spec_prefix),
                    remaining_suffix,
                }
            }
            None => {
                let rev = self.revision.fetch_add(1, Ordering::SeqCst) + 1;
                rt.phase = UtterancePhase::Finalized;
                rt.open_utterance = None;
                rt.finalized_utterance = Some(trimmed.to_string());
                rt.speculative_prefix = None;
                rt.speculative_revision = None;
                rt.handled_retraction_end = 0;
                rt.speculative_cancelled = false;
                SteeringEvent::Finalized {
                    revision: rev,
                    finalized_utterance: trimmed.to_string(),
                    continued_from_speculative: false,
                    speculative_prefix: None,
                    remaining_suffix: None,
                }
            }
        };
        drop(rt);

        let pending_text = if is_correction_phrase(trimmed) {
            format!("[CORRECTION] {trimmed}")
        } else {
            trimmed.to_string()
        };
        if let Ok(mut g) = self.pending_update.lock() {
            *g = Some(pending_text);
        }
        self.notify.notify_waiters();
        event
    }

    /// Current utterance lifecycle phase (`Idle`, `Open`, or `Finalized`).
    pub fn utterance_phase(&self) -> UtterancePhase {
        self.utterance
            .lock()
            .map(|u| u.phase)
            .unwrap_or(UtterancePhase::Idle)
    }

    /// Returns `true` while the user is still speaking (`UtterancePhase::Open`).
    pub fn is_open_utterance(&self) -> bool {
        self.utterance_phase() == UtterancePhase::Open
    }

    /// Active in-progress utterance text if `UtterancePhase::Open`.
    pub fn open_utterance(&self) -> Option<String> {
        self.utterance
            .lock()
            .ok()
            .and_then(|u| u.open_utterance.clone())
    }

    /// Most recently finalized utterance text if `UtterancePhase::Finalized`.
    pub fn finalized_utterance(&self) -> Option<String> {
        self.utterance
            .lock()
            .ok()
            .and_then(|u| u.finalized_utterance.clone())
    }

    /// Revision of the active uncancelled speculative plan, if any.
    pub fn speculative_revision(&self) -> Option<u64> {
        self.utterance
            .lock()
            .ok()
            .and_then(|u| u.speculative_revision)
    }

    /// Action execution gate enforcing the open-utterance reversibility boundary.
    ///
    /// - Returns `false` for all actions once `stop_requested` is latched.
    /// - During `UtterancePhase::Open`, returns `true` **only** for
    ///   [`ActionReversibility::Reversible`] and `false` for [`ActionReversibility::Irreversible`].
    /// - During `UtterancePhase::Finalized` or `UtterancePhase::Idle`, permits both tiers.
    pub fn is_action_allowed(&self, reversibility: ActionReversibility) -> bool {
        if self.is_stop_requested() {
            return false;
        }
        match self.utterance_phase() {
            UtterancePhase::Open => reversibility == ActionReversibility::Reversible,
            UtterancePhase::Idle | UtterancePhase::Finalized => true,
        }
    }

    pub fn is_stop_requested(&self) -> bool {
        self.stop_requested.load(Ordering::SeqCst)
    }

    /// Consume any pending mid-turn steering instruction so the planner re-orients immediately.
    pub fn take_pending_steering(&self) -> Option<String> {
        self.pending_update.lock().ok().and_then(|mut g| g.take())
    }
}

/// Checks whether `candidate` is a semantically consistent continuation of `prefix` (ignoring
/// punctuation, casing, and whitespace differences).
///
/// Returns `Some(remaining_suffix)` when consistent, where `remaining_suffix` is `Some(tail)` if
/// additional content follows the speculated prefix, or `None` if both express the same text.
fn check_semantic_continuation(prefix: &str, candidate: &str) -> Option<Option<String>> {
    let norm_prefix: Vec<char> = prefix
        .chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect();
    if norm_prefix.is_empty() {
        return None;
    }

    let mut matched = 0usize;
    let mut split_byte = 0usize;
    for (byte_idx, ch) in candidate.char_indices() {
        if !ch.is_alphanumeric() {
            continue;
        }
        for lower_ch in ch.to_lowercase() {
            if matched < norm_prefix.len() {
                if norm_prefix[matched] != lower_ch {
                    return None;
                }
                matched += 1;
                if matched == norm_prefix.len() {
                    split_byte = byte_idx + ch.len_utf8();
                }
            }
        }
        if matched == norm_prefix.len() {
            break;
        }
    }

    if matched < norm_prefix.len() {
        return None;
    }

    let tail = candidate[split_byte..]
        .trim_start_matches(|c: char| !c.is_alphanumeric())
        .trim();
    if tail.is_empty() {
        Some(None)
    } else {
        Some(Some(tail.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn steering_invalidates_revision_and_handles_stop() {
        let ctrl = SteeringController::new();
        assert_eq!(ctrl.revision(), 0);

        let ev = ctrl.submit_live_input("不对，点右下角保存");
        assert!(matches!(ev, SteeringEvent::Redirected { revision: 1, .. }));
        assert_eq!(ctrl.revision(), 1);
        assert_eq!(
            ctrl.take_pending_steering().as_deref(),
            Some("[CORRECTION] 不对，点右下角保存")
        );

        let stop = ctrl.submit_live_input("算了");
        assert_eq!(stop, SteeringEvent::StopRequested);
        assert!(ctrl.is_stop_requested());
    }

    #[test]
    fn open_utterance_allows_only_reversible_actions_and_smoothly_continues_when_consistent() {
        let ctrl = SteeringController::new();

        // Partial 1: user begins speaking -> open_utterance, reversible actions only.
        let p1 = ctrl.submit_partial_speech("打开微信");
        assert_eq!(
            p1,
            SteeringEvent::SpeculativeUpdate {
                revision: 1,
                open_utterance: "打开微信".into(),
                reversible_only: true,
            }
        );
        assert_eq!(ctrl.utterance_phase(), UtterancePhase::Open);
        assert!(ctrl.is_open_utterance());
        assert_eq!(ctrl.open_utterance().as_deref(), Some("打开微信"));
        assert!(ctrl.is_action_allowed(ActionReversibility::Reversible));
        assert!(!ctrl.is_action_allowed(ActionReversibility::Irreversible));

        // Partial 2: consistent extension keeps the same speculative revision (no re-execution).
        let p2 = ctrl.submit_partial_speech("打开微信，给张三");
        assert_eq!(
            p2,
            SteeringEvent::SpeculativeUpdate {
                revision: 1,
                open_utterance: "打开微信，给张三".into(),
                reversible_only: true,
            }
        );
        assert_eq!(ctrl.revision(), 1);

        // Final speech: semantically consistent -> smoothly continues at revision 1, unlocks irreversible actions.
        let fin = ctrl.finish_speech("打开微信，给张三发消息说我到了");
        assert_eq!(
            fin,
            SteeringEvent::Finalized {
                revision: 1,
                finalized_utterance: "打开微信，给张三发消息说我到了".into(),
                continued_from_speculative: true,
                speculative_prefix: Some("打开微信，给张三".into()),
                remaining_suffix: Some("发消息说我到了".into()),
            }
        );
        assert_eq!(ctrl.utterance_phase(), UtterancePhase::Finalized);
        assert!(!ctrl.is_open_utterance());
        assert_eq!(
            ctrl.finalized_utterance().as_deref(),
            Some("打开微信，给张三发消息说我到了")
        );
        assert!(ctrl.is_action_allowed(ActionReversibility::Irreversible));
    }

    #[test]
    fn seven_language_retraction_cancels_speculative_plan_and_bumps_revision() {
        let cases = [
            ("打开微信", "打开微信，不对，打开飞书", "不对"),
            ("打开微信", "打开微信，算了", "算了"),
            ("打开设置", "打开设置，等等", "等等"),
            ("点发送", "点发送，别点", "别点"),
            ("open chrome", "open chrome, wait, open edge", "wait"),
            ("open chrome", "open chrome, scratch that", "scratch that"),
            (
                "Chromeを開く",
                "Chromeを開く、ちょっと待って",
                "ちょっと待って",
            ),
            ("크롬 열어", "크롬 열어, 잠깐만", "잠깐만"),
            ("Öffne Chrome", "Öffne Chrome, warte", "warte"),
            ("Открой Chrome", "Открой Chrome, подожди", "подожди"),
            ("Chrome aç", "Chrome aç, bekle", "bekle"),
        ];

        for (initial, retracted, expected_trigger) in cases {
            let ctrl = SteeringController::new();
            let p1 = ctrl.submit_partial_speech(initial);
            assert!(matches!(
                p1,
                SteeringEvent::SpeculativeUpdate { revision: 1, .. }
            ));

            let cancel = ctrl.submit_partial_speech(retracted);
            assert_eq!(
                cancel,
                SteeringEvent::SpeculativeCancelled {
                    revision: 2,
                    trigger: expected_trigger.into(),
                    partial_text: retracted.into(),
                }
            );
            assert_eq!(ctrl.revision(), 2);
            assert_eq!(ctrl.speculative_revision(), None);

            // Subsequent cumulative delta with the same retraction must NOT double-fire cancel.
            let next_delta = format!("{retracted} ...");
            assert_eq!(
                ctrl.submit_partial_speech(&next_delta),
                SteeringEvent::Ignored
            );

            // Finalizing after cancellation does NOT claim smooth continuation and bumps revision.
            let fin = ctrl.finish_speech(retracted);
            assert!(matches!(
                fin,
                SteeringEvent::Finalized {
                    revision: 3,
                    continued_from_speculative: false,
                    speculative_prefix: None,
                    ..
                }
            ));
        }
    }

    #[test]
    fn semantic_divergence_on_final_invalidates_speculative_revision() {
        let ctrl = SteeringController::new();
        assert!(matches!(
            ctrl.submit_partial_speech("open chrome"),
            SteeringEvent::SpeculativeUpdate { revision: 1, .. }
        ));

        // Final ASR revised hypothesis without explicit retraction word.
        let fin = ctrl.finish_speech("open notepad");
        assert_eq!(
            fin,
            SteeringEvent::Finalized {
                revision: 2,
                finalized_utterance: "open notepad".into(),
                continued_from_speculative: false,
                speculative_prefix: None,
                remaining_suffix: None,
            }
        );
        assert_eq!(ctrl.revision(), 2);
    }

    #[test]
    fn finish_speech_stop_phrase_latches_stop_and_blocks_all_actions() {
        let ctrl = SteeringController::new();
        let _ = ctrl.submit_partial_speech("打开微信");
        let _ = ctrl.submit_partial_speech("算了");
        assert_eq!(ctrl.finish_speech("算了"), SteeringEvent::StopRequested);
        assert!(ctrl.is_stop_requested());
        assert!(!ctrl.is_action_allowed(ActionReversibility::Reversible));
        assert!(!ctrl.is_action_allowed(ActionReversibility::Irreversible));
    }
}
