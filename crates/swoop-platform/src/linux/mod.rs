//! Linux platform backend supporting both Wayland (`grim` / `ydotool`) and X11 (`xrandr` / `scrot` / `xdotool`).

#![cfg(target_os = "linux")]

use crate::{ForegroundWindow, PlatformBackend};
use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use swoop_tools::{AgentAction, MouseButton};
use swoop_vision::{DisplayInfo, FrameFormat, ScreenFrame, ScreenRect, WindowRegion};

/// Native Linux (Wayland / X11) backend implementing [`PlatformBackend`].
#[derive(Default)]
pub struct LinuxPlatform {
    cancelled: AtomicBool,
}

impl LinuxPlatform {
    pub fn new() -> Self {
        Self::default()
    }

    fn is_wayland() -> bool {
        std::env::var("WAYLAND_DISPLAY")
            .map(|v| !v.is_empty())
            .unwrap_or(false)
    }
}

#[async_trait]
impl PlatformBackend for LinuxPlatform {
    fn list_displays(&self) -> Result<Vec<DisplayInfo>> {
        let mut displays = Vec::new();
        if let Ok(out) = Command::new("xrandr").arg("--current").output()
            && out.status.success()
        {
            let text = String::from_utf8_lossy(&out.stdout);
            for line in text.lines() {
                if !line.contains(" connected ") {
                    continue;
                }
                let name = line.split_whitespace().next().unwrap_or("Display");
                let is_primary = line.contains(" primary ");
                for token in line.split_whitespace() {
                    if let Some((wh, xy)) = token.split_once('+')
                        && let Some((w_s, h_s)) = wh.split_once('x')
                        && let Some((x_s, y_s)) = xy.split_once('+')
                        && let (Ok(w), Ok(h), Ok(x), Ok(y)) = (
                            w_s.parse::<u32>(),
                            h_s.parse::<u32>(),
                            x_s.parse::<i32>(),
                            y_s.parse::<i32>(),
                        )
                    {
                        displays.push(DisplayInfo {
                            id: format!("linux-{name}"),
                            name: format!("{name} ({w}x{h})"),
                            bounds: ScreenRect {
                                x,
                                y,
                                width: w,
                                height: h,
                            },
                            scale_factor: 1.0,
                            is_primary,
                        });
                        break;
                    }
                }
            }
        }

        if displays.is_empty() {
            displays.push(DisplayInfo {
                id: "linux-primary".into(),
                name: "Linux Primary (1920x1080)".into(),
                bounds: ScreenRect {
                    x: 0,
                    y: 0,
                    width: 1920,
                    height: 1080,
                },
                scale_factor: 1.0,
                is_primary: true,
            });
        }
        displays.sort_by_key(|d| (!d.is_primary, d.bounds.x, d.bounds.y));
        Ok(displays)
    }

    async fn capture_primary(&self) -> Result<ScreenFrame> {
        let primary = self
            .list_displays()?
            .into_iter()
            .next()
            .context("no display detected on Linux")?;
        let tmp = std::env::temp_dir().join(format!("swoop-linux-{}.png", std::process::id()));

        let ok = if Self::is_wayland() {
            Command::new("grim")
                .arg(&tmp)
                .status()
                .map(|s| s.success())
                .unwrap_or(false)
        } else {
            Command::new("scrot")
                .args(["-o"])
                .arg(&tmp)
                .status()
                .map(|s| s.success())
                .unwrap_or(false)
                || Command::new("import")
                    .args(["-window", "root"])
                    .arg(&tmp)
                    .status()
                    .map(|s| s.success())
                    .unwrap_or(false)
        };

        if !ok {
            bail!(
                "Linux screenshot capture failed (install `grim` on Wayland or `scrot`/`imagemagick` on X11)"
            );
        }

        let bytes = std::fs::read(&tmp).context("read Linux screenshot file")?;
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
        let title = Command::new("xdotool")
            .args(["getactivewindow", "getwindowname"])
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .filter(|s| !s.is_empty());

        let process_name = Command::new("xdotool")
            .args(["getactivewindow", "getwindowpid"])
            .output()
            .ok()
            .filter(|o| o.status.success())
            .and_then(|o| {
                let pid = String::from_utf8_lossy(&o.stdout).trim().to_string();
                std::fs::read_to_string(format!("/proc/{pid}/comm"))
                    .ok()
                    .map(|s| s.trim().to_string())
            });

        Ok(ForegroundWindow {
            process_name,
            title,
            is_elevated: false,
        })
    }

    fn list_visible_windows(&self) -> Result<Vec<WindowRegion>> {
        let mut out = Vec::new();
        if let Ok(resp) = Command::new("wmctrl").args(["-lGp"]).output()
            && resp.status.success()
        {
            for line in String::from_utf8_lossy(&resp.stdout).lines() {
                let parts: Vec<&str> = line.split_whitespace().collect();
                if parts.len() >= 9
                    && let (Ok(x), Ok(y), Ok(w), Ok(h)) = (
                        parts[3].parse::<i32>(),
                        parts[4].parse::<i32>(),
                        parts[5].parse::<u32>(),
                        parts[6].parse::<u32>(),
                    )
                {
                    let pid = parts[2];
                    let proc_name = std::fs::read_to_string(format!("/proc/{pid}/comm"))
                        .map(|s| s.trim().to_string())
                        .unwrap_or_default();
                    let title = parts[8..].join(" ");
                    out.push(WindowRegion {
                        process_name: proc_name,
                        title,
                        bounds: ScreenRect {
                            x,
                            y,
                            width: w,
                            height: h,
                        },
                    });
                }
            }
        }
        Ok(out)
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
            .context("no display detected on Linux")?;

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
                let btn = match button {
                    MouseButton::Left => "1",
                    MouseButton::Middle => "2",
                    MouseButton::Right => "3",
                };
                let mut cmd = Command::new("xdotool");
                cmd.args(["mousemove", &pt.x.to_string(), &pt.y.to_string(), "click"]);
                if *double {
                    cmd.args(["--repeat", "2"]);
                }
                cmd.arg(btn);
                let _ = cmd.status().context("run xdotool click")?;
                Ok(())
            }
            AgentAction::Drag { from, to } => {
                let p1 = primary.to_physical(*from);
                let p2 = primary.to_physical(*to);
                let _ = Command::new("xdotool")
                    .args([
                        "mousemove",
                        &p1.x.to_string(),
                        &p1.y.to_string(),
                        "mousedown",
                        "1",
                        "mousemove",
                        &p2.x.to_string(),
                        &p2.y.to_string(),
                        "mouseup",
                        "1",
                    ])
                    .status()
                    .context("run xdotool drag")?;
                Ok(())
            }
            AgentAction::Scroll { point, delta_y, .. } => {
                let pt = primary.to_physical(*point);
                let wheel_btn = if *delta_y >= 0 { "4" } else { "5" };
                let _ = Command::new("xdotool")
                    .args([
                        "mousemove",
                        &pt.x.to_string(),
                        &pt.y.to_string(),
                        "click",
                        wheel_btn,
                    ])
                    .status()?;
                Ok(())
            }
            AgentAction::TypeText { text } => {
                let _ = Command::new("xdotool")
                    .args(["type", "--clearmodifiers", text])
                    .status()
                    .context("run xdotool type")?;
                Ok(())
            }
            AgentAction::PressHotkey { keys } => {
                let combo = keys.join("+");
                let _ = Command::new("xdotool")
                    .args(["key", &combo])
                    .status()
                    .context("run xdotool key")?;
                Ok(())
            }
            AgentAction::OpenApp { app_name } => {
                let _ = Command::new("gtk-launch").arg(app_name).status();
                Ok(())
            }
            AgentAction::Wait { millis } => {
                std::thread::sleep(Duration::from_millis((*millis).min(30_000)));
                Ok(())
            }
            AgentAction::Move { point } => {
                let pt = primary.to_physical(*point);
                let _ = Command::new("xdotool")
                    .args(["mousemove", &pt.x.to_string(), &pt.y.to_string()])
                    .status();
                Ok(())
            }
            AgentAction::Annotate { .. }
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
