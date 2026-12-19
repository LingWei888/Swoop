//! Pure-local scroll & window-drag feature tracker for on-screen annotations.
//!
//! Keeps highlights and callouts pinned to moving UI elements without sending frames to any model.

use crate::{FrameFormat, NormalizedPoint, ScreenFrame};

/// Tracking status returned per annotation on each local frame refresh.
#[derive(Debug, Clone, PartialEq)]
pub enum TrackUpdate {
    /// Target stayed at its current location.
    Still { id: u64, point: NormalizedPoint },
    /// Target shifted (e.g. page scrolled or window dragged); move annotation to `point`.
    Moved {
        id: u64,
        point: NormalizedPoint,
        dx: i32,
        dy: i32,
    },
    /// Target disappeared or became occluded beyond threshold.
    Lost { id: u64 },
}

#[derive(Debug, Clone)]
struct TrackedMark {
    id: u64,
    anchor_x: i32,
    anchor_y: i32,
    half: i32,
    /// Grayscale luma patch (`(2*half) x (2*half)`).
    luma: Vec<u8>,
    miss_streak: u8,
}

/// Local visual feature tracker for active on-screen annotations.
#[derive(Default)]
pub struct AnnotationTracker {
    marks: Vec<TrackedMark>,
}

impl AnnotationTracker {
    pub fn new() -> Self {
        Self::default()
    }

    /// Register a new annotation anchor at `point` by memorizing its local luma signature.
    pub fn track(&mut self, id: u64, frame: &ScreenFrame, point: NormalizedPoint) -> bool {
        if frame.format != FrameFormat::RawBgra || frame.bytes.is_empty() {
            return false;
        }
        let half = 14i32;
        let cx = ((point.x.clamp(0.0, 1.0)) * frame.width.saturating_sub(1) as f32).round() as i32;
        let cy = ((point.y.clamp(0.0, 1.0)) * frame.height.saturating_sub(1) as f32).round() as i32;

        let Some(luma) = sample_luma_patch(frame, cx, cy, half) else {
            return false;
        };
        self.marks.retain(|m| m.id != id);
        self.marks.push(TrackedMark {
            id,
            anchor_x: cx,
            anchor_y: cy,
            half,
            luma,
            miss_streak: 0,
        });
        true
    }

    pub fn untrack(&mut self, id: u64) {
        self.marks.retain(|m| m.id != id);
    }

    pub fn clear(&mut self) {
        self.marks.clear();
    }

    /// Update all tracked annotations against a fresh `RawBgra` frame.
    pub fn update(&mut self, frame: &ScreenFrame) -> Vec<TrackUpdate> {
        if frame.format != FrameFormat::RawBgra || frame.bytes.is_empty() {
            return Vec::new();
        }
        let mut updates = Vec::with_capacity(self.marks.len());
        let fw = frame.width.saturating_sub(1).max(1) as f32;
        let fh = frame.height.saturating_sub(1).max(1) as f32;

        for mark in &mut self.marks {
            // 1. Check stationary match first (fast path).
            if let Some(score) =
                match_score(frame, mark.anchor_x, mark.anchor_y, mark.half, &mark.luma)
                && score >= 0.90
            {
                mark.miss_streak = 0;
                updates.push(TrackUpdate::Still {
                    id: mark.id,
                    point: NormalizedPoint {
                        x: (mark.anchor_x as f32 / fw).clamp(0.0, 1.0),
                        y: (mark.anchor_y as f32 / fh).clamp(0.0, 1.0),
                    },
                });
                continue;
            }

            // 2. Local coarse-to-fine search (covers scrolling up/down +/- 240px and window dragging +/- 160px).
            let mut best_score = 0.0_f32;
            let mut best_pos = (mark.anchor_x, mark.anchor_y);
            let search_x = 160i32;
            let search_y = 240i32;

            // Coarse 8px grid
            let mut cy = (mark.anchor_y - search_y).max(mark.half);
            let max_y = (mark.anchor_y + search_y).min(frame.height as i32 - mark.half - 1);
            let min_x = (mark.anchor_x - search_x).max(mark.half);
            let max_x = (mark.anchor_x + search_x).min(frame.width as i32 - mark.half - 1);

            while cy <= max_y {
                let mut cx = min_x;
                while cx <= max_x {
                    if let Some(s) = match_score(frame, cx, cy, mark.half, &mark.luma)
                        && s > best_score
                    {
                        best_score = s;
                        best_pos = (cx, cy);
                    }
                    cx += 8;
                }
                cy += 8;
            }

            // Fine 2px refinement around coarse winner
            let (bx, by) = best_pos;
            for dy in (-6..=6).step_by(2) {
                for dx in (-6..=6).step_by(2) {
                    let cx = bx + dx;
                    let cy = by + dy;
                    if let Some(s) = match_score(frame, cx, cy, mark.half, &mark.luma)
                        && s > best_score
                    {
                        best_score = s;
                        best_pos = (cx, cy);
                    }
                }
            }

            if best_score >= 0.88 {
                let dx = best_pos.0 - mark.anchor_x;
                let dy = best_pos.1 - mark.anchor_y;
                mark.anchor_x = best_pos.0;
                mark.anchor_y = best_pos.1;
                mark.miss_streak = 0;
                updates.push(TrackUpdate::Moved {
                    id: mark.id,
                    point: NormalizedPoint {
                        x: (mark.anchor_x as f32 / fw).clamp(0.0, 1.0),
                        y: (mark.anchor_y as f32 / fh).clamp(0.0, 1.0),
                    },
                    dx,
                    dy,
                });
            } else {
                mark.miss_streak = mark.miss_streak.saturating_add(1);
                if mark.miss_streak >= 3 {
                    updates.push(TrackUpdate::Lost { id: mark.id });
                }
            }
        }

        updates
    }
}

fn sample_luma_patch(frame: &ScreenFrame, cx: i32, cy: i32, half: i32) -> Option<Vec<u8>> {
    let left = cx - half;
    let top = cy - half;
    let side = (half * 2) as usize;
    if left < 0 || top < 0 || (cx + half) > frame.width as i32 || (cy + half) > frame.height as i32
    {
        return None;
    }
    let stride = (frame.width as usize) * 4;
    let mut out = Vec::with_capacity(side * side);
    for row in 0..side {
        let base = ((top as usize) + row) * stride + (left as usize) * 4;
        for col in 0..side {
            let off = base + col * 4;
            let b = frame.bytes[off] as u32;
            let g = frame.bytes[off + 1] as u32;
            let r = frame.bytes[off + 2] as u32;
            out.push(((r * 77 + g * 150 + b * 29) >> 8) as u8);
        }
    }
    Some(out)
}

fn match_score(frame: &ScreenFrame, cx: i32, cy: i32, half: i32, template: &[u8]) -> Option<f32> {
    let left = cx - half;
    let top = cy - half;
    let side = (half * 2) as usize;
    if left < 0 || top < 0 || (cx + half) > frame.width as i32 || (cy + half) > frame.height as i32
    {
        return None;
    }
    let stride = (frame.width as usize) * 4;
    let mut diff: u64 = 0;
    let mut count: u64 = 0;
    // Subsample every 2nd pixel for high-speed tracking
    for row in (0..side).step_by(2) {
        let base = ((top as usize) + row) * stride + (left as usize) * 4;
        let t_row = row * side;
        for col in (0..side).step_by(2) {
            let off = base + col * 4;
            let b = frame.bytes[off] as u32;
            let g = frame.bytes[off + 1] as u32;
            let r = frame.bytes[off + 2] as u32;
            let luma = ((r * 77 + g * 150 + b * 29) >> 8) as u8;
            diff += u64::from(luma.abs_diff(template[t_row + col]));
            count += 1;
        }
    }
    let mean = (diff as f64) / (count.max(1) as f64);
    Some((1.0 - mean / 255.0).clamp(0.0, 1.0) as f32)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{DisplayInfo, ScreenRect};

    fn frame_with_button(w: u32, h: u32, btn_x: u32, btn_y: u32) -> ScreenFrame {
        let mut bytes = vec![240u8; (w * h * 4) as usize];
        // Draw a distinct dark button + bright inner bar at (btn_x, btn_y)
        for y in btn_y.saturating_sub(14)..(btn_y + 14).min(h) {
            for x in btn_x.saturating_sub(14)..(btn_x + 14).min(w) {
                let off = ((y * w + x) * 4) as usize;
                let color = if x.abs_diff(btn_x) < 6 && y.abs_diff(btn_y) < 3 {
                    255
                } else {
                    30
                };
                bytes[off] = color;
                bytes[off + 1] = color;
                bytes[off + 2] = color;
                bytes[off + 3] = 255;
            }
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
    fn tracks_button_across_vertical_scroll() {
        let f1 = frame_with_button(400, 400, 200, 160);
        let mut tracker = AnnotationTracker::new();
        assert!(tracker.track(1, &f1, NormalizedPoint { x: 0.5, y: 0.4 }));

        // Simulate page scroll moving the button 80px upward
        let f2 = frame_with_button(400, 400, 200, 80);
        let updates = tracker.update(&f2);
        assert_eq!(updates.len(), 1);
        match &updates[0] {
            TrackUpdate::Moved { id, dx, dy, .. } => {
                assert_eq!(*id, 1);
                assert!(dx.abs() <= 2);
                assert!((*dy + 80).abs() <= 2);
            }
            other => panic!("expected Moved update, got {other:?}"),
        }
    }
}
