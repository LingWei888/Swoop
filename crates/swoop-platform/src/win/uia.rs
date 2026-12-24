//! Optional lightweight Windows UI Automation (UIA) control snapping.
//!
//! Queries the accessible control directly under a model-predicted coordinate and gently snaps
//! to its center only when it is a compact interactive control (never snapping to large containers).

#![allow(unsafe_code)]

use crate::UiControlInfo;
use swoop_vision::PhysicalPoint;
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

/// Enumerate named interactive controls inside the foreground window via Windows UI Automation.
pub fn list_foreground_controls(max_items: usize, filter: Option<&str>) -> Vec<UiControlInfo> {
    let limit = max_items.clamp(1, 120);
    let filter_lower = filter
        .map(|s| s.trim().to_lowercase())
        .filter(|s| !s.is_empty());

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
            let w = rect.right - rect.left;
            let h = rect.bottom - rect.top;
            if !(6..=900).contains(&w) || !(6..=260).contains(&h) {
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
                center_x: rect.left + w / 2,
                center_y: rect.top + h / 2,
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
        if w < 8 || h < 8 || w > 360 || h > 110 {
            return None;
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
