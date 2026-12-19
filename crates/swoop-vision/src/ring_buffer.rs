//! 20-second in-memory transient popup / toast ring buffer with anti-live-wallpaper noise filtering.

use crate::{FrameFormat, ScreenFrame, ScreenRect};
use std::collections::VecDeque;
use std::time::{Duration, Instant};

const TILE_SIZE: u32 = 32;
const MAX_BUFFER_BYTES: usize = 16 * 1024 * 1024; // 16 MB ceiling

/// A localized screen region that briefly appeared or changed (e.g. an error toast or notification).
#[derive(Debug, Clone)]
pub struct TransientChange {
    pub captured_at: Instant,
    pub bounds: ScreenRect,
    pub bgra: Vec<u8>,
    pub changed_ratio: f32,
}

/// Rolling memory ring buffer storing recent localized screen changes (default 20 seconds).
pub struct FrameRingBuffer {
    retention: Duration,
    last_frame: Option<(u32, u32, Vec<u8>)>,
    entries: VecDeque<TransientChange>,
    stored_bytes: usize,
}

impl Default for FrameRingBuffer {
    fn default() -> Self {
        Self::new(Duration::from_secs(20))
    }
}

impl FrameRingBuffer {
    pub fn new(retention: Duration) -> Self {
        Self {
            retention,
            last_frame: None,
            entries: VecDeque::new(),
            stored_bytes: 0,
        }
    }

    /// Observe a new `RawBgra` frame and record localized dirty rectangles while rejecting
    /// full-screen continuous motion (such as animated wallpapers or fullscreen video playback).
    pub fn push_frame(&mut self, frame: &ScreenFrame) -> bool {
        self.evict_expired();
        if frame.format != FrameFormat::RawBgra || frame.bytes.is_empty() {
            return false;
        }
        let expected = (frame.width as usize) * (frame.height as usize) * 4;
        if frame.bytes.len() < expected {
            return false;
        }

        let Some((prev_w, prev_h, prev_bytes)) = &self.last_frame else {
            self.last_frame = Some((frame.width, frame.height, frame.bytes[..expected].to_vec()));
            return false;
        };

        if *prev_w != frame.width || *prev_h != frame.height {
            self.last_frame = Some((frame.width, frame.height, frame.bytes[..expected].to_vec()));
            return false;
        }

        let cols = frame.width.div_ceil(TILE_SIZE);
        let rows = frame.height.div_ceil(TILE_SIZE);
        let total_tiles = (cols * rows).max(1);
        let mut changed_tiles = 0u32;

        let mut min_x = frame.width;
        let mut min_y = frame.height;
        let mut max_x = 0u32;
        let mut max_y = 0u32;

        let stride = (frame.width as usize) * 4;
        for ty in 0..rows {
            for tx in 0..cols {
                let x0 = tx * TILE_SIZE;
                let y0 = ty * TILE_SIZE;
                let x1 = (x0 + TILE_SIZE).min(frame.width);
                let y1 = (y0 + TILE_SIZE).min(frame.height);
                if tile_changed(&frame.bytes, prev_bytes, stride, x0, y0, x1, y1) {
                    changed_tiles += 1;
                    min_x = min_x.min(x0);
                    min_y = min_y.min(y0);
                    max_x = max_x.max(x1);
                    max_y = max_y.max(y1);
                }
            }
        }

        let changed_ratio = changed_tiles as f32 / total_tiles as f32;
        self.last_frame = Some((frame.width, frame.height, frame.bytes[..expected].to_vec()));

        // Reject completely static frames and reject >65% full-screen motion (live wallpaper / video).
        if changed_tiles == 0 || changed_ratio > 0.65 {
            return false;
        }

        let cw = max_x.saturating_sub(min_x);
        let ch = max_y.saturating_sub(min_y);
        if cw == 0 || ch == 0 {
            return false;
        }

        let mut crop = Vec::with_capacity((cw * ch * 4) as usize);
        for y in min_y..max_y {
            let start = (y as usize) * stride + (min_x as usize) * 4;
            crop.extend_from_slice(&frame.bytes[start..start + (cw as usize) * 4]);
        }

        let entry_bytes = crop.len();
        self.stored_bytes += entry_bytes;
        self.entries.push_back(TransientChange {
            captured_at: Instant::now(),
            bounds: ScreenRect {
                x: frame.display.bounds.x + min_x as i32,
                y: frame.display.bounds.y + min_y as i32,
                width: cw,
                height: ch,
            },
            bgra: crop,
            changed_ratio,
        });

        while self.stored_bytes > MAX_BUFFER_BYTES {
            if let Some(old) = self.entries.pop_front() {
                self.stored_bytes = self.stored_bytes.saturating_sub(old.bgra.len());
            } else {
                break;
            }
        }

        true
    }

    /// Return recent localized screen changes captured within `window` (newest last).
    pub fn recent(&mut self, window: Duration) -> Vec<&TransientChange> {
        self.evict_expired();
        let now = Instant::now();
        self.entries
            .iter()
            .filter(|e| now.saturating_duration_since(e.captured_at) <= window)
            .collect()
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    fn evict_expired(&mut self) {
        let now = Instant::now();
        while let Some(front) = self.entries.front() {
            if now.saturating_duration_since(front.captured_at) > self.retention {
                if let Some(old) = self.entries.pop_front() {
                    self.stored_bytes = self.stored_bytes.saturating_sub(old.bgra.len());
                }
            } else {
                break;
            }
        }
    }
}

fn tile_changed(
    cur: &[u8],
    prev: &[u8],
    stride: usize,
    x0: u32,
    y0: u32,
    x1: u32,
    y1: u32,
) -> bool {
    let mut diff_px = 0u32;
    let mut sampled = 0u32;
    for y in (y0..y1).step_by(4) {
        let row = (y as usize) * stride;
        for x in (x0..x1).step_by(4) {
            let off = row + (x as usize) * 4;
            let delta = u16::from(cur[off].abs_diff(prev[off]))
                + u16::from(cur[off + 1].abs_diff(prev[off + 1]))
                + u16::from(cur[off + 2].abs_diff(prev[off + 2]));
            if delta > 36 {
                diff_px += 1;
            }
            sampled += 1;
        }
    }
    sampled > 0 && diff_px * 10 >= sampled // >= 10% of sampled pixels shifted
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::DisplayInfo;

    fn blank_frame(w: u32, h: u32, color: u8) -> ScreenFrame {
        ScreenFrame {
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
            bytes: vec![color; (w * h * 4) as usize],
            format: FrameFormat::RawBgra,
        }
    }

    #[test]
    fn captures_localized_toast_and_filters_fullscreen_wallpaper_motion() {
        let mut ring = FrameRingBuffer::default();
        let f1 = blank_frame(256, 256, 40);
        assert!(!ring.push_frame(&f1)); // baseline

        // Localized toast popup appears in bottom-right (64x64)
        let mut f2 = f1.clone();
        for y in 192..256 {
            for x in 192..256 {
                let off = ((y * 256 + x) * 4) as usize;
                f2.bytes[off..off + 4].copy_from_slice(&[240, 240, 240, 255]);
            }
        }
        assert!(ring.push_frame(&f2));
        assert_eq!(ring.len(), 1);
        assert_eq!(ring.recent(Duration::from_secs(10))[0].bounds.width, 64);

        // Full-screen wallpaper change (>65% tiles) is ignored to prevent noise
        let f3 = blank_frame(256, 256, 180);
        assert!(!ring.push_frame(&f3));
        assert_eq!(ring.len(), 1);
    }
}
