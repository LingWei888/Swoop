//! Cross-platform microphone enumeration, live level metering (`swoop mic`), and WAV encoding.

use anyhow::{Context, Result};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Metadata for an available audio input device.
#[derive(Debug, Clone)]
pub struct MicrophoneInfo {
    pub name: String,
    pub is_default: bool,
    pub sample_rate: u32,
    pub channels: u16,
}

/// List available microphones on the current machine.
pub fn list_microphones() -> Result<Vec<MicrophoneInfo>> {
    let host = cpal::default_host();
    let default_name = host
        .default_input_device()
        .and_then(|d| d.description().ok().map(|desc| desc.name().to_string()));

    let devices = host
        .input_devices()
        .context("enumerate audio input devices")?;
    let mut out = Vec::new();
    for dev in devices {
        let name = dev
            .description()
            .map(|d| d.name().to_string())
            .unwrap_or_else(|_| "Unknown Input".to_string());
        let is_default = default_name.as_deref() == Some(name.as_str());
        let (sample_rate, channels) = dev
            .default_input_config()
            .map(|c| (c.sample_rate(), c.channels()))
            .unwrap_or((16_000, 1));
        out.push(MicrophoneInfo {
            name,
            is_default,
            sample_rate,
            channels,
        });
    }
    Ok(out)
}

/// Measure peak RMS level (0.0..=1.0) on the default microphone for `duration_ms`.
pub fn measure_default_mic_rms(duration_ms: u64) -> Result<(String, f32)> {
    let host = cpal::default_host();
    let device = host
        .default_input_device()
        .context("no default microphone found")?;
    let name = device
        .description()
        .map(|d| d.name().to_string())
        .unwrap_or_else(|_| "Default Microphone".to_string());
    let config = device
        .default_input_config()
        .context("query default input audio config")?;

    let peak = Arc::new(Mutex::new(0.0_f32));
    let peak_cb = peak.clone();

    let stream = match config.sample_format() {
        cpal::SampleFormat::F32 => device.build_input_stream(
            config.into(),
            move |data: &[f32], _| {
                if !data.is_empty() {
                    let sum_sq: f64 = data.iter().map(|&v| f64::from(v) * f64::from(v)).sum();
                    let rms = (sum_sq / data.len() as f64).sqrt() as f32;
                    if let Ok(mut p) = peak_cb.lock()
                        && rms > *p
                    {
                        *p = rms;
                    }
                }
            },
            |_| {},
            None,
        )?,
        cpal::SampleFormat::I16 => device.build_input_stream(
            config.into(),
            move |data: &[i16], _| {
                if !data.is_empty() {
                    let sum_sq: f64 = data
                        .iter()
                        .map(|&v| {
                            let f = f64::from(v) / 32768.0;
                            f * f
                        })
                        .sum();
                    let rms = (sum_sq / data.len() as f64).sqrt() as f32;
                    if let Ok(mut p) = peak_cb.lock()
                        && rms > *p
                    {
                        *p = rms;
                    }
                }
            },
            |_| {},
            None,
        )?,
        _ => anyhow::bail!("unsupported microphone sample format"),
    };

    stream.play().context("start microphone capture stream")?;
    std::thread::sleep(Duration::from_millis(duration_ms.clamp(100, 5000)));
    drop(stream);

    let level = peak.lock().map(|g| *g).unwrap_or(0.0);
    Ok((name, level))
}

/// Record mono 16 kHz PCM16 audio from the preferred (or default) microphone while `should_continue()`
/// returns `true` (capped at `max_duration_ms`), returning a [`crate::SpeechSegment`].
pub fn record_pcm16_while(
    preferred_mic: Option<&str>,
    max_duration_ms: u64,
    mut should_continue: impl FnMut() -> bool,
) -> Result<crate::SpeechSegment> {
    let host = cpal::default_host();
    let device = preferred_mic
        .filter(|m| !m.trim().is_empty())
        .and_then(|target| {
            host.input_devices().ok()?.find(|d| {
                d.description()
                    .map(|desc| desc.name().eq_ignore_ascii_case(target))
                    .unwrap_or(false)
            })
        })
        .or_else(|| host.default_input_device())
        .context("no microphone available for recording")?;

    let config = device
        .default_input_config()
        .context("query microphone input config")?;
    let src_rate = config.sample_rate().max(8_000);
    let channels = config.channels().max(1) as usize;

    let raw_mono: Arc<Mutex<Vec<i16>>> =
        Arc::new(Mutex::new(Vec::with_capacity(src_rate as usize * 4)));
    let buf_cb = raw_mono.clone();

    let stream = match config.sample_format() {
        cpal::SampleFormat::F32 => device.build_input_stream(
            config.into(),
            move |data: &[f32], _| {
                if let Ok(mut out) = buf_cb.lock() {
                    for frame in data.chunks(channels) {
                        let avg = frame.iter().copied().sum::<f32>() / frame.len().max(1) as f32;
                        out.push((avg.clamp(-1.0, 1.0) * 32767.0) as i16);
                    }
                }
            },
            |_| {},
            None,
        )?,
        cpal::SampleFormat::I16 => device.build_input_stream(
            config.into(),
            move |data: &[i16], _| {
                if let Ok(mut out) = buf_cb.lock() {
                    for frame in data.chunks(channels) {
                        let sum: i32 = frame.iter().map(|&s| i32::from(s)).sum();
                        out.push((sum / frame.len().max(1) as i32) as i16);
                    }
                }
            },
            |_| {},
            None,
        )?,
        _ => anyhow::bail!("unsupported microphone sample format"),
    };

    stream.play().context("start PTT audio capture stream")?;
    let started = std::time::Instant::now();
    let max_dur = Duration::from_millis(max_duration_ms.clamp(300, 60_000));
    while should_continue() && started.elapsed() < max_dur {
        std::thread::sleep(Duration::from_millis(20));
    }
    drop(stream);

    let captured = raw_mono.lock().map(|g| g.clone()).unwrap_or_default();
    let pcm16 = resample_mono_pcm16(&captured, src_rate, crate::TARGET_SAMPLE_RATE);
    let duration_ms = ((pcm16.len() as u64) * 1000) / u64::from(crate::TARGET_SAMPLE_RATE);

    Ok(crate::SpeechSegment {
        sample_rate: crate::TARGET_SAMPLE_RATE,
        pcm16,
        duration_ms,
    })
}

fn resample_mono_pcm16(input: &[i16], from_rate: u32, to_rate: u32) -> Vec<i16> {
    if input.is_empty() || from_rate == to_rate {
        return input.to_vec();
    }
    let ratio = f64::from(from_rate) / f64::from(to_rate);
    let out_len = ((input.len() as f64) / ratio).round().max(1.0) as usize;
    let mut out = Vec::with_capacity(out_len);
    for i in 0..out_len {
        let pos = i as f64 * ratio;
        let idx = (pos.floor() as usize).min(input.len() - 1);
        let next = (idx + 1).min(input.len() - 1);
        let frac = pos - idx as f64;
        let v = f64::from(input[idx]) * (1.0 - frac) + f64::from(input[next]) * frac;
        out.push(v.round().clamp(-32768.0, 32767.0) as i16);
    }
    out
}

/// Wrap mono PCM16 samples in a standard RIFF WAV container ready for Whisper `/audio/transcriptions`.
pub fn encode_wav_pcm16(pcm16: &[i16], sample_rate: u32) -> Vec<u8> {
    let data_bytes = (pcm16.len() * 2) as u32;
    let riff_size = 36 + data_bytes;
    let byte_rate = sample_rate * 2;

    let mut out = Vec::with_capacity(44 + data_bytes as usize);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&riff_size.to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16u32.to_le_bytes()); // PCM chunk size
    out.extend_from_slice(&1u16.to_le_bytes()); // PCM format
    out.extend_from_slice(&1u16.to_le_bytes()); // Mono
    out.extend_from_slice(&sample_rate.to_le_bytes());
    out.extend_from_slice(&byte_rate.to_le_bytes());
    out.extend_from_slice(&2u16.to_le_bytes()); // Block align
    out.extend_from_slice(&16u16.to_le_bytes()); // Bits per sample
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_bytes.to_le_bytes());
    for &sample in pcm16 {
        out.extend_from_slice(&sample.to_le_bytes());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_valid_riff_wav_header() {
        let wav = encode_wav_pcm16(&[0, 1000, -1000, 0], 16_000);
        assert_eq!(&wav[0..4], b"RIFF");
        assert_eq!(&wav[8..12], b"WAVE");
        assert_eq!(wav.len(), 44 + 8);
    }
}
