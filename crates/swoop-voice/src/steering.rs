//! Mid-turn steering & speculative early-launch coordinator.
//!
//! Allows the user to redirect or stop an active desktop task while it is running
//! without losing context or restarting from scratch.

use crate::phrases::{is_correction_phrase, is_stop_phrase};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::Notify;

/// Outcome of injecting a live user utterance/text while a task is active.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SteeringEvent {
    /// Immediate stop requested; caller should abort queued steps at once.
    StopRequested,
    /// Redirect the active task with updated instructions (invalidates queued actions).
    Redirected { revision: u64, instruction: String },
}

/// Thread-safe turn revision & mid-turn steering channel shared between UI/voice and `swoop-core`.
pub struct SteeringController {
    revision: AtomicU64,
    stop_requested: AtomicBool,
    pending_update: Mutex<Option<String>>,
    notify: Arc<Notify>,
}

impl Default for SteeringController {
    fn default() -> Self {
        Self {
            revision: AtomicU64::new(0),
            stop_requested: AtomicBool::new(false),
            pending_update: Mutex::new(None),
            notify: Arc::new(Notify::new()),
        }
    }
}

impl SteeringController {
    pub fn new() -> Self {
        Self::default()
    }

    /// Async notification triggered immediately on any stop or mid-turn steering update.
    pub fn notifier(&self) -> Arc<Notify> {
        self.notify.clone()
    }

    /// Current turn revision; increments whenever a mid-turn correction invalidates queued steps.
    pub fn revision(&self) -> u64 {
        self.revision.load(Ordering::SeqCst)
    }

    /// Reset stop latch and pending steering before starting a fresh task.
    pub fn reset(&self) {
        self.stop_requested.store(false, Ordering::SeqCst);
        if let Ok(mut g) = self.pending_update.lock() {
            *g = None;
        }
    }

    /// Submit a live voice or text utterance while a task is running.
    pub fn submit_live_input(&self, text: &str) -> SteeringEvent {
        if is_stop_phrase(text) {
            self.stop_requested.store(true, Ordering::SeqCst);
            self.revision.fetch_add(1, Ordering::SeqCst);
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

    pub fn is_stop_requested(&self) -> bool {
        self.stop_requested.load(Ordering::SeqCst)
    }

    /// Consume any pending mid-turn steering instruction so the planner re-orients immediately.
    pub fn take_pending_steering(&self) -> Option<String> {
        self.pending_update.lock().ok().and_then(|mut g| g.take())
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
}
