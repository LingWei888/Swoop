//! Windows native platform backend combining displays, task-scoped persistent DXGI/GDI capture,
//! non-blocking SendInput execution, pointer lease, optional UIA control snapping, and safety hooks.

pub mod capture;
pub mod displays;
pub mod hook;
pub mod input;
pub mod uia;

use crate::{ForegroundWindow, InputTarget, PlatformBackend};
use anyhow::{Context, Result};
use async_trait::async_trait;
use hook::SafetyHookGuard;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use swoop_tools::AgentAction;
use swoop_vision::{DisplayInfo, FrameRingBuffer, NormalizedPoint, ScreenFrame, WindowRegion};
use tokio::sync::oneshot;

const ACTIVE_CAPTURE_CADENCE: Duration = Duration::from_millis(50);
const IDLE_GRACE_WINDOW: Duration = Duration::from_secs(2);

struct CachedFrame {
    frame: ScreenFrame,
    captured_at: Instant,
}

struct CaptureControl {
    active_tasks: usize,
    idle_since: Option<Instant>,
    stop: bool,
    reset_capturer: bool,
    display_generation: u64,
    pending_grabs: VecDeque<oneshot::Sender<Result<ScreenFrame>>>,
}

struct CaptureShared {
    control: Mutex<CaptureControl>,
    wake: Condvar,
    active_display_id: Mutex<Option<String>>,
    latest: Mutex<Option<CachedFrame>>,
    ring: Mutex<FrameRingBuffer>,
}

/// Native Windows 10/11 backend implementing [`PlatformBackend`].
pub struct WindowsPlatform {
    hooks: SafetyHookGuard,
    capture_shared: Arc<CaptureShared>,
    capture_thread: Option<JoinHandle<()>>,
}

impl WindowsPlatform {
    /// Initialize Per-Monitor v2 DPI awareness, low-level safety hooks, and a task-scoped
    /// persistent DXGI/GDI capture worker thread (0% CPU when idle; ~20 FPS zero-copy DXGI
    /// refresh only while an agent task is actively running).
    pub fn new() -> Self {
        displays::enable_per_monitor_dpi();
        let capture_shared = Arc::new(CaptureShared {
            control: Mutex::new(CaptureControl {
                active_tasks: 0,
                idle_since: None,
                stop: false,
                reset_capturer: false,
                display_generation: 0,
                pending_grabs: VecDeque::new(),
            }),
            wake: Condvar::new(),
            active_display_id: Mutex::new(None),
            latest: Mutex::new(None),
            ring: Mutex::new(FrameRingBuffer::default()),
        });
        let bg = capture_shared.clone();
        let capture_thread = thread::Builder::new()
            .name("swoop-capture".into())
            .spawn(move || run_capture_worker(bg))
            .ok();

        Self {
            hooks: SafetyHookGuard::start(),
            capture_shared,
            capture_thread,
        }
    }

    /// Return whether the current Swoop process runs elevated.
    pub fn is_process_elevated(&self) -> bool {
        displays::current_process_elevated()
    }

    /// Number of localized transient popup changes recorded in the last 20 seconds.
    pub fn recent_transient_change_count(&self) -> usize {
        self.capture_shared
            .ring
            .lock()
            .map(|mut r| r.recent(Duration::from_secs(20)).len())
            .unwrap_or(0)
    }
}

fn run_capture_worker(shared: Arc<CaptureShared>) {
    let mut capturer = capture::DisplayCapturer::new();
    loop {
        // Wait until either an on-demand grab is queued, a task is active, a display switch
        // requested a capturer reset, or stop is requested.
        let (grab_waiters, is_active, should_reset, gen_before) = {
            let Ok(mut ctrl) = shared.control.lock() else {
                break;
            };
            loop {
                if ctrl.stop {
                    return;
                }
                if !ctrl.pending_grabs.is_empty() || ctrl.active_tasks > 0 || ctrl.reset_capturer {
                    break;
                }
                if let Some(idle_since) = ctrl.idle_since {
                    let remaining = IDLE_GRACE_WINDOW.saturating_sub(idle_since.elapsed());
                    if remaining.is_zero() {
                        ctrl.idle_since = None;
                        drop(ctrl);
                        capturer.reset();
                        let Ok(next) = shared.control.lock() else {
                            return;
                        };
                        ctrl = next;
                        continue;
                    }
                    let Ok((next, _)) = shared.wake.wait_timeout(ctrl, remaining) else {
                        return;
                    };
                    ctrl = next;
                } else {
                    let Ok(next) = shared.wake.wait(ctrl) else {
                        return;
                    };
                    ctrl = next;
                }
            }
            let waiters: Vec<_> = ctrl.pending_grabs.drain(..).collect();
            let active = ctrl.active_tasks > 0;
            let reset_now = ctrl.reset_capturer
                || (!active
                    && ctrl
                        .idle_since
                        .is_some_and(|t| t.elapsed() >= IDLE_GRACE_WINDOW));
            ctrl.reset_capturer = false;
            let generation = ctrl.display_generation;
            (waiters, active, reset_now, generation)
        };

        if should_reset {
            capturer.reset();
        }

        // If woken purely to reset the capturer after a display switch while idle, park again.
        if grab_waiters.is_empty() && !is_active {
            continue;
        }

        let target_id = shared.active_display_id.lock().ok().and_then(|g| g.clone());
        let grab_res = displays::list_displays().and_then(|list| {
            let active_disp = displays::resolve_active_display(&list, target_id.as_deref())
                .context("no active display detected on Windows")?;
            // On-demand grab uses a short 16ms timeout so new repaints land immediately;
            // periodic active refresh uses non-blocking 0ms poll (zero GPU copy if static).
            let timeout = if grab_waiters.is_empty() { 0 } else { 16 };
            capturer.capture(&active_disp, timeout)
        });

        let same_generation = shared
            .control
            .lock()
            .map(|c| c.display_generation == gen_before)
            .unwrap_or(false);

        match grab_res {
            Ok(frame) => {
                if same_generation {
                    if let Ok(mut ring) = shared.ring.lock() {
                        let _ = ring.push_frame(&frame);
                    }
                    if let Ok(mut latest) = shared.latest.lock() {
                        *latest = Some(CachedFrame {
                            frame: frame.clone(),
                            captured_at: Instant::now(),
                        });
                    }
                }
                for tx in grab_waiters {
                    let _ = tx.send(Ok(frame.clone()));
                }
            }
            Err(err) => {
                let msg = format!("{err:#}");
                for tx in grab_waiters {
                    let _ = tx.send(Err(anyhow::anyhow!("{msg}")));
                }
            }
        }

        // If actively observing a task, wait briefly on the Condvar so new on-demand grabs
        // or shutdown signals wake us immediately instead of sleeping blindly.
        if is_active
            && let Ok(ctrl) = shared.control.lock()
            && !ctrl.stop
            && ctrl.pending_grabs.is_empty()
            && !ctrl.reset_capturer
        {
            let _ = shared.wake.wait_timeout(ctrl, ACTIVE_CAPTURE_CADENCE);
        }
    }
}

impl Drop for WindowsPlatform {
    fn drop(&mut self) {
        if let Ok(mut ctrl) = self.capture_shared.control.lock() {
            ctrl.stop = true;
            ctrl.pending_grabs.clear();
        }
        self.capture_shared.wake.notify_all();
        if let Some(h) = self.capture_thread.take() {
            let _ = h.join();
        }
    }
}

impl Default for WindowsPlatform {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl PlatformBackend for WindowsPlatform {
    fn list_displays(&self) -> Result<Vec<DisplayInfo>> {
        displays::list_displays()
    }

    fn active_display_id(&self) -> Option<String> {
        self.capture_shared
            .active_display_id
            .lock()
            .ok()
            .and_then(|guard| guard.clone())
    }

    fn set_active_display(&self, display_id: Option<&str>) -> Result<DisplayInfo> {
        let list = displays::list_displays()?;
        let resolved = if let Some(target_id) = display_id {
            list.into_iter()
                .find(|d| d.id == target_id)
                .ok_or_else(|| anyhow::anyhow!("display '{target_id}' not found"))?
        } else {
            displays::resolve_active_display(&list, None)
                .context("no active display detected on Windows")?
        };

        if let Ok(mut guard) = self.capture_shared.active_display_id.lock() {
            *guard = display_id.map(|_| resolved.id.clone());
        }
        // Clear stale frame cache & transient popup ring buffer and force background
        // DXGI/GDI DisplayCapturer to rebind cleanly to the newly selected monitor.
        if let Ok(mut latest) = self.capture_shared.latest.lock() {
            *latest = None;
        }
        if let Ok(mut ring) = self.capture_shared.ring.lock() {
            *ring = FrameRingBuffer::default();
        }
        if let Ok(mut ctrl) = self.capture_shared.control.lock() {
            ctrl.reset_capturer = true;
            ctrl.display_generation = ctrl.display_generation.wrapping_add(1);
        }
        self.capture_shared.wake.notify_all();
        Ok(resolved)
    }

    fn active_display(&self) -> Result<DisplayInfo> {
        let list = displays::list_displays()?;
        let active_id = self.active_display_id();
        displays::resolve_active_display(&list, active_id.as_deref())
            .context("no active display detected on Windows")
    }

    fn display_at_cursor(&self) -> Result<DisplayInfo> {
        displays::display_at_cursor()
    }

    async fn capture_primary(&self) -> Result<ScreenFrame> {
        let (tx, rx) = oneshot::channel();
        {
            let mut ctrl = self
                .capture_shared
                .control
                .lock()
                .map_err(|_| anyhow::anyhow!("capture control mutex poisoned"))?;
            ctrl.pending_grabs.push_back(tx);
        }
        self.capture_shared.wake.notify_one();
        rx.await.context("capture worker thread stopped")?
    }

    async fn capture_primary_cached(&self, max_age_ms: u64) -> Result<ScreenFrame> {
        if max_age_ms > 0
            && let Ok(guard) = self.capture_shared.latest.lock()
            && let Some(cached) = guard.as_ref()
            && cached.captured_at.elapsed() <= Duration::from_millis(max_age_ms)
        {
            return Ok(cached.frame.clone());
        }
        self.capture_primary().await
    }

    fn invalidate_frame_cache(&self) {
        if let Ok(mut guard) = self.capture_shared.latest.lock() {
            *guard = None;
        }
    }

    fn set_active_capture(&self, active: bool) {
        if let Ok(mut ctrl) = self.capture_shared.control.lock() {
            if active {
                ctrl.active_tasks = ctrl.active_tasks.saturating_add(1);
                ctrl.idle_since = None;
            } else {
                ctrl.active_tasks = ctrl.active_tasks.saturating_sub(1);
                if ctrl.active_tasks == 0 {
                    ctrl.idle_since = Some(Instant::now());
                }
            }
        }
        self.capture_shared.wake.notify_all();
    }

    fn foreground_window(&self) -> Result<ForegroundWindow> {
        displays::foreground_window()
    }

    fn list_visible_windows(&self) -> Result<Vec<WindowRegion>> {
        displays::list_visible_windows()
    }

    async fn execute_action(&self, action: &AgentAction, dry_run: bool) -> Result<()> {
        if dry_run {
            return Ok(());
        }
        self.execute_checked(action, &self.input_target()?, &|| true)
            .await
    }

    fn input_target(&self) -> Result<InputTarget> {
        displays::input_target()
    }

    async fn execute_checked(
        &self,
        action: &AgentAction,
        target: &InputTarget,
        current: &(dyn Fn() -> bool + Send + Sync),
    ) -> Result<()> {
        anyhow::ensure!(
            current() && !self.hooks.is_cancelled(),
            "Action interrupted"
        );
        let action_owned = action.clone();
        let target_owned = target.clone();
        let hook_state = self.hooks.cancelled_flag();
        let lease = self.hooks.lease();
        let active_display_id = self.active_display_id();
        let external_stop = Arc::new(AtomicBool::new(false));
        let stop_in_blocking = external_stop.clone();

        // Offload all blocking Win32 input synthesis, clipboard sleeps, and shortcut/app launching
        // to Tokio's blocking pool so async worker threads remain completely responsive.
        let mut handle = tokio::task::spawn_blocking(move || -> Result<()> {
            let check = |expected: &InputTarget| {
                anyhow::ensure!(
                    !stop_in_blocking.load(Ordering::SeqCst)
                        && !hook_state.cancelled.load(Ordering::SeqCst),
                    "Action interrupted"
                );
                let now = displays::input_target()?;
                anyhow::ensure!(
                    expected.same_window(&now) && expected.focus_id == now.focus_id,
                    "Input focus changed before dispatch"
                );
                Ok(())
            };
            let list = displays::list_displays()?;
            let active_disp = displays::resolve_active_display(&list, active_display_id.as_deref())
                .context("no active display detected on Windows")?;
            input::execute_action(&active_disp, &action_owned, &lease, &target_owned, &check)
        });

        let mut poll = tokio::time::interval(Duration::from_millis(10));
        poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                res = &mut handle => {
                    return res.context("Win32 input worker panicked")?;
                }
                _ = poll.tick() => {
                    if !current() || self.hooks.is_cancelled() {
                        external_stop.store(true, Ordering::SeqCst);
                    }
                }
            }
        }
    }

    fn app_is_focused(&self, app: &str, fg: &ForegroundWindow) -> bool {
        input::window_matches_app_query(app, fg.process_name.as_deref(), fg.title.as_deref())
    }

    fn snap_control_at(&self, point: NormalizedPoint) -> Option<NormalizedPoint> {
        let active_disp = self.active_display().ok()?;
        let phys = input::normalized_to_physical(&active_disp, point);
        let max_snap_px = (24.0 * active_disp.scale_factor.max(1.0)).round() as i32;
        let snapped = uia::snap_to_control_center_on_display(phys, &active_disp, max_snap_px)?;
        Some(input::physical_to_normalized(&active_disp, snapped.center))
    }

    fn list_foreground_controls(
        &self,
        max_items: usize,
        filter: Option<&str>,
    ) -> Vec<crate::UiControlInfo> {
        let active_disp = self.active_display().ok();
        uia::list_foreground_controls_on_display(max_items, filter, active_disp.as_ref())
    }

    fn recent_transient_popups(&self, window_secs: u64) -> Vec<crate::TransientPopupInfo> {
        let secs = window_secs.clamp(1, 20);
        let Ok(mut ring) = self.capture_shared.ring.lock() else {
            return Vec::new();
        };
        let now = Instant::now();
        ring.recent(Duration::from_secs(secs))
            .into_iter()
            .map(|c| crate::TransientPopupInfo {
                seconds_ago: now.saturating_duration_since(c.captured_at).as_secs_f32(),
                bounds: c.bounds,
                changed_pct: c.changed_ratio * 100.0,
            })
            .collect()
    }

    fn is_cancelled(&self) -> bool {
        self.hooks.is_cancelled()
    }

    fn cancel_notify(&self) -> Option<Arc<tokio::sync::Notify>> {
        Some(self.hooks.cancel_notify())
    }

    fn reset_cancel(&self) {
        self.hooks.reset_cancel();
    }

    fn trigger_cancel(&self) {
        self.hooks.trigger_cancel();
    }

    fn last_user_input_ms(&self) -> u64 {
        self.hooks.last_user_input_ms()
    }

    fn is_user_idle(&self, idle_ms: u64) -> bool {
        self.hooks.is_user_idle(Duration::from_millis(idle_ms))
    }

    fn is_elevated(&self) -> bool {
        displays::current_process_elevated()
    }
}
