//! Optional lightweight Windows UI Automation (UIA) control snapping.
//!
//! Queries the accessible control directly under a model-predicted coordinate and gently snaps
//! to its center only when it is a compact interactive control (never snapping to large containers).

#![allow(unsafe_code)]

use crate::UiControlInfo;
use swoop_vision::{DisplayInfo, PhysicalPoint};
use windows::Win32::Foundation::{HWND, POINT};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
};
use windows::Win32::UI::Accessibility::{
    CUIAutomation, IUIAutomation, TreeScope_Descendants, UIA_ButtonControlTypeId,
    UIA_CheckBoxControlTypeId, UIA_ComboBoxControlTypeId, UIA_EditControlTypeId,
    UIA_HyperlinkControlTypeId, UIA_ListItemControlTypeId, UIA_MenuItemControlTypeId,
    UIA_RadioButtonControlTypeId, UIA_TabItemControlTypeId, UIA_TreeItemControlTypeId,
};
use windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow;

/// Result of inspecting the UIA element under a screen coordinate.
#[derive(Debug, Clone)]
pub struct SnappedControl {
    pub center: PhysicalPoint,
    pub name: String,
    pub width: i32,
    pub height: i32,
}

impl SnappedControl {
    /// Convert this snapped control's center into `display`-local physical pixel coordinates.
    pub fn local_center(&self, display: &DisplayInfo) -> PhysicalPoint {
        PhysicalPoint {
            x: self.center.x.saturating_sub(display.bounds.x),
            y: self.center.y.saturating_sub(display.bounds.y),
        }
    }
}

/// Project a UIA bounding rectangle in virtual desktop coordinates into `display`'s local
/// physical coordinate system (`0..width`, `0..height`), returning `(local_cx, local_cy, w, h)`
/// only when the control's center falls inside `display.bounds`.
pub fn project_rect_to_display_local(
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
    display: &DisplayInfo,
) -> Option<(i32, i32, i32, i32)> {
    let w = right.saturating_sub(left);
    let h = bottom.saturating_sub(top);
    if w <= 0 || h <= 0 {
        return None;
    }
    let cx = left.saturating_add(w / 2);
    let cy = top.saturating_add(h / 2);
    let disp_right = display.bounds.x.saturating_add(display.bounds.width as i32);
    let disp_bottom = display
        .bounds
        .y
        .saturating_add(display.bounds.height as i32);
    if cx < display.bounds.x || cx >= disp_right || cy < display.bounds.y || cy >= disp_bottom {
        return None;
    }
    Some((
        cx.saturating_sub(display.bounds.x),
        cy.saturating_sub(display.bounds.y),
        w,
        h,
    ))
}

/// Enumerate named interactive controls inside the foreground window via Windows UI Automation.
pub fn list_foreground_controls(max_items: usize, filter: Option<&str>) -> Vec<UiControlInfo> {
    list_foreground_controls_on_display(max_items, filter, None)
}

/// Enumerate named interactive controls inside the foreground window, optionally filtering and
/// projecting each control's center into `display`'s local coordinate system (`0..width`, `0..height`).
pub fn list_foreground_controls_on_display(
    max_items: usize,
    filter: Option<&str>,
    display: Option<&DisplayInfo>,
) -> Vec<UiControlInfo> {
    let limit = max_items.clamp(1, 120);
    let filter_lower = filter
        .map(|s| s.trim().to_lowercase())
        .filter(|s| !s.is_empty());
    let scale = display.map_or(1.0, |d| d.scale_factor.max(1.0));
    let max_w = (900.0 * scale).round() as i32;
    let max_h = (260.0 * scale).round() as i32;

    // SAFETY: Standard COM UIA tree walk bounded by `limit` and interactive control types.
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let hwnd = GetForegroundWindow();
        if hwnd == HWND::default() {
            return Vec::new();
        }
        let Ok(uia): Result<IUIAutomation, _> =
            CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER)
        else {
            return Vec::new();
        };
        let Ok(root) = uia.ElementFromHandle(hwnd) else {
            return Vec::new();
        };
        let Ok(cond) = uia.CreateTrueCondition() else {
            return Vec::new();
        };
        let Ok(found) = root.FindAll(TreeScope_Descendants, &cond) else {
            return Vec::new();
        };
        let total = found.Length().unwrap_or(0).min(600);
        let mut out = Vec::new();
        for i in 0..total {
            if out.len() >= limit {
                break;
            }
            let Ok(elem) = found.GetElement(i) else {
                continue;
            };
            if elem.CurrentIsOffscreen().ok().is_some_and(|b| b.as_bool()) {
                continue;
            }
            let Ok(ct) = elem.CurrentControlType() else {
                continue;
            };
            #[allow(non_upper_case_globals)]
            let ct_label = match ct {
                UIA_ButtonControlTypeId => "Button",
                UIA_EditControlTypeId => "Edit",
                UIA_MenuItemControlTypeId => "MenuItem",
                UIA_TabItemControlTypeId => "TabItem",
                UIA_HyperlinkControlTypeId => "Hyperlink",
                UIA_CheckBoxControlTypeId => "CheckBox",
                UIA_RadioButtonControlTypeId => "RadioButton",
                UIA_ComboBoxControlTypeId => "ComboBox",
                UIA_ListItemControlTypeId => "ListItem",
                UIA_TreeItemControlTypeId => "TreeItem",
                _ => continue,
            };
            let Ok(rect) = elem.CurrentBoundingRectangle() else {
                continue;
            };
            let (center_x, center_y, w, h) = if let Some(disp) = display {
                let Some(projected) = project_rect_to_display_local(
                    rect.left,
                    rect.top,
                    rect.right,
                    rect.bottom,
                    disp,
                ) else {
                    continue;
                };
                projected
            } else {
                let w = rect.right - rect.left;
                let h = rect.bottom - rect.top;
                (rect.left + w / 2, rect.top + h / 2, w, h)
            };
            if !(6..=max_w).contains(&w) || !(6..=max_h).contains(&h) {
                continue;
            }
            let name = elem
                .CurrentName()
                .ok()
                .map(|b| String::from_utf16_lossy(&b).trim().to_string())
                .unwrap_or_default();
            if name.is_empty() {
                continue;
            }
            if let Some(ref flt) = filter_lower
                && !name.to_lowercase().contains(flt)
                && !ct_label.to_lowercase().contains(flt)
            {
                continue;
            }
            out.push(UiControlInfo {
                name,
                control_type: ct_label.to_string(),
                center_x,
                center_y,
                width: w,
                height: h,
            });
        }
        out
    }
}

/// Query UIA at `point` and return the control's center if it is a small interactive element
/// whose center lies within `max_snap_px` of `point`.
pub fn snap_to_control_center(point: PhysicalPoint, max_snap_px: i32) -> Option<SnappedControl> {
    snap_to_control_center_inner(point, None, max_snap_px)
}

/// Query UIA at virtual-desktop `point` and return the control's center only if it is a compact
/// interactive control whose center lies within `max_snap_px` of `point` and inside `display.bounds`.
pub fn snap_to_control_center_on_display(
    point: PhysicalPoint,
    display: &DisplayInfo,
    max_snap_px: i32,
) -> Option<SnappedControl> {
    snap_to_control_center_inner(point, Some(display), max_snap_px)
}

fn snap_to_control_center_inner(
    point: PhysicalPoint,
    display: Option<&DisplayInfo>,
    max_snap_px: i32,
) -> Option<SnappedControl> {
    let scale = display.map_or(1.0, |d| d.scale_factor.max(1.0));
    let max_w = (360.0 * scale).round() as i32;
    let max_h = (110.0 * scale).round() as i32;

    // SAFETY: Standard COM UIA lookup on the calling thread.
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let uia: IUIAutomation =
            CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER).ok()?;
        let elem = uia
            .ElementFromPoint(POINT {
                x: point.x,
                y: point.y,
            })
            .ok()?;
        let rect = elem.CurrentBoundingRectangle().ok()?;
        let w = rect.right - rect.left;
        let h = rect.bottom - rect.top;

        // Ignore degenerate or oversized container panels so vision clicks stay faithful.
        if w < 8 || h < 8 || w > max_w || h > max_h {
            return None;
        }

        if let Some(disp) = display {
            project_rect_to_display_local(rect.left, rect.top, rect.right, rect.bottom, disp)?;
        }

        let cx = rect.left + w / 2;
        let cy = rect.top + h / 2;
        if (cx - point.x).abs() > max_snap_px || (cy - point.y).abs() > max_snap_px {
            return None;
        }

        let name = elem
            .CurrentName()
            .ok()
            .map(|b| String::from_utf16_lossy(&b))
            .unwrap_or_default();

        Some(SnappedControl {
            center: PhysicalPoint { x: cx, y: cy },
            name,
            width: w,
            height: h,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use swoop_vision::ScreenRect;

    #[test]
    fn projects_uia_control_bounds_into_negative_offset_display_local_space() {
        let secondary = DisplayInfo {
            id: "left-neg".into(),
            name: "Left Secondary".into(),
            bounds: ScreenRect {
                x: -1920,
                y: -200,
                width: 1920,
                height: 1080,
            },
            scale_factor: 1.5,
            is_primary: false,
        };

        // Button located on the negative-offset secondary display.
        let projected = project_rect_to_display_local(-1520, -100, -1420, -60, &secondary).unwrap();
        assert_eq!(projected, (450, 120, 100, 40));

        // SnappedControl::local_center aligns identically to active display local coords.
        let snapped = SnappedControl {
            center: PhysicalPoint { x: -1470, y: -80 },
            name: "Submit".into(),
            width: 100,
            height: 40,
        };
        assert_eq!(
            snapped.local_center(&secondary),
            PhysicalPoint { x: 450, y: 120 }
        );

        // Control on primary monitor is excluded when secondary monitor is active.
        assert!(project_rect_to_display_local(100, 100, 200, 140, &secondary).is_none());
    }
}
