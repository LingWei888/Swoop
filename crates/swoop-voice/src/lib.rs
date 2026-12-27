//! Voice capture, local VAD with pre-roll buffering, Whisper transcription,
//! multi-language stop/correction phrase detection, and mid-turn steering.

pub mod audio;
pub mod live_session;
pub mod phrases;
pub mod realtime;
pub mod steering;
pub mod transcriber;
pub mod vad;

pub use audio::{
    MicrophoneInfo, encode_wav_pcm16, list_microphones, measure_default_mic_rms,
    record_pcm16_while, record_pcm16_while_streaming, record_pcm16_while_with_segments,
    stream_microphone_pcm16,
};
pub use live_session::{
    LIVE_PCM_RATE, LiveSessionAdapter, LiveSessionCapabilities, LiveSessionEvent,
    LiveSessionProvider,
};
pub use phrases::{is_correction_phrase, is_stop_phrase, parse_confirmation};
pub use realtime::{RealtimeVoiceEvent, RealtimeVoiceProtocol, RealtimeVoiceSession};
pub use steering::{SteeringController, SteeringEvent};
pub use transcriber::{
    SystemSpeechRecognizer, SystemSpeechStatus, UniversalTranscriber, VoiceProbeReport,
    VoiceProtocol, WhisperTranscriber, probe_voice_provider, system_speech_status,
};
pub use vad::{LocalVad, SpeechSegment, TARGET_SAMPLE_RATE, VadConfig};

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VoiceMode {
    PushToTalk,
    ContinuousVad,
    Disabled,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TranscriptChunk {
    pub text: String,
    pub is_final: bool,
}
