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

/// Native window & display inspection provider
/// (`desktop:list_windows`, `desktop:watch_recent`, `desktop:list_displays`, `desktop:switch_display`).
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
            ToolDescriptor {
                server: "desktop".into(),
                name: "list_displays".into(),
                description: "List all attached displays (id, name, resolution, DPI scale, primary/active/cursor status). Use desktop__switch_display to target another monitor.".into(),
                input_schema: json!({ "type": "object", "properties": {} }),
            },
            ToolDescriptor {
                server: "desktop".into(),
                name: "switch_display".into(),
                description: "Switch the active screen capture and input display to a specific display_id, follow the monitor under the cursor (follow_cursor=true), or reset back to the primary display.".into(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "display_id": {
                            "type": "string",
                            "description": "Display id from desktop__list_displays. Omit or pass 'primary' to reset to the primary display."
                        },
                        "follow_cursor": {
                            "type": "boolean",
                            "default": false,
                            "description": "When true, switch to whichever display currently contains the cursor."
                        }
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
            "list_displays" => {
                let displays = self.platform.list_displays()?;
                let active = self.platform.active_display().ok();
                let cursor = self.platform.display_at_cursor().ok();
                let active_id = active.as_ref().map(|d| d.id.as_str());
                let cursor_id = cursor.as_ref().map(|d| d.id.as_str());

                let mut lines = Vec::with_capacity(displays.len());
                let mut entries = Vec::with_capacity(displays.len());
                for d in &displays {
                    let is_active = active_id == Some(d.id.as_str());
                    let has_cursor = cursor_id == Some(d.id.as_str());
                    let mut tags = Vec::new();
                    if d.is_primary {
                        tags.push("PRIMARY");
                    }
                    if is_active {
                        tags.push("ACTIVE");
                    }
                    if has_cursor {
                        tags.push("CURSOR");
                    }
                    let tag_str = if tags.is_empty() {
                        String::new()
                    } else {
                        format!(" [{}]", tags.join(", "))
                    };
                    lines.push(format!(
                        "- id=\"{}\" | {} | {}x{} | scale {:.0}%{}",
                        d.id,
                        d.name,
                        d.bounds.width,
                        d.bounds.height,
                        d.scale_factor * 100.0,
                        tag_str
                    ));
                    entries.push(json!({
                        "id": d.id,
                        "name": d.name,
                        "width": d.bounds.width,
                        "height": d.bounds.height,
                        "scale_factor": d.scale_factor,
                        "is_primary": d.is_primary,
                        "is_active": is_active,
                        "has_cursor": has_cursor,
                    }));
                }

                Ok(ToolOutput {
                    success: true,
                    message: if lines.is_empty() {
                        "No displays detected".into()
                    } else {
                        format!(
                            "Attached displays ({}):\n{}",
                            displays.len(),
                            lines.join("\n")
                        )
                    },
                    payload: Some(json!({
                        "active_display_id": active_id,
                        "cursor_display_id": cursor_id,
                        "displays": entries,
                    })),
                })
            }
            "switch_display" => {
                let follow_cursor = arguments
                    .get("follow_cursor")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let requested = arguments
                    .get("display_id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty());

                let switch_res = if follow_cursor {
                    let cursor_disp = self.platform.display_at_cursor()?;
                    self.platform.set_active_display(Some(&cursor_disp.id))
                } else if requested.is_none()
                    || requested.is_some_and(|s| s.eq_ignore_ascii_case("primary"))
                {
                    self.platform.set_active_display(None)
                } else {
                    self.platform.set_active_display(requested)
                };

                match switch_res {
                    Ok(switched) => {
                        self.platform.invalidate_frame_cache();
                        Ok(ToolOutput {
                            success: true,
                            message: format!(
                                "Switched active display to '{}' ({}, {}x{}, scale {:.0}%).",
                                switched.id,
                                switched.name,
                                switched.bounds.width,
                                switched.bounds.height,
                                switched.scale_factor * 100.0
                            ),
                            payload: Some(json!({
                                "active_display_id": switched.id,
                                "name": switched.name,
                                "width": switched.bounds.width,
                                "height": switched.bounds.height,
                                "scale_factor": switched.scale_factor,
                                "is_primary": switched.is_primary,
                            })),
                        })
                    }
                    Err(err) => {
                        let available: Vec<String> = self
                            .platform
                            .list_displays()
                            .unwrap_or_default()
                            .into_iter()
                            .map(|d| d.id)
                            .collect();
                        Ok(ToolOutput {
                            success: false,
                            message: format!(
                                "Failed to switch display: {err}. Available display IDs: {}",
                                available.join(", ")
                            ),
                            payload: Some(json!({ "available_display_ids": available })),
                        })
                    }
                }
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

                let active = self.platform.active_display()?;
                // `UiControlInfo.center_x/y` are aligned to `active`'s local physical pixel space;
                // project through `active.bounds` into normalized `[0.0, 1.0]` coordinates.
                let norm = active.to_normalized(PhysicalPoint {
                    x: active.bounds.x.saturating_add(ctrl.center_x),
                    y: active.bounds.y.saturating_add(ctrl.center_y),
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{MockPlatform, UiControlInfo};
    use swoop_vision::{DisplayInfo, ScreenRect};

    fn multi_display_mock() -> Arc<MockPlatform> {
        let mock = Arc::new(MockPlatform::default());
        mock.set_displays(vec![
            DisplayInfo {
                id: "primary-1080p".into(),
                name: "Primary (1920x1080)".into(),
                bounds: ScreenRect {
                    x: 0,
                    y: 0,
                    width: 1920,
                    height: 1080,
                },
                scale_factor: 1.0,
                is_primary: true,
            },
            DisplayInfo {
                id: "left-qhd".into(),
                name: "Left Secondary (2560x1440)".into(),
                bounds: ScreenRect {
                    x: -2560,
                    y: -200,
                    width: 2560,
                    height: 1440,
                },
                scale_factor: 1.5,
                is_primary: false,
            },
        ]);
        mock.set_cursor_display_id(Some("left-qhd".into()));
        mock
    }

    #[tokio::test]
    async fn desktop_display_tools_list_and_switch_monitors() {
        let mock = multi_display_mock();
        let mut registry = ToolRegistry::new();
        register_platform_tools(&mut registry, mock.clone());

        let tools = registry.list_all_tools().await;
        assert!(
            tools
                .iter()
                .any(|t| t.server == "desktop" && t.name == "list_displays")
        );
        assert!(
            tools
                .iter()
                .any(|t| t.server == "desktop" && t.name == "switch_display")
        );

        let listed = registry
            .invoke("desktop", "list_displays", json!({}))
            .await
            .unwrap();
        assert!(listed.success);
        assert!(listed.message.contains("primary-1080p"));
        assert!(listed.message.contains("left-qhd"));
        assert!(listed.message.contains("CURSOR"));

        // Switch via follow_cursor -> selects left-qhd.
        let switched_cursor = registry
            .invoke(
                "desktop",
                "switch_display",
                json!({ "follow_cursor": true }),
            )
            .await
            .unwrap();
        assert!(switched_cursor.success);
        assert_eq!(mock.active_display_id().as_deref(), Some("left-qhd"));

        // Capture now targets the active secondary display.
        let frame = mock.capture_primary().await.unwrap();
        assert_eq!(frame.display.id, "left-qhd");
        assert_eq!(frame.width, 2560);
        assert_eq!(frame.height, 1440);

        // Reset back to primary via "primary".
        let back = registry
            .invoke(
                "desktop",
                "switch_display",
                json!({ "display_id": "primary" }),
            )
            .await
            .unwrap();
        assert!(back.success);
        assert_eq!(mock.active_display_id(), None);
        assert_eq!(mock.active_display().unwrap().id, "primary-1080p");

        // Unknown display returns actionable failure with available IDs.
        let bad = registry
            .invoke(
                "desktop",
                "switch_display",
                json!({ "display_id": "nonexistent" }),
            )
            .await
            .unwrap();
        assert!(!bad.success);
        assert!(bad.message.contains("left-qhd"));
    }

    #[tokio::test]
    async fn uia_click_control_uses_active_display_local_coordinates() {
        let mock = multi_display_mock();
        mock.set_active_display(Some("left-qhd")).unwrap();
        // Control centered exactly at the middle of left-qhd in display-local coordinates.
        mock.set_foreground_controls(vec![UiControlInfo {
            name: "Confirm".into(),
            control_type: "Button".into(),
            center_x: 1280,
            center_y: 720,
            width: 120,
            height: 40,
        }]);

        let mut registry = ToolRegistry::new();
        register_platform_tools(&mut registry, mock.clone());

        let out = registry
            .invoke("uia", "click_control", json!({ "name": "Confirm" }))
            .await
            .unwrap();
        assert!(out.success);

        let actions = mock.recorded_actions();
        assert_eq!(actions.len(), 1);
        match &actions[0] {
            AgentAction::Click { point, .. } => {
                assert!((point.x - (1280.0 / 2559.0)).abs() < 0.001);
                assert!((point.y - (720.0 / 1439.0)).abs() < 0.001);
            }
            other => panic!("expected Click action, got {other:?}"),
        }
    }
}
