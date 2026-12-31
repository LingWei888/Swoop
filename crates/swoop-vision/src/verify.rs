//! Pre-action local visual verification: detects unexpected popups or UI shifts right before clicking.

use crate::{NormalizedPoint, ScreenFrame};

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
        if !frame.is_raw() || radius == 0 {
            return None;
        }

        let cx = ((point.x.clamp(0.0, 1.0)) * frame.width.saturating_sub(1) as f32).round() as u32;
        let cy = ((point.y.clamp(0.0, 1.0)) * frame.height.saturating_sub(1) as f32).round() as u32;

        let left = cx.saturating_sub(radius);
        let top = cy.saturating_sub(radius);
        let right = cx.saturating_add(radius).min(frame.width);
        let bottom = cy.saturating_add(radius).min(frame.height);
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

    /// Count materially changed pixels at full density. This preserves small
    /// highlights and carets that average similarity intentionally tolerates.
    pub fn changed_pixels(&self, current: &ScreenFrame) -> Option<usize> {
        if !self.fits(current) {
            return None;
        }
        let mut changed = 0;
        for row in 0..self.height as usize {
            let offset =
                ((self.top as usize + row) * current.width as usize + self.left as usize) * 4;
            let n = self.width as usize * 4;
            for (a, b) in current.bytes[offset..offset + n]
                .as_chunks::<4>()
                .0
                .iter()
                .zip(self.bgra[row * n..row * n + n].as_chunks::<4>().0.iter())
            {
                let d = (0..3).map(|i| u16::from(a[i].abs_diff(b[i]))).sum::<u16>();
                changed += usize::from(d > 48);
            }
        }
        Some(changed)
    }

    fn fits(&self, current: &ScreenFrame) -> bool {
        current.is_raw()
            && self
                .left
                .checked_add(self.width)
                .is_some_and(|x| x <= current.width)
            && self
                .top
                .checked_add(self.height)
                .is_some_and(|y| y <= current.height)
            && self.width > 0
            && self.height > 0
            && self.bgra.len() == self.width as usize * self.height as usize * 4
    }

    /// Compare this saved patch against the same coordinates in `current` frame.
    /// `min_similarity` (e.g. `0.90`) controls how tightly the pixels must still agree.
    pub fn verify_against(
        &self,
        current: &ScreenFrame,
        min_similarity: f32,
    ) -> VerificationOutcome {
        if !self.fits(current) {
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

            for (c_px, p_px) in cur_row
                .as_chunks::<4>()
                .0
                .iter()
                .zip(pat_row.as_chunks::<4>().0.iter())
            {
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

/// Draw a compact high-contrast red crosshair (with subtle white halo) at `point` directly
/// onto a model-bound `RawBgra` copy so the vision model can see the exact pixel where its
/// previous ineffective click landed and self-correct on the next turn.
pub fn draw_miss_cross(frame: &mut ScreenFrame, point: NormalizedPoint) -> bool {
    if !frame.is_raw() || frame.width < 16 || frame.height < 16 {
        return false;
    }
    let cx = ((point.x.clamp(0.0, 1.0)) * frame.width.saturating_sub(1) as f32).round() as i32;
    let cy = ((point.y.clamp(0.0, 1.0)) * frame.height.saturating_sub(1) as f32).round() as i32;
    let w = frame.width as i32;
    let h = frame.height as i32;
    let arm = ((frame.width.min(frame.height) as f32) * 0.015).clamp(10.0, 22.0) as i32;

    let mut plot = |x: i32, y: i32, bgra: [u8; 4]| {
        if x >= 0 && y >= 0 && x < w && y < h {
            let off = ((y as usize) * (w as usize) + (x as usize)) * 4;
            frame.bytes[off..off + 4].copy_from_slice(&bgra);
        }
    };

    // White outline halo for dark backgrounds
    for d in -arm..=arm {
        for t in -2..=2 {
            plot(cx + d, cy + t, [255, 255, 255, 255]);
            plot(cx + t, cy + d, [255, 255, 255, 255]);
        }
    }
    // Crisp bright red crosshair (BGRA: B=36, G=36, R=244)
    for d in -arm..=arm {
        for t in -1..=1 {
            plot(cx + d, cy + t, [36, 36, 244, 255]);
            plot(cx + t, cy + d, [36, 36, 244, 255]);
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{DisplayInfo, FrameFormat, ScreenRect};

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

    #[test]
    fn caret_and_invalid_frames_are_distinct() {
        let base = solid_frame(640, 480, [255; 3]);
        let patch = PatchSnapshot::capture(&base, NormalizedPoint { x: 0.5, y: 0.5 }, 24).unwrap();
        let mut next = base.clone();
        for row in 232..248 {
            let i = (row * 640 + 321) * 4;
            next.bytes[i..i + 3].fill(0);
        }
        assert_eq!(patch.changed_pixels(&next), Some(16));
        assert!(crate::frame_difference(&base, &next).unwrap() > 0.0);
        next.display.id = "other".into();
        assert_eq!(crate::frame_difference(&base, &next), None);
        next.bytes.truncate(4);
        assert_eq!(patch.changed_pixels(&next), None);
        assert_eq!(
            patch.verify_against(&next, 0.8),
            VerificationOutcome::Skipped
        );
    }

    #[test]
    fn draw_miss_cross_marks_center_red_without_corrupting_corners() {
        let mut frame = solid_frame(200, 200, [40, 40, 40]);
        assert!(draw_miss_cross(
            &mut frame,
            NormalizedPoint { x: 0.5, y: 0.5 }
        ));
        let cx = ((0.5 * 199.0_f32).round()) as usize;
        let center_off = (cx * 200 + cx) * 4;
        assert_eq!(
            &frame.bytes[center_off..center_off + 4],
            &[36, 36, 244, 255]
        );
        assert_eq!(&frame.bytes[0..4], &[40, 40, 40, 255]);
    }
}
