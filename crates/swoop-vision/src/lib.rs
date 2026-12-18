//! Screen geometry, multi-monitor DPI coordinate mapping, model-aware encoding,
//! pre-action visual verification, precision zoom crops, and local scroll tracking.

pub mod encoding;
pub mod mask;
pub mod ring_buffer;
pub mod tracker;
pub mod verify;
pub mod zoom;

pub use encoding::{EncodedImage, ImageBudget, encode_bgra_to_jpeg};
pub use mask::{MaskReport, PrivacyMaskConfig, WindowRegion, apply_privacy_masks};
pub use ring_buffer::{FrameRingBuffer, TransientChange};
pub use tracker::{AnnotationTracker, TrackUpdate};
pub use verify::{PatchSnapshot, VerificationOutcome};
pub use zoom::PrecisionCrop;

use anyhow::Result;
use base64::Engine as _;
use serde::{Deserialize, Serialize};

/// A physical pixel coordinate on the virtual desktop.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PhysicalPoint {
    pub x: i32,
    pub y: i32,
}

/// A normalized coordinate in `[0.0, 1.0]` relative to a specific display.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct NormalizedPoint {
    pub x: f32,
    pub y: f32,
}

/// Rectangular region in physical desktop pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScreenRect {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

/// Metadata describing an attached physical display.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DisplayInfo {
    pub id: String,
    pub name: String,
    pub bounds: ScreenRect,
    /// DPI scaling factor (e.g. 1.0 for 100%, 1.5 for 150%, 2.0 for 200%).
    pub scale_factor: f32,
    pub is_primary: bool,
}

impl DisplayInfo {
    /// Map a model-space normalized point `[0.0, 1.0]` onto physical desktop pixels.
    pub fn to_physical(&self, point: NormalizedPoint) -> PhysicalPoint {
        let nx = point.x.clamp(0.0, 1.0);
        let ny = point.y.clamp(0.0, 1.0);
        let max_x = self.bounds.width.saturating_sub(1) as f32;
        let max_y = self.bounds.height.saturating_sub(1) as f32;
        PhysicalPoint {
            x: self.bounds.x + (nx * max_x).round() as i32,
            y: self.bounds.y + (ny * max_y).round() as i32,
        }
    }

    /// Map a physical desktop pixel onto normalized `[0.0, 1.0]` coordinates.
    pub fn to_normalized(&self, point: PhysicalPoint) -> NormalizedPoint {
        let max_x = self.bounds.width.saturating_sub(1).max(1) as f32;
        let max_y = self.bounds.height.saturating_sub(1).max(1) as f32;
        NormalizedPoint {
            x: ((point.x - self.bounds.x) as f32 / max_x).clamp(0.0, 1.0),
            y: ((point.y - self.bounds.y) as f32 / max_y).clamp(0.0, 1.0),
        }
    }
}

/// Captured screen frame passed to the vision / model pipeline.
#[derive(Debug, Clone)]
pub struct ScreenFrame {
    pub display: DisplayInfo,
    pub width: u32,
    pub height: u32,
    /// Encoded image payload (JPEG / PNG) or raw BGRA depending on `format`.
    pub bytes: Vec<u8>,
    pub format: FrameFormat,
}

impl ScreenFrame {
    /// Convert this frame into `(media_type, base64, sent_width, sent_height)` suitable for vision APIs.
    pub fn to_model_image_sized(
        &self,
        budget: ImageBudget,
        jpeg_quality: u8,
    ) -> Result<(&'static str, String, u32, u32)> {
        match self.format {
            FrameFormat::RawBgra if !self.bytes.is_empty() => {
                let encoded = encode_bgra_to_jpeg(
                    &self.bytes,
                    self.width,
                    self.height,
                    budget,
                    jpeg_quality,
                )?;
                Ok((
                    "image/jpeg",
                    encoded.to_base64(),
                    encoded.width,
                    encoded.height,
                ))
            }
            FrameFormat::Jpeg => Ok((
                "image/jpeg",
                base64::engine::general_purpose::STANDARD.encode(&self.bytes),
                self.width,
                self.height,
            )),
            FrameFormat::Png => Ok((
                "image/png",
                base64::engine::general_purpose::STANDARD.encode(&self.bytes),
                self.width,
                self.height,
            )),
            FrameFormat::RawBgra => Ok(("image/jpeg", String::new(), self.width, self.height)),
        }
    }

    /// Convert this frame into a `(media_type, base64)` tuple suitable for vision model APIs.
    pub fn to_model_image(
        &self,
        budget: ImageBudget,
        jpeg_quality: u8,
    ) -> Result<(&'static str, String)> {
        let (mime, b64, _, _) = self.to_model_image_sized(budget, jpeg_quality)?;
        Ok((mime, b64))
    }
}

/// Fast strided pixel-difference ratio (`0.0` = identical, `1.0` = completely different)
/// between two RawBgra frames of matching dimensions. Runs in <0.5ms on 2K/4K screens.
pub fn frame_diff_ratio(a: &ScreenFrame, b: &ScreenFrame) -> f32 {
    if a.format != FrameFormat::RawBgra
        || b.format != FrameFormat::RawBgra
        || a.width != b.width
        || a.height != b.height
        || a.bytes.len() != b.bytes.len()
        || a.bytes.is_empty()
    {
        return 1.0;
    }
    // Sample every 16th pixel (stride 64 bytes) for sub-millisecond screen-change detection.
    let mut changed = 0u64;
    let mut total = 0u64;
    let mut i = 0usize;
    let len = a.bytes.len();
    while i + 3 < len {
        let db = a.bytes[i].abs_diff(b.bytes[i]) as u16;
        let dg = a.bytes[i + 1].abs_diff(b.bytes[i + 1]) as u16;
        let dr = a.bytes[i + 2].abs_diff(b.bytes[i + 2]) as u16;
        if db + dg + dr > 24 {
            changed += 1;
        }
        total += 1;
        i += 64;
    }
    if total == 0 {
        0.0
    } else {
        changed as f32 / total as f32
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum FrameFormat {
    Jpeg,
    Png,
    RawBgra,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_normalized_coordinates_on_secondary_high_dpi_display() {
        let display = DisplayInfo {
            id: "display-2".into(),
            name: "Secondary 4K".into(),
            bounds: ScreenRect {
                x: 2560,
                y: 0,
                width: 3840,
                height: 2160,
            },
            scale_factor: 1.5,
            is_primary: false,
        };

        let center = display.to_physical(NormalizedPoint { x: 0.5, y: 0.5 });
        assert_eq!(center.x, 2560 + 1920);
        assert_eq!(center.y, 1080);

        let roundtrip = display.to_normalized(center);
        assert!((roundtrip.x - 0.5).abs() < 0.001);
        assert!((roundtrip.y - 0.5).abs() < 0.001);
    }
}
