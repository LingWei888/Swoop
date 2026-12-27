//! Lightweight pure-Rust local Voice Activity Detector (VAD) with 300ms pre-speech ring buffer.

use std::collections::VecDeque;

/// Default PCM sample rate for Swoop speech pipelines (16 kHz mono).
pub const TARGET_SAMPLE_RATE: u32 = 16_000;

/// Configuration for [`LocalVad`].
#[derive(Debug, Clone)]
pub struct VadConfig {
    pub sample_rate: u32,
    /// RMS energy threshold (0.0..=1.0) above which a frame is considered speech.
    pub energy_threshold: f32,
    /// Milliseconds of audio retained before speech onset so first syllables are never clipped.
    pub pre_roll_ms: u32,
    /// Milliseconds of trailing silence required to close a speech segment.
    pub hangover_ms: u32,
    /// Minimum speech length in milliseconds to filter out keyboard clicks.
    pub min_speech_ms: u32,
}

impl Default for VadConfig {
    fn default() -> Self {
        Self {
            sample_rate: TARGET_SAMPLE_RATE,
            energy_threshold: 0.006,
            pre_roll_ms: 300,
            hangover_ms: 550,
            min_speech_ms: 150,
        }
    }
}

/// Completed utterance captured by [`LocalVad`].
#[derive(Debug, Clone)]
pub struct SpeechSegment {
    pub sample_rate: u32,
    pub pcm16: Vec<i16>,
    pub duration_ms: u64,
}

/// Streaming energy-based local VAD with pre-speech ring buffer.
pub struct LocalVad {
    config: VadConfig,
    pre_roll: VecDeque<i16>,
    pre_roll_cap: usize,
    active: Vec<i16>,
    in_speech: bool,
    silence_samples: usize,
    hangover_samples: usize,
    min_speech_samples: usize,
}

impl LocalVad {
    pub fn new(config: VadConfig) -> Self {
        let sr = config.sample_rate as usize;
        let pre_roll_cap = sr * (config.pre_roll_ms as usize) / 1000;
        let hangover_samples = sr * (config.hangover_ms as usize) / 1000;
        let min_speech_samples = sr * (config.min_speech_ms as usize) / 1000;
        Self {
            config,
            pre_roll: VecDeque::with_capacity(pre_roll_cap),
            pre_roll_cap,
            active: Vec::new(),
            in_speech: false,
            silence_samples: 0,
            hangover_samples,
            min_speech_samples,
        }
    }

    /// Compute normalized RMS energy `[0.0, 1.0]` for a PCM16 chunk.
    pub fn rms(samples: &[i16]) -> f32 {
        if samples.is_empty() {
            return 0.0;
        }
        let sum_sq: f64 = samples
            .iter()
            .map(|&s| {
                let n = f64::from(s) / 32768.0;
                n * n
            })
            .sum();
        (sum_sq / samples.len() as f64).sqrt() as f32
    }

    /// Feed a chunk of mono PCM16 samples; returns `Some(SpeechSegment)` when an utterance completes.
    pub fn push(&mut self, samples: &[i16]) -> Option<SpeechSegment> {
        let energy = Self::rms(samples);
        let is_voice = energy >= self.config.energy_threshold;

        if !self.in_speech {
            if is_voice {
                self.in_speech = true;
                self.silence_samples = 0;
                self.active.clear();
                self.active.extend(self.pre_roll.iter().copied());
                self.active.extend_from_slice(samples);
            } else {
                for &s in samples {
                    if self.pre_roll.len() >= self.pre_roll_cap {
                        self.pre_roll.pop_front();
                    }
                    self.pre_roll.push_back(s);
                }
            }
            return None;
        }

        // Currently inside speech
        self.active.extend_from_slice(samples);
        if is_voice {
            self.silence_samples = 0;
            return None;
        }

        self.silence_samples += samples.len();
        if self.silence_samples >= self.hangover_samples {
            self.in_speech = false;
            self.silence_samples = 0;
            self.pre_roll.clear();
            let pcm16 = std::mem::take(&mut self.active);
            if pcm16.len() >= self.min_speech_samples {
                let duration_ms = (pcm16.len() as u64) * 1000 / u64::from(self.config.sample_rate);
                return Some(SpeechSegment {
                    sample_rate: self.config.sample_rate,
                    pcm16,
                    duration_ms,
                });
            }
        }
        None
    }

    /// True while speech is currently in progress.
    pub fn is_speaking(&self) -> bool {
        self.in_speech
    }

    /// Finish the current capture and return any valid utterance still waiting in the hangover.
    pub fn finish(&mut self) -> Option<SpeechSegment> {
        if !self.in_speech {
            return None;
        }
        self.in_speech = false;
        self.silence_samples = 0;
        self.pre_roll.clear();
        let pcm16 = std::mem::take(&mut self.active);
        if pcm16.len() < self.min_speech_samples {
            return None;
        }
        let duration_ms = (pcm16.len() as u64) * 1000 / u64::from(self.config.sample_rate);
        Some(SpeechSegment {
            sample_rate: self.config.sample_rate,
            pcm16,
            duration_ms,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vad_preserves_pre_roll_and_closes_segment_after_silence() {
        let mut vad = LocalVad::new(VadConfig {
            sample_rate: 16_000,
            energy_threshold: 0.02,
            pre_roll_ms: 100,
            hangover_ms: 150,
            min_speech_ms: 100,
        });

        // 100ms quiet pre-roll
        let quiet = vec![50i16; 1600];
        assert!(vad.push(&quiet).is_none());
        assert!(!vad.is_speaking());

        // 200ms loud speech chunk
        let speech = vec![4000i16; 3200];
        assert!(vad.push(&speech).is_none());
        assert!(vad.is_speaking());

        // 200ms trailing silence closes the utterance
        let silence = vec![0i16; 3200];
        let seg = vad.push(&silence).expect("segment should emit");
        assert!(!vad.is_speaking());
        // Pre-roll (1600) + speech (3200) + trailing silence (3200)
        assert_eq!(seg.pcm16.len(), 8000);
        assert_eq!(seg.duration_ms, 500);
    }

    #[test]
    fn finish_emits_speech_that_has_not_reached_the_hangover() {
        let mut vad = LocalVad::new(VadConfig {
            sample_rate: 16_000,
            energy_threshold: 0.02,
            pre_roll_ms: 0,
            hangover_ms: 500,
            min_speech_ms: 100,
        });
        assert!(vad.push(&vec![4000; 3200]).is_none());
        let segment = vad
            .finish()
            .expect("captured speech should flush on release");
        assert_eq!(segment.duration_ms, 200);
        assert!(vad.finish().is_none());
    }
}
