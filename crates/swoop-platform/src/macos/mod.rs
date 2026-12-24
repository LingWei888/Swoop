//! macOS platform backend (ScreenCapture / AppleScript / System Events).

#![cfg(target_os = "macos")]

use crate::{ForegroundWindow, PlatformBackend};
use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use swoop_tools::{AgentAction, MouseButton};
use swoop_vision::{DisplayInfo, FrameFormat, ScreenFrame, ScreenRect, WindowRegion};

/// Native macOS backend implementing [`PlatformBackend`].
#[derive(Default)]
pub struct MacOsPlatform {
    cancelled: AtomicBool,
}

impl MacOsPlatform {
    pub fn new() -> Self {
        Self::default()
    }
}

#[async_trait]
impl PlatformBackend for MacOsPlatform {
    fn list_displays(&self) -> Result<Vec<DisplayInfo>> {
        // Query Finder desktop bounds as baseline primary display resolution.
        let output = Command::new("osascript")
            .args([
                "-e",
                "tell application \"Finder\" to get bounds of window of desktop",
            ])
            .output();

        let (width, height) = output
            .ok()
            .filter(|o| o.status.success())
            .and_then(|o| {
                let text = String::from_utf8_lossy(&o.stdout);
                let nums: Vec<i32> = text
                    .split(',')
                    .filter_map(|p| p.trim().parse::<i32>().ok())
                    .collect();
                if nums.len() == 4 {
                    Some((
                        (nums[2] - nums[0]).max(1) as u32,
                        (nums[3] - nums[1]).max(1) as u32,
                    ))
                } else {
                    None
                }
            })
            .unwrap_or((1920, 1080));

        Ok(vec![DisplayInfo {
            id: "macos-primary".into(),
            name: format!("macOS Primary ({width}x{height})"),
            bounds: ScreenRect {
                x: 0,
                y: 0,
                width,
                height,
            },
            scale_factor: 2.0,
            is_primary: true,
        }])
    }

    async fn capture_primary(&self) -> Result<ScreenFrame> {
        let displays = self.list_displays()?;
        let primary = displays
            .into_iter()
            .next()
            .context("no display detected on macOS")?;
        let tmp = std::env::temp_dir().join(format!("swoop-cap-{}.png", std::process::id()));
        let status = Command::new("screencapture")
            .args(["-x", "-t", "png"])
            .arg(&tmp)
            .status()
            .context("invoke macOS screencapture")?;
        if !status.success() {
            bail!("screencapture failed (ensure Screen Recording permission is granted)");
        }
        let bytes = std::fs::read(&tmp).context("read macOS screenshot file")?;
        let _ = std::fs::remove_file(&tmp);

        Ok(ScreenFrame {
            width: primary.bounds.width,
            height: primary.bounds.height,
            display: primary,
            bytes,
            format: FrameFormat::Png,
        })
    }

    fn foreground_window(&self) -> Result<ForegroundWindow> {
        let out = Command::new("osascript")
            .args([
                "-e",
                "tell application \"System Events\" to get {name, title of front window} of first application process whose frontmost is true",
            ])
            .output();
        if let Ok(o) = out
            && o.status.success()
        {
            let text = String::from_utf8_lossy(&o.stdout);
            let mut parts = text.splitn(2, ',');
            let proc_name = parts.next().map(|s| s.trim().to_string());
            let title = parts.next().map(|s| s.trim().to_string());
            return Ok(ForegroundWindow {
                process_name: proc_name,
                title,
                is_elevated: false,
            });
        }
        Ok(ForegroundWindow::default())
    }

    fn list_visible_windows(&self) -> Result<Vec<WindowRegion>> {
        let fg = self.foreground_window()?;
        if let (Some(proc_name), Some(title)) = (fg.process_name, fg.title) {
            let disp = self.list_displays()?.into_iter().next();
            if let Some(d) = disp {
                return Ok(vec![WindowRegion {
                    process_name: proc_name,
                    title,
                    bounds: d.bounds,
                }]);
            }
        }
        Ok(Vec::new())
    }

    async fn execute_action(&self, action: &AgentAction, dry_run: bool) -> Result<()> {
        if dry_run {
            return Ok(());
        }
        if self.cancelled.load(Ordering::SeqCst) {
            bail!("execution aborted by emergency stop");
        }
        let primary = self
            .list_displays()?
            .into_iter()
            .next()
            .context("no display detected on macOS")?;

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
                let pt = primary.to_physical(*point);
                let cmd = match (button, *double) {
                    (MouseButton::Right, _) => format!("rc:{},{}", pt.x, pt.y),
                    (_, true) => format!("dc:{},{}", pt.x, pt.y),
                    _ => format!("c:{},{}", pt.x, pt.y),
                };
                // Prefer `cliclick` when available, otherwise use System Events click at {x, y}.
                if Command::new("cliclick").arg(&cmd).status().is_err() {
                    let script = format!(
                        "tell application \"System Events\" to click at {{{}, {}}}",
                        pt.x, pt.y
                    );
                    let _ = Command::new("osascript").args(["-e", &script]).status()?;
                }
                Ok(())
            }
            AgentAction::TypeText { text } => {
                let escaped = text.replace('\\', "\\\\").replace('"', "\\\"");
                let script =
                    format!("tell application \"System Events\" to keystroke \"{escaped}\"");
                let _ = Command::new("osascript").args(["-e", &script]).status()?;
                Ok(())
            }
            AgentAction::PressHotkey { keys } => {
                if let Some(last) = keys.last() {
                    let mut mods = Vec::new();
                    for k in &keys[..keys.len().saturating_sub(1)] {
                        match k.to_lowercase().as_str() {
                            "cmd" | "meta" | "super" | "win" => mods.push("command down"),
                            "ctrl" | "control" => mods.push("control down"),
                            "alt" | "option" => mods.push("option down"),
                            "shift" => mods.push("shift down"),
                            _ => {}
                        }
                    }
                    let using_clause = if mods.is_empty() {
                        String::new()
                    } else {
                        format!(" using {{{}}}", mods.join(", "))
                    };
                    let script = format!(
                        "tell application \"System Events\" to keystroke \"{last}\"{using_clause}"
                    );
                    let _ = Command::new("osascript").args(["-e", &script]).status()?;
                }
                Ok(())
            }
            AgentAction::OpenApp { app_name } => {
                let _ = Command::new("open").args(["-a", app_name]).status()?;
                Ok(())
            }
            AgentAction::Wait { millis } => {
                std::thread::sleep(Duration::from_millis((*millis).min(30_000)));
                Ok(())
            }
            AgentAction::Move { point } => {
                let pt = primary.to_physical(*point);
                let _ = Command::new("cliclick")
                    .arg(format!("m:{},{}", pt.x, pt.y))
                    .status();
                Ok(())
            }
            AgentAction::Drag { .. }
            | AgentAction::Scroll { .. }
            | AgentAction::Annotate { .. }
            | AgentAction::LookCloser
            | AgentAction::InvokeTool { .. }
            | AgentAction::TakeNote { .. }
            | AgentAction::Remember { .. }
            | AgentAction::Blocked { .. }
            | AgentAction::Finish { .. } => Ok(()),
        }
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
}
