//! Windows native platform backend combining displays, capture, SendInput, pointer lease,
//! optional UIA control snapping, and low-level safety hooks.

pub mod capture;
pub mod displays;
pub mod hook;
pub mod input;
pub mod uia;

use crate::{ForegroundWindow, PlatformBackend};
use anyhow::{Context, Result};
use async_trait::async_trait;
use hook::SafetyHookGuard;
use std::time::Duration;
use swoop_tools::AgentAction;
use swoop_vision::{DisplayInfo, NormalizedPoint, ScreenFrame, WindowRegion};

/// Native Windows 10/11 backend implementing [`PlatformBackend`].
pub struct WindowsPlatform {
    hooks: SafetyHookGuard,
}

impl WindowsPlatform {
    /// Initialize Per-Monitor v2 DPI awareness and start the low-level safety hook thread.
    pub fn new() -> Self {
        displays::enable_per_monitor_dpi();
        Self {
            hooks: SafetyHookGuard::start(),
        }
    }

    /// Return whether the current Swoop process runs elevated.
    pub fn is_process_elevated(&self) -> bool {
        displays::current_process_elevated()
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

    async fn capture_primary(&self) -> Result<ScreenFrame> {
        let list = displays::list_displays()?;
        let primary = list
            .into_iter()
            .next()
            .context("no active display detected on Windows")?;
        capture::capture_display(&primary)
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
        if self.hooks.is_cancelled() {
            anyhow::bail!("execution aborted by emergency kill switch");
        }
        let list = displays::list_displays()?;
        let primary = list
            .into_iter()
            .next()
            .context("no active display detected on Windows")?;
        let lease = self.hooks.lease();
        input::execute_action(&primary, action, &lease)
    }

    fn snap_control_at(&self, point: NormalizedPoint) -> Option<NormalizedPoint> {
        let list = displays::list_displays().ok()?;
        let primary = list.into_iter().next()?;
        let phys = primary.to_physical(point);
        let snapped = uia::snap_to_control_center(phys, 24)?;
        Some(primary.to_normalized(snapped.center))
    }

    fn is_cancelled(&self) -> bool {
        self.hooks.is_cancelled()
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
