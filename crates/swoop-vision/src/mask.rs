//! Pre-upload privacy masking: blacks out sensitive windows (password managers, banking portals,
//! private/incognito sessions) directly in `RawBgra` frames before JPEG encoding or upload.

use crate::{FrameFormat, ScreenFrame, ScreenRect};
use serde::{Deserialize, Serialize};

/// A visible OS window's geometry and identity used for privacy masking.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowRegion {
    pub process_name: String,
    pub title: String,
    pub bounds: ScreenRect,
}

/// Configuration controlling which windows are automatically masked out of screenshots.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PrivacyMaskConfig {
    pub enabled: bool,
    /// Lowercase process basenames whose window rectangles are always blacked out.
    pub sensitive_processes: Vec<String>,
    /// Case-insensitive title substrings triggering black-box masking.
    pub sensitive_title_keywords: Vec<String>,
}

impl Default for PrivacyMaskConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            sensitive_processes: vec![
                "1password.exe".into(),
                "bitwarden.exe".into(),
                "keepass.exe".into(),
                "keepassxc.exe".into(),
            ],
            sensitive_title_keywords: vec![
                "incognito".into(),
                "inprivate".into(),
                "无痕".into(),
                "网银".into(),
                "银行".into(),
                "password".into(),
                "secret".into(),
            ],
        }
    }
}

impl PrivacyMaskConfig {
    /// Returns true if `win` matches any sensitive process or title rule.
    pub fn should_mask(&self, win: &WindowRegion) -> bool {
        if !self.enabled {
            return false;
        }
        let proc_lower = win.process_name.to_lowercase();
        if self
            .sensitive_processes
            .iter()
            .any(|p| p.eq_ignore_ascii_case(&proc_lower))
        {
            return true;
        }
        let title_lower = win.title.to_lowercase();
        self.sensitive_title_keywords
            .iter()
            .any(|kw| title_lower.contains(&kw.to_lowercase()))
    }
}

/// Summary of privacy masks applied to a single screen frame.
#[derive(Debug, Clone, Default)]
pub struct MaskReport {
    pub masked_windows: Vec<String>,
    pub masked_pixels: u64,
}

/// Paint opaque privacy black boxes over every sensitive window intersecting `frame`.
pub fn apply_privacy_masks(
    frame: &mut ScreenFrame,
    windows: &[WindowRegion],
    config: &PrivacyMaskConfig,
) -> MaskReport {
    let mut report = MaskReport::default();
    if !config.enabled || frame.format != FrameFormat::RawBgra || frame.bytes.is_empty() {
        return report;
    }

    let disp = frame.display.bounds;
    let fw = frame.width as i32;
    let fh = frame.height as i32;
    let stride = (frame.width as usize) * 4;
    if frame.bytes.len() < stride * (frame.height as usize) {
        return report;
    }

    for win in windows {
        if !config.should_mask(win) {
            continue;
        }
        let left = (win.bounds.x - disp.x).clamp(0, fw);
        let top = (win.bounds.y - disp.y).clamp(0, fh);
        let right = (win.bounds.x + win.bounds.width as i32 - disp.x).clamp(0, fw);
        let bottom = (win.bounds.y + win.bounds.height as i32 - disp.y).clamp(0, fh);

        if right <= left || bottom <= top {
            continue;
        }

        for y in top..bottom {
            let row_start = (y as usize) * stride + (left as usize) * 4;
            let row_end = (y as usize) * stride + (right as usize) * 4;
            for px in frame.bytes[row_start..row_end].as_chunks_mut::<4>().0 {
                px[0] = 16; // B
                px[1] = 12; // G
                px[2] = 12; // R
                px[3] = 255; // A
            }
        }

        report.masked_pixels += ((right - left) as u64) * ((bottom - top) as u64);
        report
            .masked_windows
            .push(format!("[{}] {}", win.process_name, win.title));
    }

    report
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::DisplayInfo;

    #[test]
    fn blacks_out_sensitive_window_while_preserving_normal_screen_pixels() {
        let (w, h) = (200u32, 200u32);
        let mut frame = ScreenFrame {
            display: DisplayInfo {
                id: "p".into(),
                name: "Primary".into(),
                bounds: ScreenRect {
                    x: 0,
                    y: 0,
                    width: w,
                    height: h,
                },
                scale_factor: 1.0,
                is_primary: true,
            },
            width: w,
            height: h,
            bytes: vec![220u8; (w * h * 4) as usize],
            format: FrameFormat::RawBgra,
        };

        let windows = vec![
            WindowRegion {
                process_name: "1Password.exe".into(),
                title: "My Vault".into(),
                bounds: ScreenRect {
                    x: 20,
                    y: 20,
                    width: 60,
                    height: 50,
                },
            },
            WindowRegion {
                process_name: "notepad.exe".into(),
                title: "Notes.txt".into(),
                bounds: ScreenRect {
                    x: 100,
                    y: 100,
                    width: 80,
                    height: 80,
                },
            },
        ];

        let report = apply_privacy_masks(&mut frame, &windows, &PrivacyMaskConfig::default());
        assert_eq!(report.masked_windows.len(), 1);
        assert_eq!(report.masked_pixels, 60 * 50);

        // Pixel inside 1Password is blacked out
        let inside = ((30 * w + 30) * 4) as usize;
        assert_eq!(&frame.bytes[inside..inside + 4], &[16, 12, 12, 255]);

        // Pixel inside Notepad remains untouched
        let outside = ((120 * w + 120) * 4) as usize;
        assert_eq!(&frame.bytes[outside..outside + 4], &[220, 220, 220, 220]);
    }
}
