//! Model-aware image resolution budgeting, fast resizing, and SIMD JPEG encoding.

use anyhow::{Context, Result, bail};
use base64::Engine as _;
use fast_image_resize::images::Image;
use fast_image_resize::{FilterType, PixelType, ResizeAlg, ResizeOptions, Resizer};
use jpeg_encoder::{ColorType, Encoder};

/// Target image size budget tailored to each vision model family's internal tiling grid.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageBudget {
    /// OpenAI high-detail vision (preserves clarity up to 1920px wide).
    OpenAi,
    /// Anthropic vision limit (max edge 1568px, max 1568 patches of 28x28).
    Anthropic,
    /// DeepSeek vision cell budget (42x42 cells, rows*(cols+1)+2 <= 1024, 14px aligned).
    DeepSeek,
    /// Compact 1280px budget for lower cost / faster upload.
    Economy,
}

impl ImageBudget {
    /// Compute the optimal output `(width, height)` that fits inside the model's budget
    /// without upscaling past the original capture dimensions.
    pub fn fit_dimensions(self, width: u32, height: u32) -> (u32, u32) {
        let w = width.max(1);
        let h = height.max(1);
        match self {
            Self::OpenAi => scale_to_max_edge(w, h, 1920),
            Self::Economy => scale_to_max_edge(w, h, 1280),
            Self::Anthropic => fit_patch_grid(w, h, 1568, 28.0, 1568),
            Self::DeepSeek => fit_deepseek_grid(w, h),
        }
    }
}

fn scale_to_max_edge(w: u32, h: u32, max_edge: u32) -> (u32, u32) {
    let longest = w.max(h);
    if longest <= max_edge {
        return (w, h);
    }
    let ratio = max_edge as f64 / longest as f64;
    let out_w = ((w as f64 * ratio).round() as u32).max(1);
    let out_h = ((h as f64 * ratio).round() as u32).max(1);
    (out_w, out_h)
}

fn fit_patch_grid(w: u32, h: u32, max_edge: u32, patch: f64, max_patches: u32) -> (u32, u32) {
    let mut scale = 1.0_f64;
    let fits = |s: f64| {
        let sw = ((w as f64 * s).floor() as u32).max(1);
        let sh = ((h as f64 * s).floor() as u32).max(1);
        let patches = (sw as f64 / patch).ceil() * (sh as f64 / patch).ceil();
        sw.max(sh) <= max_edge && patches <= max_patches as f64
    };
    while !fits(scale) && scale > 0.05 {
        scale *= 0.99;
    }
    (
        ((w as f64 * scale).floor() as u32).max(1),
        ((h as f64 * scale).floor() as u32).max(1),
    )
}

fn fit_deepseek_grid(w: u32, h: u32) -> (u32, u32) {
    const CELL: f64 = 42.0;
    const GRAIN: f64 = 14.0;
    const MAX_TOKENS: u32 = 1024;

    let wf = w as f64;
    let hf = h as f64;
    let mut best_scale = 0.0_f64;
    for cols in 1..(MAX_TOKENS / 2) {
        let rows = (MAX_TOKENS - 2) / (cols + 1);
        if rows == 0 {
            break;
        }
        let s = (cols as f64 * CELL / wf).min(rows as f64 * CELL / hf);
        if s > best_scale {
            best_scale = s;
        }
    }
    let scale = best_scale.min(1.0);
    let align = |n: f64| ((n * scale / GRAIN + 1e-6).floor().max(1.0) * GRAIN) as u32;
    (align(wf), align(hf))
}

/// Encoded JPEG frame ready to send to a multimodal model.
#[derive(Debug, Clone)]
pub struct EncodedImage {
    pub width: u32,
    pub height: u32,
    pub jpeg_bytes: Vec<u8>,
}

impl EncodedImage {
    pub fn to_base64(&self) -> String {
        base64::engine::general_purpose::STANDARD.encode(&self.jpeg_bytes)
    }

    pub fn to_data_url(&self) -> String {
        format!("data:image/jpeg;base64,{}", self.to_base64())
    }
}

/// Resize a raw BGRA desktop frame to fit `budget` and encode it as RGB JPEG using SIMD.
pub fn encode_bgra_to_jpeg(
    bgra: &[u8],
    width: u32,
    height: u32,
    budget: ImageBudget,
    quality: u8,
) -> Result<EncodedImage> {
    let expected = (width as usize)
        .checked_mul(height as usize)
        .and_then(|px| px.checked_mul(4))
        .context("frame dimensions overflow")?;
    if bgra.len() < expected {
        bail!(
            "BGRA buffer too small: got {} bytes, expected at least {} for {}x{}",
            bgra.len(),
            expected,
            width,
            height
        );
    }

    let (dst_w, dst_h) = budget.fit_dimensions(width, height);

    let bgra_resized: Vec<u8> = if dst_w == width && dst_h == height {
        bgra[..expected].to_vec()
    } else {
        let src = Image::from_vec_u8(width, height, bgra[..expected].to_vec(), PixelType::U8x4)
            .context("construct source BGRA image")?;
        let mut dst = Image::new(dst_w, dst_h, PixelType::U8x4);
        let mut resizer = Resizer::new();
        let options = ResizeOptions::new()
            .resize_alg(ResizeAlg::Convolution(FilterType::CatmullRom))
            .use_alpha(false);
        resizer
            .resize(&src, &mut dst, Some(&options))
            .context("resize BGRA frame")?;
        dst.into_vec()
    };

    // Convert BGRA -> RGB tightly packed for JPEG encoder.
    let pixel_count = (dst_w as usize) * (dst_h as usize);
    let mut rgb = Vec::with_capacity(pixel_count * 3);
    for px in bgra_resized.as_chunks::<4>().0 {
        rgb.push(px[2]); // R
        rgb.push(px[1]); // G
        rgb.push(px[0]); // B
    }

    let mut jpeg_bytes = Vec::with_capacity(pixel_count / 4);
    let encoder = Encoder::new(&mut jpeg_bytes, quality.clamp(30, 98));
    encoder
        .encode(&rgb, dst_w as u16, dst_h as u16, ColorType::Rgb)
        .context("encode RGB frame to JPEG")?;

    Ok(EncodedImage {
        width: dst_w,
        height: dst_h,
        jpeg_bytes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fits_4k_frames_to_model_budgets() {
        let (ow, oh) = ImageBudget::OpenAi.fit_dimensions(3840, 2160);
        assert_eq!((ow, oh), (1920, 1080));

        let (aw, ah) = ImageBudget::Anthropic.fit_dimensions(3840, 2160);
        assert!(aw <= 1568 && ah <= 1568);
        assert!((aw as f64 / 28.0).ceil() * (ah as f64 / 28.0).ceil() <= 1568.0);

        let (dw, dh) = ImageBudget::DeepSeek.fit_dimensions(2560, 1440);
        assert_eq!(dw % 14, 0);
        assert_eq!(dh % 14, 0);
        assert!(dw <= 2560 && dh <= 1440);
    }

    #[test]
    fn encodes_raw_bgra_frame_to_valid_jpeg() {
        let (w, h) = (320, 180);
        let mut bgra = vec![0u8; (w * h * 4) as usize];
        for (idx, px) in bgra.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            px[0] = (idx % 255) as u8;
            px[1] = ((idx / 3) % 255) as u8;
            px[2] = 200;
            px[3] = 255;
        }
        let encoded = encode_bgra_to_jpeg(&bgra, w, h, ImageBudget::Economy, 82).unwrap();
        assert_eq!(encoded.width, 320);
        assert_eq!(encoded.height, 180);
        // Valid JPEG SOI marker: 0xFF 0xD8
        assert_eq!(&encoded.jpeg_bytes[..2], &[0xFF, 0xD8]);
        assert!(encoded.to_data_url().starts_with("data:image/jpeg;base64,"));
    }
}
