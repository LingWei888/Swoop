//! Cross-platform OS abstraction layer (screen capture, window inspection, pointer lease,
//! UIA control snapping, and input execution).

#[cfg(target_os = "linux")]
pub mod linux;
#[cfg(target_os = "macos")]
pub mod macos;
pub mod pointer_lease;
#[cfg(target_os = "windows")]
pub mod win;

#[cfg(target_os = "linux")]
pub use linux::LinuxPlatform;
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
    DisplayInfo, FrameFormat, NormalizedPoint, ScreenFrame, ScreenRect, WindowRegion,
};

/// Information about the currently active foreground OS window.
#[derive(Debug, Clone, Default)]
pub struct ForegroundWindow {
    pub process_name: Option<String>,
    pub title: Option<String>,
    /// True when the foreground window runs with elevated (Administrator) privileges.
    pub is_elevated: bool,
}

/// Unified platform backend trait implemented per OS and by offline mocks.
#[async_trait]
pub trait PlatformBackend: Send + Sync {
    fn list_displays(&self) -> Result<Vec<DisplayInfo>>;
    async fn capture_primary(&self) -> Result<ScreenFrame>;
    fn foreground_window(&self) -> Result<ForegroundWindow>;
    async fn execute_action(&self, action: &AgentAction, dry_run: bool) -> Result<()>;

    /// Enumerate visible top-level windows so pre-upload privacy masking can black out sensitive apps.
    fn list_visible_windows(&self) -> Result<Vec<WindowRegion>> {
        Ok(Vec::new())
    }

    /// Optionally snap a model-predicted coordinate onto the center of an accessible UI control.
    fn snap_control_at(&self, _point: NormalizedPoint) -> Option<NormalizedPoint> {
        None
    }

    /// Returns true if the hardware emergency stop (double-Esc or Stop button) was triggered.
    fn is_cancelled(&self) -> bool {
        false
    }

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
