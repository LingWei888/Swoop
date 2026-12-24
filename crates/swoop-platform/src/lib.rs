//! Cross-platform OS abstraction layer (screen capture, window inspection, pointer lease,
//! UIA control snapping, and input execution).

#[cfg(target_os = "linux")]
pub mod linux;
pub mod local_tools;
#[cfg(target_os = "macos")]
pub mod macos;
pub mod pointer_lease;
#[cfg(target_os = "windows")]
pub mod win;

#[cfg(target_os = "linux")]
pub use linux::LinuxPlatform;
pub use local_tools::{DesktopWindowProvider, UiaControlProvider, register_platform_tools};
#[cfg(target_os = "macos")]
pub use macos::MacOsPlatform;
pub use pointer_lease::{MoveVerdict, PointerLease};
#[cfg(target_os = "windows")]
pub use win::WindowsPlatform;

use anyhow::Result;
use async_trait::async_trait;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use swoop_tools::AgentAction;
use swoop_vision::{
    DisplayInfo, FrameFormat, NormalizedPoint, PhysicalPoint, ScreenFrame, ScreenRect, WindowRegion,
};

/// Compact summary of an interactive accessible UI control discovered via UIA/Accessibility.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct UiControlInfo {
    pub name: String,
    pub control_type: String,
    pub center_x: i32,
    pub center_y: i32,
    pub width: i32,
    pub height: i32,
}

/// Compact summary of a localized transient popup/toast captured in the last 20 seconds.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct TransientPopupInfo {
    pub seconds_ago: f32,
    pub bounds: ScreenRect,
    pub changed_pct: f32,
}

/// Information about the currently active foreground OS window.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ForegroundWindow {
    pub process_name: Option<String>,
    pub title: Option<String>,
    /// True when the foreground window runs with elevated (Administrator) privileges.
    pub is_elevated: bool,
}

/// Native identities stay local. A changing caret is useful for verification
/// but is not a change of the keyboard recipient.
#[derive(Debug, Clone, Default)]
pub struct InputTarget {
    pub window: ForegroundWindow,
    pub window_id: Option<isize>,
    pub focus_id: Option<isize>,
    pub caret: Option<PhysicalPoint>,
}

impl InputTarget {
    pub fn same_window(&self, other: &Self) -> bool {
        self.window_id == other.window_id
            && self.window.process_name == other.window.process_name
            && self.window.is_elevated == other.window.is_elevated
            && (self.window_id.is_some() || self.window.title == other.window.title)
    }

    pub fn same_recipient(&self, other: &Self) -> bool {
        self.window == other.window
            && self.window_id == other.window_id
            && self.focus_id == other.focus_id
    }
}

/// Unified platform backend trait implemented per OS and by offline mocks.
#[async_trait]
pub trait PlatformBackend: Send + Sync {
    fn list_displays(&self) -> Result<Vec<DisplayInfo>>;
    async fn capture_primary(&self) -> Result<ScreenFrame>;
    fn foreground_window(&self) -> Result<ForegroundWindow>;
    async fn execute_action(&self, action: &AgentAction, dry_run: bool) -> Result<()>;

    fn input_target(&self) -> Result<InputTarget> {
        Ok(InputTarget {
            window: self.foreground_window()?,
            ..Default::default()
        })
    }

    /// Backends with delayed input must repeat this guard just before injecting.
    async fn execute_checked(
        &self,
        action: &AgentAction,
        target: &InputTarget,
        current: &(dyn Fn() -> bool + Send + Sync),
    ) -> Result<()> {
        anyhow::ensure!(
            current() && target.same_recipient(&self.input_target()?),
            "Input target changed"
        );
        self.execute_action(action, false).await
    }

    fn app_is_focused(&self, app: &str, fg: &ForegroundWindow) -> bool {
        let query = app.trim().to_lowercase();
        !query.is_empty()
            && [fg.process_name.as_ref(), fg.title.as_ref()]
                .into_iter()
                .flatten()
                .any(|s| s.to_lowercase().contains(&query))
    }

    /// Enumerate visible top-level windows so pre-upload privacy masking can black out sensitive apps.
    fn list_visible_windows(&self) -> Result<Vec<WindowRegion>> {
        Ok(Vec::new())
    }

    /// Optionally snap a model-predicted coordinate onto the center of an accessible UI control.
    fn snap_control_at(&self, _point: NormalizedPoint) -> Option<NormalizedPoint> {
        None
    }

    /// Enumerate compact interactive controls in the foreground window (UIA / Accessibility).
    fn list_foreground_controls(
        &self,
        _max_items: usize,
        _filter: Option<&str>,
    ) -> Vec<UiControlInfo> {
        Vec::new()
    }

    /// Return localized transient screen changes (e.g. brief toasts/notifications) from the last 20s.
    fn recent_transient_popups(&self, _window_secs: u64) -> Vec<TransientPopupInfo> {
        Vec::new()
    }

    /// Returns true if the hardware emergency stop (double-Esc or Stop button) was triggered.
    fn is_cancelled(&self) -> bool {
        false
    }

    /// Optional async notification fired immediately when hardware cancel is triggered.
    fn cancel_notify(&self) -> Option<Arc<tokio::sync::Notify>> {
        None
    }

    /// Capture a fresh frame, optionally reusing a very recent cached frame (if supported).
    async fn capture_primary_cached(&self, _max_age_ms: u64) -> Result<ScreenFrame> {
        self.capture_primary().await
    }

    /// Invalidate any cached frame (called after executing a state-mutating action).
    fn invalidate_frame_cache(&self) {}

    /// Hint whether an active agent task is currently observing the desktop.
    /// Backends with background frame caches should park completely when idle (`false`)
    /// and run efficient low-latency capture only while active (`true`).
    fn set_active_capture(&self, _active: bool) {}

    /// Clear any latched emergency cancellation before starting a new task.
    fn reset_cancel(&self) {}

    /// Programmatically trigger emergency stop and release held keys.
    fn trigger_cancel(&self) {}

    /// Epoch milliseconds of the most recent physical (non-injected) user mouse/keyboard input.
    fn last_user_input_ms(&self) -> u64 {
        0
    }

    /// True if the user has stopped moving mouse or typing for at least `idle_ms`.
    fn is_user_idle(&self, _idle_ms: u64) -> bool {
        true
    }

    /// True if the current Swoop process runs with elevated/administrator privileges.
    fn is_elevated(&self) -> bool {
        false
    }
}

/// Build the default OS-native platform backend (Windows, macOS, Linux, or Mock fallback).
pub fn default_platform() -> Arc<dyn PlatformBackend> {
    #[cfg(target_os = "windows")]
    {
        Arc::new(WindowsPlatform::new())
    }
    #[cfg(target_os = "macos")]
    {
        Arc::new(MacOsPlatform::new())
    }
    #[cfg(target_os = "linux")]
    {
        Arc::new(LinuxPlatform::new())
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
    {
        Arc::new(MockPlatform::default())
    }
}

/// Offline virtual desktop backend for deterministic tests and CLI dry-run checks.
pub struct MockPlatform {
    displays: Vec<DisplayInfo>,
    foreground: Mutex<ForegroundWindow>,
    visible_windows: Mutex<Vec<WindowRegion>>,
    executed: Mutex<Vec<AgentAction>>,
    frame_override: Mutex<Option<ScreenFrame>>,
    cancelled: AtomicBool,
    last_user_input_ms: AtomicU64,
    user_idle: AtomicBool,
}

impl Default for MockPlatform {
    fn default() -> Self {
        Self {
            displays: vec![DisplayInfo {
                id: "mock-primary".into(),
                name: "Virtual Primary 1920x1080".into(),
                bounds: ScreenRect {
                    x: 0,
                    y: 0,
                    width: 1920,
                    height: 1080,
                },
                scale_factor: 1.0,
                is_primary: true,
            }],
            foreground: Mutex::new(ForegroundWindow {
                process_name: Some("explorer.exe".into()),
                title: Some("Desktop".into()),
                is_elevated: false,
            }),
            visible_windows: Mutex::new(Vec::new()),
            executed: Mutex::new(Vec::new()),
            frame_override: Mutex::new(None),
            cancelled: AtomicBool::new(false),
            last_user_input_ms: AtomicU64::new(0),
            user_idle: AtomicBool::new(true),
        }
    }
}

impl MockPlatform {
    pub fn set_foreground(&self, process_name: impl Into<String>, title: impl Into<String>) {
        if let Ok(mut fg) = self.foreground.lock() {
            fg.process_name = Some(process_name.into());
            fg.title = Some(title.into());
        }
    }

    pub fn set_frame(&self, frame: ScreenFrame) {
        if let Ok(mut f) = self.frame_override.lock() {
            *f = Some(frame);
        }
    }

    pub fn set_visible_windows(&self, windows: Vec<WindowRegion>) {
        if let Ok(mut w) = self.visible_windows.lock() {
            *w = windows;
        }
    }

    pub fn simulate_user_input(&self, epoch_ms: u64) {
        self.last_user_input_ms.store(epoch_ms, Ordering::SeqCst);
        self.user_idle.store(false, Ordering::SeqCst);
    }

    pub fn set_user_idle(&self, idle: bool) {
        self.user_idle.store(idle, Ordering::SeqCst);
    }

    pub fn recorded_actions(&self) -> Vec<AgentAction> {
        self.executed.lock().map(|g| g.clone()).unwrap_or_default()
    }
}

#[async_trait]
impl PlatformBackend for MockPlatform {
    fn list_displays(&self) -> Result<Vec<DisplayInfo>> {
        Ok(self.displays.clone())
    }

    async fn capture_primary(&self) -> Result<ScreenFrame> {
        if let Ok(guard) = self.frame_override.lock()
            && let Some(frame) = guard.as_ref()
        {
            return Ok(frame.clone());
        }
        let display = self.displays[0].clone();
        Ok(ScreenFrame {
            width: display.bounds.width,
            height: display.bounds.height,
            display,
            bytes: Vec::new(),
            format: FrameFormat::Png,
        })
    }

    fn foreground_window(&self) -> Result<ForegroundWindow> {
        let fg = self
            .foreground
            .lock()
            .map_err(|_| anyhow::anyhow!("foreground mutex poisoned"))?;
        Ok(fg.clone())
    }

    fn list_visible_windows(&self) -> Result<Vec<WindowRegion>> {
        let guard = self
            .visible_windows
            .lock()
            .map_err(|_| anyhow::anyhow!("visible_windows mutex poisoned"))?;
        Ok(guard.clone())
    }

    async fn execute_action(&self, action: &AgentAction, _dry_run: bool) -> Result<()> {
        let mut guard = self
            .executed
            .lock()
            .map_err(|_| anyhow::anyhow!("executed mutex poisoned"))?;
        guard.push(action.clone());
        Ok(())
    }

    fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }

    fn reset_cancel(&self) {
        self.cancelled.store(false, Ordering::SeqCst);
    }

    fn trigger_cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
    }

    fn last_user_input_ms(&self) -> u64 {
        self.last_user_input_ms.load(Ordering::SeqCst)
    }

    fn is_user_idle(&self, _idle_ms: u64) -> bool {
        self.user_idle.load(Ordering::SeqCst)
    }
}
