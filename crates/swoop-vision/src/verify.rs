//! Pre-action local visual verification: detects unexpected popups or UI shifts right before clicking.

use crate::{FrameFormat, NormalizedPoint, ScreenFrame};

/// Outcome of comparing a pre-click target neighborhood against a fresh desktop frame.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum VerificationOutcome {
    /// Target neighborhood still matches the planning screenshot (`similarity` in `[0.0, 1.0]`).
    Unchanged { similarity: f32 },
    /// Target neighborhood shifted or was covered (e.g. sudden dialog/toast); abort step and re-plan.
    Changed { similarity: f32 },
    /// Raw BGRA bytes were unavailable (e.g. offline mock frame); skip pixel verification.
    Skipped,
}

/// Compact BGRA snapshot of a square region around a planned click coordinate.
#[derive(Debug, Clone)]
pub struct PatchSnapshot {
    pub left: u32,
    pub top: u32,
    pub width: u32,
    pub height: u32,
    pub bgra: Vec<u8>,
}

impl PatchSnapshot {
    /// Extract a `(2*radius) x (2*radius)` local patch around `point` from a `RawBgra` frame.
    pub fn capture(frame: &ScreenFrame, point: NormalizedPoint, radius: u32) -> Option<Self> {
        if frame.format != FrameFormat::RawBgra
            || frame.bytes.is_empty()
            || frame.width == 0
            || frame.height == 0
        {
            return None;
        }
        let expected = (frame.width as usize) * (frame.height as usize) * 4;
        if frame.bytes.len() < expected {
            return None;
        }

        let cx = ((point.x.clamp(0.0, 1.0)) * frame.width.saturating_sub(1) as f32).round() as u32;
        let cy = ((point.y.clamp(0.0, 1.0)) * frame.height.saturating_sub(1) as f32).round() as u32;

        let left = cx.saturating_sub(radius);
        let top = cy.saturating_sub(radius);
        let right = (cx + radius).min(frame.width);
        let bottom = (cy + radius).min(frame.height);
        let w = right.saturating_sub(left);
        let h = bottom.saturating_sub(top);
        if w == 0 || h == 0 {
            return None;
        }

        let mut bgra = Vec::with_capacity((w * h * 4) as usize);
        let stride = (frame.width as usize) * 4;
        for y in top..bottom {
            let row_start = (y as usize) * stride + (left as usize) * 4;
            let row_end = row_start + (w as usize) * 4;
            bgra.extend_from_slice(&frame.bytes[row_start..row_end]);
        }

        Some(Self {
            left,
            top,
            width: w,
            height: h,
            bgra,
        })
    }

    /// Compare this saved patch against the same coordinates in `current` frame.
    /// `min_similarity` (e.g. `0.90`) controls how tightly the pixels must still agree.
    pub fn verify_against(
        &self,
        current: &ScreenFrame,
        min_similarity: f32,
    ) -> VerificationOutcome {
        if current.format != FrameFormat::RawBgra
            || current.bytes.is_empty()
            || self.left + self.width > current.width
            || self.top + self.height > current.height
        {
            return VerificationOutcome::Skipped;
        }

        let stride = (current.width as usize) * 4;
        let mut diff_sum: u64 = 0;
        let mut channel_count: u64 = 0;

        for row in 0..self.height as usize {
            let cur_off = ((self.top as usize) + row) * stride + (self.left as usize) * 4;
            let pat_off = row * (self.width as usize) * 4;
            let cur_row = &current.bytes[cur_off..cur_off + (self.width as usize) * 4];
            let pat_row = &self.bgra[pat_off..pat_off + (self.width as usize) * 4];

            for (c_px, p_px) in cur_row.chunks_exact(4).zip(pat_row.chunks_exact(4)) {
                diff_sum += u64::from(c_px[0].abs_diff(p_px[0]))
                    + u64::from(c_px[1].abs_diff(p_px[1]))
                    + u64::from(c_px[2].abs_diff(p_px[2]));
                channel_count += 3;
            }
        }

        if channel_count == 0 {
            return VerificationOutcome::Skipped;
        }
        let mean_diff = (diff_sum as f64) / (channel_count as f64);
        let similarity = (1.0 - (mean_diff / 255.0)).clamp(0.0, 1.0) as f32;
        if similarity >= min_similarity {
            VerificationOutcome::Unchanged { similarity }
        } else {
            VerificationOutcome::Changed { similarity }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{DisplayInfo, ScreenRect};

    fn solid_frame(w: u32, h: u32, bgr: [u8; 3]) -> ScreenFrame {
        let mut bytes = Vec::with_capacity((w * h * 4) as usize);
        for _ in 0..(w * h) {
            bytes.extend_from_slice(&[bgr[0], bgr[1], bgr[2], 255]);
        }
        ScreenFrame {
            display: DisplayInfo {
                id: "t".into(),
                name: "Test".into(),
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
            bytes,
            format: FrameFormat::RawBgra,
        }
    }

    #[test]
    fn detects_unchanged_vs_popup_covered_target() {
        let f1 = solid_frame(200, 200, [40, 80, 120]);
        let patch = PatchSnapshot::capture(&f1, NormalizedPoint { x: 0.5, y: 0.5 }, 20).unwrap();

        assert!(matches!(
            patch.verify_against(&f1, 0.92),
            VerificationOutcome::Unchanged { similarity } if similarity > 0.99
        ));

        let f2 = solid_frame(200, 200, [240, 240, 240]);
        assert!(matches!(
            patch.verify_against(&f2, 0.92),
            VerificationOutcome::Changed { similarity } if similarity < 0.5
        ));
    }
}
