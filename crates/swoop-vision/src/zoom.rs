//! Precision Zoom: high-resolution local crop + 2x upscale around small UI targets
//! with exact coordinate back-projection to full-screen normalized space.

use crate::encoding::EncodedImage;
use crate::{FrameFormat, NormalizedPoint, ScreenFrame};
use anyhow::{Context, Result, bail};
use fast_image_resize::images::Image;
use fast_image_resize::{FilterType, PixelType, ResizeAlg, ResizeOptions, Resizer};
use jpeg_encoder::{ColorType, Encoder};

/// A cropped and upscaled region around an initial coarse click prediction.
#[derive(Debug, Clone)]
pub struct PrecisionCrop {
    /// Pixel bounds of the crop within the source frame.
    pub left: u32,
    pub top: u32,
    pub crop_width: u32,
    pub crop_height: u32,
    /// Full source frame dimensions (used to map back to `[0.0, 1.0]`).
    pub source_width: u32,
    pub source_height: u32,
    /// Upscaled JPEG image ready to send for second-pass confirmation.
    pub encoded: EncodedImage,
}

impl PrecisionCrop {
    /// Extract a DPI-aware local region (base `480x270` logical px) around `center`,
    /// upscale by `zoom_factor` (typically `2.0`), and encode to JPEG.
    pub fn extract(
        frame: &ScreenFrame,
        center: NormalizedPoint,
        zoom_factor: f32,
        jpeg_quality: u8,
    ) -> Result<Self> {
        if frame.format != FrameFormat::RawBgra || frame.bytes.is_empty() {
            bail!("PrecisionCrop requires non-empty RawBgra frame");
        }
        let scale = frame.display.scale_factor.max(1.0);
        let crop_w = ((480.0 * scale).round() as u32).min(frame.width).max(32);
        let crop_h = ((270.0 * scale).round() as u32).min(frame.height).max(32);

        let cx = ((center.x.clamp(0.0, 1.0)) * frame.width.saturating_sub(1) as f32).round() as u32;
        let cy =
            ((center.y.clamp(0.0, 1.0)) * frame.height.saturating_sub(1) as f32).round() as u32;

        let max_left = frame.width.saturating_sub(crop_w);
        let max_top = frame.height.saturating_sub(crop_h);
        let left = cx.saturating_sub(crop_w / 2).min(max_left);
        let top = cy.saturating_sub(crop_h / 2).min(max_top);

        let stride = (frame.width as usize) * 4;
        let mut raw_crop = Vec::with_capacity((crop_w * crop_h * 4) as usize);
        for y in top..(top + crop_h) {
            let start = (y as usize) * stride + (left as usize) * 4;
            raw_crop.extend_from_slice(&frame.bytes[start..start + (crop_w as usize) * 4]);
        }

        let z = zoom_factor.clamp(1.0, 3.0);
        let out_w = ((crop_w as f32 * z).round() as u32).clamp(1, 1600);
        let out_h = ((crop_h as f32 * z).round() as u32).clamp(1, 1200);

        let src = Image::from_vec_u8(crop_w, crop_h, raw_crop, PixelType::U8x4)
            .context("build crop source image")?;
        let mut dst = Image::new(out_w, out_h, PixelType::U8x4);
        let mut resizer = Resizer::new();
        let opts = ResizeOptions::new()
            .resize_alg(ResizeAlg::Convolution(FilterType::CatmullRom))
            .use_alpha(false);
        resizer
            .resize(&src, &mut dst, Some(&opts))
            .context("upscale precision crop")?;

        let resized = dst.into_vec();
        let mut rgb = Vec::with_capacity((out_w * out_h * 3) as usize);
        for px in resized.as_chunks::<4>().0 {
            rgb.push(px[2]);
            rgb.push(px[1]);
            rgb.push(px[0]);
        }

        let mut jpeg_bytes = Vec::with_capacity((out_w * out_h / 4) as usize);
        let encoder = Encoder::new(&mut jpeg_bytes, jpeg_quality.clamp(40, 96));
        encoder
            .encode(&rgb, out_w as u16, out_h as u16, ColorType::Rgb)
            .context("encode precision crop JPEG")?;

        Ok(Self {
            left,
            top,
            crop_width: crop_w,
            crop_height: crop_h,
            source_width: frame.width,
            source_height: frame.height,
            encoded: EncodedImage {
                width: out_w,
                height: out_h,
                jpeg_bytes,
            },
        })
    }

    /// Map a refined normalized point `[0.0, 1.0]` inside the cropped image back to full-display `[0.0, 1.0]`.
    pub fn project_to_display(&self, refined_in_crop: NormalizedPoint) -> NormalizedPoint {
        let px_x = self.left as f32
            + refined_in_crop.x.clamp(0.0, 1.0) * self.crop_width.saturating_sub(1) as f32;
        let px_y = self.top as f32
            + refined_in_crop.y.clamp(0.0, 1.0) * self.crop_height.saturating_sub(1) as f32;
        NormalizedPoint {
            x: (px_x / self.source_width.saturating_sub(1).max(1) as f32).clamp(0.0, 1.0),
            y: (px_y / self.source_height.saturating_sub(1).max(1) as f32).clamp(0.0, 1.0),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{DisplayInfo, ScreenRect};

    #[test]
    fn precision_crop_extracts_and_projects_back_accurately() {
        let (w, h) = (1920, 1080);
        let bytes = vec![128u8; (w * h * 4) as usize];
        let frame = ScreenFrame {
            display: DisplayInfo {
                id: "primary".into(),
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
            bytes,
            format: FrameFormat::RawBgra,
        };

        let coarse = NormalizedPoint { x: 0.5, y: 0.5 };
        let crop = PrecisionCrop::extract(&frame, coarse, 2.0, 85).unwrap();
        assert_eq!(crop.crop_width, 480);
        assert_eq!(crop.crop_height, 270);
        assert_eq!(crop.encoded.width, 960);
        assert_eq!(crop.encoded.height, 540);
        assert_eq!(&crop.encoded.jpeg_bytes[..2], &[0xFF, 0xD8]);

        // Center of crop maps right back to center of display.
        let back = crop.project_to_display(NormalizedPoint { x: 0.5, y: 0.5 });
        assert!((back.x - 0.5).abs() < 0.003);
        assert!((back.y - 0.5).abs() < 0.003);
    }
}
