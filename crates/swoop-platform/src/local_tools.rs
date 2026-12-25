//! Platform-backed local tools (`desktop` window inspection + `uia` control discovery & exact click)
//! wired into [`ToolRegistry`] without ever mixing raw physical pixel coordinates into the model's
//! screenshot coordinate space.

use crate::PlatformBackend;
use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use serde_json::{Value, json};
use std::sync::Arc;
use swoop_tools::{
    AgentAction, MouseButton, ToolDescriptor, ToolOutput, ToolProvider, ToolRegistry,
};
use swoop_vision::PhysicalPoint;

/// Register platform-native local tools (`desktop` and `uia`) backed by `platform`.
pub fn register_platform_tools(registry: &mut ToolRegistry, platform: Arc<dyn PlatformBackend>) {
    registry.register(
        "desktop",
        Arc::new(DesktopWindowProvider::new(platform.clone())),
    );
    registry.register("uia", Arc::new(UiaControlProvider::new(platform)));
}

/// Native window inspection provider (`desktop:list_windows`, `desktop:watch_recent`).
pub struct DesktopWindowProvider {
    platform: Arc<dyn PlatformBackend>,
}

impl DesktopWindowProvider {
    pub fn new(platform: Arc<dyn PlatformBackend>) -> Self {
        Self { platform }
    }
}

#[async_trait]
impl ToolProvider for DesktopWindowProvider {
    async fn list_tools(&self) -> Result<Vec<ToolDescriptor>> {
        Ok(vec![
            ToolDescriptor {
                server: "desktop".into(),
                name: "list_windows".into(),
                description: "List currently open top-level desktop windows (process name and title only) to check whether an app is already open behind other windows".into(),
                input_schema: json!({ "type": "object", "properties": {} }),
            },
            ToolDescriptor {
                server: "desktop".into(),
                name: "watch_recent".into(),
                description: "Inspect brief localized popups, toasts, or notifications that flashed on screen within the last 20 seconds".into(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "seconds": { "type": "integer", "default": 20 }
                    }
                }),
            },
        ])
    }

    async fn call_tool(&self, tool_name: &str, arguments: Value) -> Result<ToolOutput> {
        match tool_name {
            "watch_recent" => {
                let secs = arguments
                    .get("seconds")
                    .and_then(Value::as_u64)
                    .unwrap_or(20)
                    .clamp(1, 20);
                let popups = self.platform.recent_transient_popups(secs);
                let msg = if popups.is_empty() {
                    format!("No transient popups or toasts recorded in the last {secs}s.")
                } else {
                    let lines: Vec<String> = popups
                        .iter()
                        .rev()
                        .take(10)
                        .map(|p| {
                            format!(
                                "{:.1}s ago ({:.1}% screen area)",
                                p.seconds_ago, p.changed_pct
                            )
                        })
                        .collect();
                    format!(
                        "Recorded {} transient popup/region change(s) in last {secs}s:\n{}",
                        popups.len(),
                        lines.join("\n")
                    )
                };
                Ok(ToolOutput {
                    success: true,
                    message: msg,
                    payload: Some(json!({ "events": popups })),
                })
            }
            "list_windows" => {
                let windows = self.platform.list_visible_windows()?;
                // Deliberately omit raw physical pixel bounds so the model never mixes them with
                // screenshot pixel coordinates!
                let summary_lines: Vec<String> = windows
                    .iter()
                    .take(25)
                    .map(|w| format!("[{}] {}", w.process_name, w.title))
                    .collect();
                Ok(ToolOutput {
                    success: true,
                    message: if summary_lines.is_empty() {
                        "No visible windows reported".into()
                    } else {
                        format!(
                            "Visible windows ({}):\n{}",
                            windows.len(),
                            summary_lines.join("\n")
                        )
                    },
                    payload: Some(json!({ "count": windows.len() })),
                })
            }
            other => bail!("unknown desktop tool '{other}'"),
        }
    }
}

/// Native UIA control discovery & name-based exact click provider (`uia:list_controls`, `uia:click_control`).
/// Never leaks conflicting physical pixel numbers to the model — `click_control` converts the live
/// UIA bounding center directly into display-normalized coordinates with 0 px scale error.
pub struct UiaControlProvider {
    platform: Arc<dyn PlatformBackend>,
}

impl UiaControlProvider {
    pub fn new(platform: Arc<dyn PlatformBackend>) -> Self {
        Self { platform }
    }
}

#[async_trait]
impl ToolProvider for UiaControlProvider {
    async fn list_tools(&self) -> Result<Vec<ToolDescriptor>> {
        Ok(vec![
            ToolDescriptor {
                server: "uia".into(),
                name: "list_controls".into(),
                description: "List named interactive UIA controls (buttons, tabs, edits, menus) in the foreground window. Use uia__click_control with a listed name to click it with exact accuracy.".into(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "filter": { "type": "string", "description": "Optional substring to filter control names or types" },
                        "max_items": { "type": "integer", "default": 35 }
                    }
                }),
            },
            ToolDescriptor {
                server: "uia".into(),
                name: "click_control".into(),
                description: "Click a named interactive UIA control in the foreground window by its exact or partial name (0 px coordinate error across any DPI/resolution).".into(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "name": { "type": "string", "description": "Control name (from uia__list_controls or visible label)" },
                        "control_type": { "type": "string", "description": "Optional control type filter (Button, TabItem, Edit, MenuItem, Hyperlink)" },
                        "double": { "type": "boolean", "default": false }
                    },
                    "required": ["name"]
                }),
            },
        ])
    }

    async fn call_tool(&self, tool_name: &str, arguments: Value) -> Result<ToolOutput> {
        match tool_name {
            "list_controls" => {
                let filter = arguments
                    .get("filter")
                    .and_then(Value::as_str)
                    .map(ToString::to_string);
                let max_items = arguments
                    .get("max_items")
                    .and_then(Value::as_u64)
                    .unwrap_or(35)
                    .clamp(1, 80) as usize;
                let platform = self.platform.clone();
                let controls = tokio::task::spawn_blocking(move || {
                    platform.list_foreground_controls(max_items, filter.as_deref())
                })
                .await
                .unwrap_or_default();
                let lines: Vec<String> = controls
                    .iter()
                    .map(|c| format!("[{}] \"{}\"", c.control_type, c.name))
                    .collect();
                Ok(ToolOutput {
                    success: true,
                    message: if lines.is_empty() {
                        "No matching UIA controls found in foreground window; use visual click(x, y) on the screenshot instead.".into()
                    } else {
                        format!(
                            "Foreground UIA controls ({}) — call uia__click_control with `name` to click any of these cleanly:\n{}",
                            controls.len(),
                            lines.join("\n")
                        )
                    },
                    payload: Some(json!({ "count": controls.len() })),
                })
            }
            "click_control" => {
                let wanted = arguments
                    .get("name")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .context("click_control missing 'name'")?;
                let wanted_type = arguments
                    .get("control_type")
                    .and_then(Value::as_str)
                    .map(|s| s.trim().to_lowercase())
                    .filter(|s| !s.is_empty());
                let double = arguments
                    .get("double")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);

                let platform_for_uia = self.platform.clone();
                let wanted_owned = wanted.to_string();
                let controls = tokio::task::spawn_blocking(move || {
                    platform_for_uia.list_foreground_controls(80, Some(&wanted_owned))
                })
                .await
                .unwrap_or_default();
                let wanted_lower = wanted.to_lowercase();
                // Prefer exact name match, then substring match, respecting optional control_type.
                let matched = controls
                    .iter()
                    .filter(|c| {
                        wanted_type
                            .as_ref()
                            .is_none_or(|t| c.control_type.to_lowercase() == *t)
                    })
                    .find(|c| c.name.eq_ignore_ascii_case(wanted))
                    .or_else(|| {
                        controls
                            .iter()
                            .filter(|c| {
                                wanted_type
                                    .as_ref()
                                    .is_none_or(|t| c.control_type.to_lowercase() == *t)
                            })
                            .find(|c| c.name.to_lowercase().contains(&wanted_lower))
                    })
                    .cloned();

                let Some(ctrl) = matched else {
                    return Ok(ToolOutput {
                        success: false,
                        message: format!(
                            "No foreground UIA control matched name '{wanted}'. Inspect the newest screenshot and click visually instead."
                        ),
                        payload: None,
                    });
                };

                let displays = self.platform.list_displays()?;
                let primary = displays
                    .into_iter()
                    .next()
                    .context("no primary display available")?;
                let norm = primary.to_normalized(PhysicalPoint {
                    x: ctrl.center_x,
                    y: ctrl.center_y,
                });
                let click_action = AgentAction::Click {
                    point: norm,
                    button: MouseButton::Left,
                    double,
                };
                let target = self.platform.input_target()?;
                let guard = || !self.platform.is_cancelled();
                self.platform
                    .execute_checked(&click_action, &target, &guard)
                    .await?;
                self.platform.invalidate_frame_cache();

                Ok(ToolOutput {
                    success: true,
                    message: format!(
                        "Clicked UIA [{}] \"{}\" at exact control center.",
                        ctrl.control_type, ctrl.name
                    ),
                    payload: Some(json!({
                        "control_type": ctrl.control_type,
                        "name": ctrl.name
                    })),
                })
            }
            other => bail!("unknown uia tool '{other}'"),
        }
    }
}
