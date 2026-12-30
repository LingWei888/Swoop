//! Optional WebRTC live multimodal transport (`--features live-webrtc`):
//! - Continuous H.264 10fps screen video track (OpenH264 real-time encoding, PLI/FIR keyframe
//!   recovery, and mandatory pre-encode privacy black-box masking via [`MaskedVideoFrame`]).
//! - Low-latency 20ms Opus audio track (`24 kHz` mono VoIP).
//! - Bidirectional `"oai-events"` DataChannel carrying real-time transcripts, live decisions,
//!   and proactive `WATCHED` screen notifications.

use crate::live_session::LIVE_PCM_RATE;
use crate::live_transport::{
    LiveTransportCapabilities, LiveTransportEvent, LiveTransportKind, MaskedVideoFrame,
    parse_live_datachannel_event,
};
use anyhow::{Context, Result, anyhow, bail};
use openh264::OpenH264API;
use openh264::encoder::{
    BitRate, Complexity, Encoder, EncoderConfig, FrameRate, RateControlMode, UsageType,
};
use openh264::formats::{BgraSliceU8, YUVBuffer};
use reqwest::Client;
use reqwest::header::{AUTHORIZATION, CONTENT_TYPE, HeaderValue};
use serde_json::{Value, json};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use swoop_vision::ImageBudget;
use tokio::sync::mpsc;
use tracing::{debug, warn};
use webrtc::api::APIBuilder;
use webrtc::api::interceptor_registry::register_default_interceptors;
use webrtc::api::media_engine::{MIME_TYPE_H264, MIME_TYPE_OPUS, MediaEngine};
use webrtc::api::setting_engine::SettingEngine;
use webrtc::data_channel::RTCDataChannel;
use webrtc::data_channel::data_channel_message::DataChannelMessage;
use webrtc::interceptor::registry::Registry;
use webrtc::media::Sample;
use webrtc::peer_connection::RTCPeerConnection;
use webrtc::peer_connection::configuration::RTCConfiguration;
use webrtc::peer_connection::peer_connection_state::RTCPeerConnectionState;
use webrtc::peer_connection::sdp::session_description::RTCSessionDescription;
use webrtc::rtcp::payload_feedbacks::full_intra_request::FullIntraRequest;
use webrtc::rtcp::payload_feedbacks::picture_loss_indication::PictureLossIndication;
use webrtc::rtp::codecs::h264::H264Payloader;
use webrtc::rtp::packetizer::{Packetizer, new_packetizer};
use webrtc::rtp::sequence::new_random_sequencer;
use webrtc::rtp_transceiver::RTCPFeedback;
use webrtc::rtp_transceiver::RTCRtpTransceiverInit;
use webrtc::rtp_transceiver::rtp_codec::{
    RTCRtpCodecCapability, RTCRtpCodecParameters, RTPCodecType,
};
use webrtc::rtp_transceiver::rtp_transceiver_direction::RTCRtpTransceiverDirection;
use webrtc::track::track_local::track_local_static_rtp::TrackLocalStaticRTP;
use webrtc::track::track_local::track_local_static_sample::TrackLocalStaticSample;
use webrtc::track::track_local::{TrackLocal, TrackLocalWriter};

/// Target peak video frame rate while the desktop is actively changing (10 FPS).
pub const WEBRTC_VIDEO_FPS: u32 = 10;
/// Bitrate cap for sharp desktop UI text over H.264 (6 Mbps).
pub const WEBRTC_VIDEO_BITRATE_BPS: u32 = 6_000_000;
/// Maximum long-edge dimension sent over the continuous H.264 video track.
pub const WEBRTC_MAX_VIDEO_LONG_EDGE: u32 = 1280;
/// 20 ms Opus packet frame size at `LIVE_PCM_RATE` (24 kHz -> 480 samples).
pub const OPUS_PACKET_SAMPLES: usize = (LIVE_PCM_RATE as usize) / 50;

const SHARPEN_WINDOW: Duration = Duration::from_secs(1);
const STATIC_REPEAT_INTERVAL: Duration = Duration::from_millis(500);
const PERIODIC_KEYFRAME_INTERVAL: Duration = Duration::from_secs(3);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const READY_TIMEOUT: Duration = Duration::from_secs(8);

/// Configuration for establishing a [`WebRtcLiveSession`].
#[derive(Debug, Clone)]
pub struct WebRtcLiveConfig {
    /// Base HTTP/HTTPS API endpoint (e.g. `https://api.openai.com/v1`).
    pub base_url: String,
    pub api_key: String,
    pub model: String,
    pub language: Option<String>,
    /// Maximum video frame rate (clamped to `1..=15`, default 10 FPS).
    pub max_fps: u32,
    /// Video target bitrate in bps (default 6 Mbps).
    pub bitrate_bps: u32,
}

impl WebRtcLiveConfig {
    pub fn new(
        base_url: impl Into<String>,
        api_key: impl Into<String>,
        model: impl Into<String>,
        language: Option<String>,
    ) -> Self {
        Self {
            base_url: base_url.into(),
            api_key: api_key.into(),
            model: model.into(),
            language,
            max_fps: WEBRTC_VIDEO_FPS,
            bitrate_bps: WEBRTC_VIDEO_BITRATE_BPS,
        }
    }
}

/// Live telemetry snapshot for diagnostics and UI indicators.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WebRtcVideoStats {
    pub encoded_frames: u64,
    pub masked_frames_pushed: u64,
    pub keyframe_requests: u32,
    pub negotiated_video: String,
}

/// Thread-safe slot supplying exclusively privacy-masked frames to the H.264 encoder thread.
#[derive(Default)]
pub struct MaskedFrameSlot {
    latest: Mutex<Option<(u64, MaskedVideoFrame)>>,
    seq: AtomicU64,
}

impl MaskedFrameSlot {
    pub fn new() -> Self {
        Self::default()
    }

    /// Publish a freshly privacy-masked desktop frame for the H.264 encoder thread.
    pub fn push(&self, frame: MaskedVideoFrame) -> u64 {
        let next_seq = self.seq.fetch_add(1, Ordering::AcqRel) + 1;
        if let Ok(mut guard) = self.latest.lock() {
            *guard = Some((next_seq, frame));
        }
        next_seq
    }

    fn snapshot(&self) -> Option<(u64, MaskedVideoFrame)> {
        self.latest.lock().ok().and_then(|g| g.clone())
    }
}

/// Active WebRTC live session streaming H.264 masked desktop video, Opus audio, and JSON events.
pub struct WebRtcLiveSession {
    pc: Arc<RTCPeerConnection>,
    events_dc: Arc<RTCDataChannel>,
    audio_track: Arc<TrackLocalStaticSample>,
    opus_encoder: opus::Encoder,
    audio_remainder: Vec<i16>,
    frame_slot: Arc<MaskedFrameSlot>,
    events_rx: mpsc::UnboundedReceiver<LiveTransportEvent>,
    stop: Arc<AtomicBool>,
    encoded_frames: Arc<AtomicU64>,
    keyframe_requests: Arc<AtomicU32>,
    negotiated_video: String,
}

impl Drop for WebRtcLiveSession {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let pc = self.pc.clone();
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                let _ = pc.close().await;
            });
        }
    }
}

impl WebRtcLiveSession {
    pub fn capabilities() -> LiveTransportCapabilities {
        LiveTransportCapabilities {
            kind: LiveTransportKind::WebRtcMedia,
            audio_input: true,
            video_track_h264: true,
            image_snapshots: false,
            server_transcription: true,
            active_watch_decisions: true,
        }
    }

    /// Convenience connector building a standard HTTP client with 6s connect / 12s SDP timeouts.
    pub async fn connect_default(config: &WebRtcLiveConfig) -> Result<Self> {
        let http = Client::builder()
            .connect_timeout(Duration::from_secs(6))
            .timeout(Duration::from_secs(12))
            .build()
            .context("build HTTP client for WebRTC SDP negotiation")?;
        Self::connect(&http, config).await
    }

    /// Establish a WebRTC live session via SDP offer/answer over HTTP(S).
    ///
    /// Automatically negotiates H.264 video + Opus audio tracks and the `"oai-events"` DataChannel,
    /// and starts a background H.264 encoder thread fed exclusively by [`MaskedVideoFrame`]s.
    pub async fn connect(http: &Client, config: &WebRtcLiveConfig) -> Result<Self> {
        let mut media_engine = build_media_engine()?;
        let registry = register_default_interceptors(Registry::new(), &mut media_engine)?;
        let mut setting_engine = SettingEngine::default();
        setting_engine.set_ice_timeouts(
            Some(Duration::from_secs(5)),
            Some(Duration::from_secs(10)),
            Some(Duration::from_secs(2)),
        );
        let api = APIBuilder::new()
            .with_setting_engine(setting_engine)
            .with_media_engine(media_engine)
            .with_interceptor_registry(registry)
            .build();

        let pc = Arc::new(api.new_peer_connection(RTCConfiguration::default()).await?);
        let audio_track = Arc::new(TrackLocalStaticSample::new(
            RTCRtpCodecCapability {
                mime_type: MIME_TYPE_OPUS.to_owned(),
                ..Default::default()
            },
            "microphone".to_owned(),
            "swoop-live".to_owned(),
        ));
        let video_track = Arc::new(TrackLocalStaticRTP::new(
            RTCRtpCodecCapability {
                mime_type: MIME_TYPE_H264.to_owned(),
                ..Default::default()
            },
            "screen".to_owned(),
            "swoop-live".to_owned(),
        ));

        let stop = Arc::new(AtomicBool::new(false));
        let force_keyframe = Arc::new(AtomicBool::new(true));
        let keyframe_requests = Arc::new(AtomicU32::new(0));
        let encoded_frames = Arc::new(AtomicU64::new(0));
        let frame_slot = Arc::new(MaskedFrameSlot::new());
        let (events_tx, events_rx) = mpsc::unbounded_channel();

        // Drain audio RTCP reports so WebRTC interceptors stay healthy.
        let audio_sender = pc
            .add_track(audio_track.clone() as Arc<dyn TrackLocal + Send + Sync>)
            .await?;
        tokio::spawn(async move { while audio_sender.read_rtcp().await.is_ok() {} });

        // Monitor video RTCP feedback for PLI / FIR keyframe requests.
        let video_init = RTCRtpTransceiverInit {
            direction: RTCRtpTransceiverDirection::Sendonly,
            send_encodings: Vec::new(),
        };
        let video_sender = pc
            .add_transceiver_from_track(
                video_track.clone() as Arc<dyn TrackLocal + Send + Sync>,
                Some(video_init),
            )
            .await?
            .sender()
            .await;
        {
            let kf_flag = force_keyframe.clone();
            let kf_count = keyframe_requests.clone();
            tokio::spawn(async move {
                while let Ok((packets, _)) = video_sender.read_rtcp().await {
                    if packets.iter().any(|p| {
                        p.as_any().is::<PictureLossIndication>()
                            || p.as_any().is::<FullIntraRequest>()
                    }) {
                        kf_count.fetch_add(1, Ordering::Relaxed);
                        kf_flag.store(true, Ordering::Release);
                    }
                }
            });
        }

        // Drain any inbound media tracks cleanly (assistant audio playback stays muted).
        pc.on_track(Box::new(|track, _, _| {
            tokio::spawn(async move { while track.read_rtp().await.is_ok() {} });
            Box::pin(async {})
        }));

        let events_dc = pc.create_data_channel("oai-events", None).await?;
        {
            let tx = events_tx.clone();
            events_dc.on_message(Box::new(move |msg: DataChannelMessage| {
                let text = String::from_utf8_lossy(&msg.data);
                if let Ok(val) = serde_json::from_str::<Value>(&text) {
                    for ev in parse_live_datachannel_event(&val) {
                        let _ = tx.send(ev);
                    }
                }
                Box::pin(async {})
            }));
        }
        {
            let tx = events_tx.clone();
            let stop_flag = stop.clone();
            pc.on_peer_connection_state_change(Box::new(move |state| {
                if matches!(
                    state,
                    RTCPeerConnectionState::Failed | RTCPeerConnectionState::Closed
                ) && !stop_flag.load(Ordering::Acquire)
                {
                    let _ = tx.send(LiveTransportEvent::Disconnected(format!(
                        "WebRTC peer connection state: {state}"
                    )));
                }
                Box::pin(async {})
            }));
        }

        let opus_encoder =
            opus::Encoder::new(LIVE_PCM_RATE, opus::Channels::Mono, opus::Application::Voip)
                .context("initialize Opus VoIP encoder")?;

        let offer = pc.create_offer(None).await?;
        let mut gathering = pc.gathering_complete_promise().await;
        pc.set_local_description(offer).await?;
        let _ = tokio::time::timeout(Duration::from_secs(3), gathering.recv()).await;
        let local_sdp = pc
            .local_description()
            .await
            .context("WebRTC local SDP missing")?
            .sdp;

        let sdp_url = webrtc_calls_url(&config.base_url, &config.model)?;
        let session_payload = build_webrtc_session_config(config);
        let auth_header = HeaderValue::from_str(&format!("Bearer {}", config.api_key.trim()))
            .context("invalid API key for WebRTC live session")?;

        let response = tokio::time::timeout(
            CONNECT_TIMEOUT,
            http.post(&sdp_url)
                .header(AUTHORIZATION, auth_header)
                .header(CONTENT_TYPE, "application/json")
                .json(&json!({
                    "session": session_payload,
                    "transport": {
                        "type": "webrtc",
                        "sdp": local_sdp
                    }
                }))
                .send(),
        )
        .await
        .context("WebRTC SDP exchange timed out")?
        .context("WebRTC SDP exchange request failed")?;

        let status = response.status();
        let body_text = response.text().await.unwrap_or_default();
        if !status.is_success() {
            bail!(
                "WebRTC live endpoint rejected SDP offer with HTTP {status}: {}",
                body_text.chars().take(320).collect::<String>()
            );
        }

        let answer_sdp = extract_answer_sdp(&body_text)?;
        let negotiated_video = summarize_negotiated_video(&answer_sdp);
        pc.set_remote_description(RTCSessionDescription::answer(answer_sdp)?)
            .await
            .context("apply remote WebRTC SDP answer")?;

        // Bounded RTP video queue: stale frames are dropped and trigger a fresh IDR keyframe.
        let (vtx, mut vrx) = mpsc::channel::<(Vec<u8>, Instant)>(3);
        tokio::spawn(async move {
            let mut packetizer = new_packetizer(
                1200,
                0,
                0,
                Box::<H264Payloader>::default(),
                Box::new(new_random_sequencer()),
                90_000,
            );
            let mut prev_ts: Option<Instant> = None;
            while let Some((nal_bytes, captured_at)) = vrx.recv().await {
                if let Some(prev) = prev_ts.replace(captured_at) {
                    let delta_90k = (captured_at.saturating_duration_since(prev).as_secs_f64()
                        * 90_000.0) as u32;
                    packetizer.skip_samples(delta_90k);
                }
                if let Ok(packets) = packetizer.packetize(&nal_bytes.into(), 0) {
                    for pkt in packets {
                        let _ = video_track.write_rtp(&pkt).await;
                    }
                }
            }
        });

        let enc_slot = frame_slot.clone();
        let enc_stop = stop.clone();
        let enc_kf = force_keyframe.clone();
        let enc_count = encoded_frames.clone();
        let fps = config.max_fps.clamp(1, 15);
        let bitrate = config.bitrate_bps.clamp(500_000, 12_000_000);
        std::thread::Builder::new()
            .name("swoop-webrtc-h264".to_owned())
            .spawn(move || {
                if let Err(err) = run_h264_encoder_loop(
                    &enc_slot,
                    &enc_stop,
                    &enc_kf,
                    &enc_count,
                    fps,
                    bitrate,
                    |nal, ts| match vtx.try_send((nal, ts)) {
                        Ok(()) => true,
                        Err(mpsc::error::TrySendError::Full(_)) => {
                            enc_kf.store(true, Ordering::Release);
                            true
                        }
                        Err(mpsc::error::TrySendError::Closed(_)) => false,
                    },
                ) {
                    warn!(error = %err, "WebRTC H.264 encoder thread exited");
                }
            })
            .context("spawn WebRTC H.264 encoder thread")?;

        let mut session = Self {
            pc,
            events_dc,
            audio_track,
            opus_encoder,
            audio_remainder: Vec::with_capacity(OPUS_PACKET_SAMPLES * 2),
            frame_slot,
            events_rx,
            stop,
            encoded_frames,
            keyframe_requests,
            negotiated_video: negotiated_video.clone(),
        };

        // Wait briefly for the DataChannel / session readiness confirmation.
        tokio::time::timeout(READY_TIMEOUT, async {
            while let Some(ev) = session.next_event().await {
                match ev {
                    LiveTransportEvent::Ready { .. } => return Ok(()),
                    LiveTransportEvent::Disconnected(why) => {
                        bail!("WebRTC live session closed before ready: {why}")
                    }
                    _ => {}
                }
            }
            Err(anyhow!("WebRTC live session ended before becoming ready"))
        })
        .await
        .context("WebRTC live readiness timed out")??;

        force_keyframe.store(true, Ordering::Release);
        debug!(video = %negotiated_video, "WebRTC live H.264 + Opus session active");
        Ok(session)
    }

    /// Supply a newly privacy-masked desktop frame to the continuous H.264 video track.
    pub fn push_masked_frame(&self, frame: MaskedVideoFrame) -> u64 {
        self.frame_slot.push(frame)
    }

    /// Encode mono PCM16 (`LIVE_PCM_RATE = 24 kHz`) into 20 ms Opus frames and send over RTP.
    pub async fn send_audio_pcm16(&mut self, samples_24khz: &[i16]) -> Result<()> {
        if samples_24khz.is_empty() {
            return Ok(());
        }
        self.audio_remainder.extend_from_slice(samples_24khz);
        while self.audio_remainder.len() >= OPUS_PACKET_SAMPLES {
            let packet_pcm: Vec<i16> = self.audio_remainder.drain(..OPUS_PACKET_SAMPLES).collect();
            let opus_bytes = self
                .opus_encoder
                .encode_vec(&packet_pcm, 1500)
                .context("encode 20ms Opus audio frame")?;
            self.audio_track
                .write_sample(&Sample {
                    data: opus_bytes.into(),
                    duration: Duration::from_millis(20),
                    ..Default::default()
                })
                .await
                .context("write Opus RTP sample")?;
        }
        Ok(())
    }

    /// Send a structured JSON control event over the `"oai-events"` DataChannel.
    pub async fn send_event(&self, event: Value) -> Result<()> {
        self.events_dc
            .send_text(event.to_string())
            .await
            .context("send WebRTC DataChannel JSON event")?;
        Ok(())
    }

    /// Receive the next parsed [`LiveTransportEvent`] from the DataChannel or connection monitor.
    pub async fn next_event(&mut self) -> Option<LiveTransportEvent> {
        self.events_rx.recv().await
    }

    /// Current video encoder and privacy-masking telemetry snapshot.
    pub fn stats(&self) -> WebRtcVideoStats {
        WebRtcVideoStats {
            encoded_frames: self.encoded_frames.load(Ordering::Relaxed),
            masked_frames_pushed: self.frame_slot.seq.load(Ordering::Relaxed),
            keyframe_requests: self.keyframe_requests.load(Ordering::Relaxed),
            negotiated_video: self.negotiated_video.clone(),
        }
    }

    /// Gracefully stop the encoder thread and close the WebRTC peer connection.
    pub async fn close(self) {
        self.stop.store(true, Ordering::Release);
        let _ = self.pc.close().await;
    }
}

/// Convert a [`MaskedVideoFrame`] into an even-dimension [`YUVBuffer`] suitable for OpenH264.
///
/// Downscales large screens cleanly to [`WEBRTC_MAX_VIDEO_LONG_EDGE`] while ensuring both width
/// and height are even (required by I420 YUV encoding).
pub fn masked_frame_to_even_yuv(frame: &MaskedVideoFrame) -> Result<(YUVBuffer, u32, u32)> {
    let src_w = frame.width().max(2);
    let src_h = frame.height().max(2);
    let src_bytes = frame.bgra_bytes();

    // Scale down large 2K/4K desktops to crisp 1280px long-edge for fast 10fps real-time H.264.
    let (bgra, w, h) = if src_w.max(src_h) > WEBRTC_MAX_VIDEO_LONG_EDGE {
        let (target_w, target_h) = ImageBudget::Economy.fit_dimensions(src_w, src_h);
        let resized = resize_bgra_bilinear(src_bytes, src_w, src_h, target_w, target_h);
        (resized, target_w, target_h)
    } else {
        (src_bytes.to_vec(), src_w, src_h)
    };

    let even_w = (w & !1).max(2) as usize;
    let even_h = (h & !1).max(2) as usize;
    if even_w == w as usize && even_h == h as usize {
        return Ok((
            YUVBuffer::from_bgra8_source(BgraSliceU8::new(&bgra, (even_w, even_h))),
            even_w as u32,
            even_h as u32,
        ));
    }

    let mut cropped = Vec::with_capacity(even_w * even_h * 4);
    for row in bgra.chunks_exact((w as usize) * 4).take(even_h) {
        cropped.extend_from_slice(&row[..even_w * 4]);
    }
    Ok((
        YUVBuffer::from_bgra8_source(BgraSliceU8::new(&cropped, (even_w, even_h))),
        even_w as u32,
        even_h as u32,
    ))
}

fn resize_bgra_bilinear(src: &[u8], src_w: u32, src_h: u32, dst_w: u32, dst_h: u32) -> Vec<u8> {
    let dst_w = dst_w.max(2);
    let dst_h = dst_h.max(2);
    let mut out = vec![0u8; (dst_w as usize) * (dst_h as usize) * 4];
    let sw = src_w as usize;
    let sh = src_h as usize;
    let dw = dst_w as usize;
    let dh = dst_h as usize;

    for dy in 0..dh {
        let sy = (dy * sh / dh).min(sh - 1);
        let src_row = sy * sw * 4;
        let dst_row = dy * dw * 4;
        for dx in 0..dw {
            let sx = (dx * sw / dw).min(sw - 1);
            let s = src_row + sx * 4;
            let d = dst_row + dx * 4;
            if s + 4 <= src.len() && d + 4 <= out.len() {
                out[d..d + 4].copy_from_slice(&src[s..s + 4]);
            }
        }
    }
    out
}

fn create_h264_encoder(fps: u32, bitrate_bps: u32) -> Result<Encoder> {
    let cfg = EncoderConfig::new()
        .bitrate(BitRate::from_bps(bitrate_bps))
        .max_frame_rate(FrameRate::from_hz(fps as f32))
        .rate_control_mode(RateControlMode::Bitrate)
        .usage_type(UsageType::CameraVideoRealTime)
        .complexity(Complexity::Low)
        .skip_frames(true);
    Encoder::with_api_config(OpenH264API::from_source(), cfg)
        .context("initialize OpenH264 real-time encoder")
}

fn run_h264_encoder_loop(
    slot: &MaskedFrameSlot,
    stop: &AtomicBool,
    force_keyframe: &AtomicBool,
    encoded_frames: &AtomicU64,
    fps: u32,
    bitrate_bps: u32,
    mut emit: impl FnMut(Vec<u8>, Instant) -> bool,
) -> Result<()> {
    let mut encoder = create_h264_encoder(fps, bitrate_bps)?;
    let mut last_seq: u64 = 0;
    let mut cached_yuv: Option<(YUVBuffer, u32, u32)> = None;
    let mut last_change = Instant::now();
    let mut last_sent: Option<Instant> = None;
    let mut last_keyframe = Instant::now();
    let cadence = Duration::from_secs_f64(1.0 / (fps.max(1) as f64));

    while !stop.load(Ordering::Acquire) {
        let tick_start = Instant::now();
        if let Some((seq, masked)) = slot.snapshot() {
            if seq != last_seq {
                let (yuv, w, h) = masked_frame_to_even_yuv(&masked)?;
                // Recreate encoder cleanly if monitor switch changed video resolution.
                if let Some((_, pw, ph)) = &cached_yuv
                    && (*pw != w || *ph != h)
                {
                    encoder = create_h264_encoder(fps, bitrate_bps)?;
                    force_keyframe.store(true, Ordering::Release);
                }
                cached_yuv = Some((yuv, w, h));
                last_seq = seq;
                last_change = tick_start;
            }

            let should_send = tick_start.saturating_duration_since(last_change) < SHARPEN_WINDOW
                || last_sent.is_none_or(|t| {
                    tick_start.saturating_duration_since(t) >= STATIC_REPEAT_INTERVAL
                })
                || force_keyframe.load(Ordering::Acquire);

            if should_send && let Some((yuv, _, _)) = &cached_yuv {
                if force_keyframe.swap(false, Ordering::AcqRel)
                    || tick_start.saturating_duration_since(last_keyframe)
                        >= PERIODIC_KEYFRAME_INTERVAL
                {
                    encoder.force_intra_frame();
                    last_keyframe = tick_start;
                }
                let bitstream = encoder.encode(yuv)?.to_vec();
                last_sent = Some(tick_start);
                if !bitstream.is_empty() {
                    encoded_frames.fetch_add(1, Ordering::Relaxed);
                    if !emit(bitstream, tick_start) {
                        break;
                    }
                }
            }
        }
        std::thread::sleep(cadence.saturating_sub(tick_start.elapsed()));
    }
    Ok(())
}

fn build_media_engine() -> Result<MediaEngine> {
    let mut engine = MediaEngine::default();
    let opus_cap = RTCRtpCodecCapability {
        mime_type: MIME_TYPE_OPUS.to_owned(),
        clock_rate: 48_000,
        channels: 2,
        sdp_fmtp_line: "minptime=10;useinbandfec=1".to_owned(),
        rtcp_feedback: Vec::new(),
    };
    engine.register_codec(
        RTCRtpCodecParameters {
            capability: opus_cap,
            payload_type: 111,
            ..Default::default()
        },
        RTPCodecType::Audio,
    )?;

    let h264_fb = vec![
        RTCPFeedback {
            typ: "nack".to_owned(),
            parameter: String::new(),
        },
        RTCPFeedback {
            typ: "nack".to_owned(),
            parameter: "pli".to_owned(),
        },
        RTCPFeedback {
            typ: "ccm".to_owned(),
            parameter: "fir".to_owned(),
        },
    ];
    let h264_cap = RTCRtpCodecCapability {
        mime_type: MIME_TYPE_H264.to_owned(),
        clock_rate: 90_000,
        channels: 0,
        sdp_fmtp_line: "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42e01f"
            .to_owned(),
        rtcp_feedback: h264_fb,
    };
    engine.register_codec(
        RTCRtpCodecParameters {
            capability: h264_cap,
            payload_type: 102,
            ..Default::default()
        },
        RTPCodecType::Video,
    )?;
    Ok(engine)
}

/// Build the HTTP(S) WebRTC SDP call negotiation endpoint from a provider base URL.
pub fn webrtc_calls_url(base_url: &str, model: &str) -> Result<String> {
    let trimmed = base_url.trim().trim_end_matches('/');
    anyhow::ensure!(!trimmed.is_empty(), "WebRTC live base_url is empty");
    let http_base = trimmed
        .strip_prefix("wss://")
        .map(|rest| format!("https://{rest}"))
        .or_else(|| {
            trimmed
                .strip_prefix("ws://")
                .map(|rest| format!("http://{rest}"))
        })
        .unwrap_or_else(|| trimmed.to_string());
    let base_no_query = http_base.split('?').next().unwrap_or(&http_base);
    let endpoint = if base_no_query.ends_with("/realtime/calls")
        || base_no_query.ends_with("/live/sessions")
    {
        base_no_query.to_string()
    } else if base_no_query.ends_with("/realtime") {
        format!("{base_no_query}/calls")
    } else {
        format!("{}/realtime/calls", base_no_query.trim_end_matches('/'))
    };
    let model = model.trim();
    if model.is_empty() {
        Ok(endpoint)
    } else {
        Ok(format!("{endpoint}?model={}", model.replace(' ', "%20")))
    }
}

fn build_webrtc_session_config(config: &WebRtcLiveConfig) -> Value {
    let mut transcription = json!({ "model": "gpt-4o-mini-transcribe" });
    if let Some(lang) = config.language.as_deref().filter(|s| !s.trim().is_empty()) {
        transcription["language"] = json!(lang);
    }
    json!({
        "type": "realtime",
        "model": config.model,
        "store": false,
        "output_modalities": ["text"],
        "audio": {
            "input": {
                "format": { "type": "audio/pcm", "rate": LIVE_PCM_RATE },
                "transcription": transcription,
                "turn_detection": {
                    "type": "server_vad",
                    "create_response": false,
                    "interrupt_response": false
                }
            }
        }
    })
}

fn extract_answer_sdp(body: &str) -> Result<String> {
    let trimmed = body.trim();
    if trimmed.starts_with("v=0") {
        return Ok(trimmed.to_string());
    }
    let val: Value = serde_json::from_str(trimmed)
        .context("WebRTC SDP endpoint returned neither raw SDP nor JSON")?;
    val.pointer("/transport/sdp")
        .or_else(|| val.get("sdp"))
        .and_then(Value::as_str)
        .map(str::to_string)
        .context("WebRTC SDP JSON response missing 'sdp' field")
}

fn summarize_negotiated_video(sdp: &str) -> String {
    let Some(video_section) = sdp.split("m=").find(|s| s.starts_with("video")) else {
        return "no video".to_string();
    };
    video_section
        .lines()
        .filter(|line| {
            [
                "video",
                "a=rtpmap",
                "a=fmtp",
                "a=recvonly",
                "a=inactive",
                "a=rtcp-fb",
            ]
            .iter()
            .any(|prefix| line.starts_with(prefix))
        })
        .collect::<Vec<_>>()
        .join(" | ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use openh264::formats::YUVSource;
    use swoop_vision::{
        DisplayInfo, FrameFormat, PrivacyMaskConfig, ScreenFrame, ScreenRect, WindowRegion,
    };

    #[test]
    fn h264_encodes_privacy_masked_even_and_odd_frames_and_opus_encodes_20ms_pcm() {
        // Use odd dimensions (65x49) to exercise even-cropping and privacy masking prior to YUV.
        let raw = ScreenFrame {
            display: DisplayInfo {
                id: "disp-test".into(),
                name: "Test".into(),
                bounds: ScreenRect {
                    x: 0,
                    y: 0,
                    width: 65,
                    height: 49,
                },
                scale_factor: 1.0,
                is_primary: true,
            },
            width: 65,
            height: 49,
            bytes: vec![235u8; 65 * 49 * 4],
            format: FrameFormat::RawBgra,
        };
        let windows = vec![WindowRegion {
            process_name: "bitwarden.exe".into(),
            title: "Vault".into(),
            bounds: ScreenRect {
                x: 0,
                y: 0,
                width: 32,
                height: 49,
            },
        }];

        let masked = MaskedVideoFrame::from_raw(raw, &windows, &PrivacyMaskConfig::default())
            .expect("mask sensitive window");
        assert_eq!(masked.mask_report().masked_windows.len(), 1);

        let (yuv, ew, eh) = masked_frame_to_even_yuv(&masked).expect("convert to even YUV");
        assert_eq!((ew, eh), (64, 48));
        // Top-left masked pixel must have very low Y luminance; right-side unmasked pixel stays bright.
        let y_plane = yuv.y();
        assert!(
            y_plane[0] < 40,
            "expected masked region to be dark, got Y={}",
            y_plane[0]
        );
        assert!(
            y_plane[50] > 180,
            "expected unmasked region to stay bright, got Y={}",
            y_plane[50]
        );

        let mut h264 = create_h264_encoder(WEBRTC_VIDEO_FPS, WEBRTC_VIDEO_BITRATE_BPS)
            .expect("init OpenH264 encoder");
        h264.force_intra_frame();
        let bitstream = h264.encode(&yuv).expect("encode H.264 IDR frame").to_vec();
        assert!(
            bitstream.len() > 16,
            "expected non-empty H.264 bitstream, got {} bytes",
            bitstream.len()
        );

        let mut opus_enc =
            opus::Encoder::new(LIVE_PCM_RATE, opus::Channels::Mono, opus::Application::Voip)
                .expect("init Opus encoder");
        let pcm = vec![1200i16; OPUS_PACKET_SAMPLES];
        let opus_pkt = opus_enc.encode_vec(&pcm, 1500).expect("encode 20ms Opus");
        assert!(!opus_pkt.is_empty());
    }

    #[test]
    fn webrtc_calls_url_normalizes_http_and_ws_endpoints() {
        assert_eq!(
            webrtc_calls_url("https://api.openai.com/v1", "gpt-realtime").unwrap(),
            "https://api.openai.com/v1/realtime/calls?model=gpt-realtime"
        );
        assert_eq!(
            webrtc_calls_url("wss://example.com/v1/realtime", "live-1").unwrap(),
            "https://example.com/v1/realtime/calls?model=live-1"
        );
        assert_eq!(
            webrtc_calls_url("http://127.0.0.1:8080/v1/realtime/calls", "").unwrap(),
            "http://127.0.0.1:8080/v1/realtime/calls"
        );
    }
}
