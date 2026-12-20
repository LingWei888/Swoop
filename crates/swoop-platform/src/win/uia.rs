//! Optional lightweight Windows UI Automation (UIA) control snapping.
//!
//! Queries the accessible control directly under a model-predicted coordinate and gently snaps
//! to its center only when it is a compact interactive control (never snapping to large containers).

#![allow(unsafe_code)]

use swoop_vision::PhysicalPoint;
use windows::Win32::Foundation::POINT;
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
};
use windows::Win32::UI::Accessibility::{CUIAutomation, IUIAutomation};

/// Result of inspecting the UIA element under a screen coordinate.
#[derive(Debug, Clone)]
pub struct SnappedControl {
    pub center: PhysicalPoint,
    pub name: String,
    pub width: i32,
    pub height: i32,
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
