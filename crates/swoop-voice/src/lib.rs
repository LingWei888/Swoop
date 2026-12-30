//! Voice capture, local VAD with pre-roll buffering, keep-alive streaming ASR,
//! Whisper transcription, multi-language stop/correction/retraction detection,
//! speculative mid-turn steering, and continuous-listening bystander gating.

pub mod audio;
pub mod keepalive;
pub mod live_session;
pub mod live_transport;
#[cfg(feature = "live-webrtc")]
pub mod live_webrtc;
pub mod open_mic_gate;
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
pub use keepalive::{
    DEFAULT_CONNECT_TIMEOUT, DEFAULT_FINAL_COMMIT_TIMEOUT, DEFAULT_HEARTBEAT_INTERVAL,
    DEFAULT_IDLE_SLEEP_TIMEOUT, DEFAULT_PRE_ROLL_MS, KeepAliveConfig, KeepAliveMetrics,
    KeepAliveRealtimeWorker, KeepAliveState, PreRollRingBuffer,
};
pub use live_session::{
    LIVE_PCM_RATE, LiveSessionAdapter, LiveSessionCapabilities, LiveSessionEvent,
    LiveSessionProvider,
};
pub use live_transport::{
    LiveDecision, LiveStrategy, LiveTransportCapabilities, LiveTransportEvent, LiveTransportKind,
    MaskedVideoFrame, parse_live_datachannel_event,
};
#[cfg(feature = "live-webrtc")]
pub use live_webrtc::{
    MaskedFrameSlot, OPUS_PACKET_SAMPLES, WEBRTC_MAX_VIDEO_LONG_EDGE, WEBRTC_VIDEO_BITRATE_BPS,
    WEBRTC_VIDEO_FPS, WebRtcLiveConfig, WebRtcLiveSession, WebRtcVideoStats,
    masked_frame_to_even_yuv, webrtc_calls_url,
};
pub use open_mic_gate::{
    AddressedDecision, AddressedJudge, AddressedJudgeInput, ConversationTurn,
    DEFAULT_EXTERNAL_JUDGE_TIMEOUT, DEFAULT_MAX_CONTEXT_TURNS, DEFAULT_STANDBY_DURATION,
    FnAddressedJudge, GateMode, GateOutcome, HybridAddressedJudge, JudgeFuture,
    LocalRuleAddressedJudge, OpenMicGate, OpenMicGateConfig, SpeakerRole,
};
pub use phrases::{
    detect_retraction_phrase, is_correction_phrase, is_retraction_phrase, is_stop_phrase,
    parse_confirmation,
};
pub use realtime::{RealtimeVoiceEvent, RealtimeVoiceProtocol, RealtimeVoiceSession};
pub use steering::{ActionReversibility, SteeringController, SteeringEvent, UtterancePhase};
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
