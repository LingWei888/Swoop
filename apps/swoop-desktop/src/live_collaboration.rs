//! Optional task-scoped transport for live screen observations and speech steering.

use anyhow::{Context, Result, bail};
use std::collections::VecDeque;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};
use swoop_core::LiveScreenObservation;
use swoop_platform::PlatformBackend;
use swoop_storage::{SecretVault, VoiceConfig, resolve_secret};
use swoop_vision::{
    ImageBudget, PrivacyMaskConfig, ScreenFrame, apply_privacy_masks, encode_bgra_to_jpeg,
    frame_difference,
};
use swoop_voice::{
    LIVE_PCM_RATE, LiveSessionAdapter, LiveSessionEvent, LiveSessionProvider,
    RealtimeVoiceProtocol, SteeringController, stream_microphone_pcm16,
};
#[cfg(feature = "live-webrtc")]
use swoop_voice::{LiveTransportEvent, MaskedVideoFrame, WebRtcLiveConfig, WebRtcLiveSession};
use tokio::sync::{mpsc, watch};
use tokio::time::{MissedTickBehavior, interval, sleep, timeout};
use tracing::{info, warn};

const SCREEN_INTERVAL: Duration = Duration::from_millis(1250);
const SCREEN_TIMEOUT: Duration = Duration::from_secs(6);
const PING_INTERVAL: Duration = Duration::from_secs(5);
const MAX_FRAME_AGE: Duration = Duration::from_millis(650);
const RECONNECT_DELAYS: [Duration; 3] = [
    Duration::from_millis(300),
    Duration::from_secs(1),
    Duration::from_secs(3),
];
static MIC_IN_USE: AtomicBool = AtomicBool::new(false);
static SETTINGS_SHUTDOWN: OnceLock<watch::Sender<()>> = OnceLock::new();

fn settings_shutdown() -> &'static watch::Sender<()> {
    SETTINGS_SHUTDOWN.get_or_init(|| watch::channel(()).0)
}

pub fn stop_for_voice_settings_change() {
    settings_shutdown().send_replace(());
}

pub fn supports_live(voice: &VoiceConfig) -> bool {
    voice.engine == "model"
        && voice.find_provider(None).is_some_and(|provider| {
            RealtimeVoiceProtocol::parse(provider.effective_protocol())
                == Some(RealtimeVoiceProtocol::OpenAi)
        })
}

/// Prevent two recognizers from producing duplicate instructions from the same microphone input.
pub struct MicrophoneLease;

impl MicrophoneLease {
    pub fn try_acquire() -> Option<Self> {
        MIC_IN_USE
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .ok()
            .map(|_| Self)
    }
}

impl Drop for MicrophoneLease {
    fn drop(&mut self) {
        MIC_IN_USE.store(false, Ordering::Release);
    }
}

pub struct LiveCollaboration {
    endpoint: String,
    api_key: String,
    model: String,
    language: Option<String>,
    microphone: Option<String>,
    continuous_audio: bool,
    settings_shutdown: watch::Receiver<()>,
}

impl LiveCollaboration {
    pub fn from_voice(voice: &VoiceConfig, vault: &dyn SecretVault) -> Option<Self> {
        if !voice.live_collaboration || !supports_live(voice) {
            return None;
        }
        let provider = voice.find_provider(None)?;
        Some(Self {
            endpoint: provider.base_url.clone(),
            api_key: resolve_secret(vault, &provider.key_name)?,
            model: voice.live_model.clone(),
            language: (!voice.language.trim().is_empty()
                && !voice.language.eq_ignore_ascii_case("auto"))
            .then(|| voice.language.clone()),
            microphone: (!voice.microphone.trim().is_empty()).then(|| voice.microphone.clone()),
            continuous_audio: voice.mode == "continuous_vad",
            settings_shutdown: settings_shutdown().subscribe(),
        })
    }

    pub async fn run(
        self,
        platform: Arc<dyn PlatformBackend>,
        steering: Arc<SteeringController>,
        masks: PrivacyMaskConfig,
        observations: watch::Sender<Option<LiveScreenObservation>>,
        mut shutdown: watch::Receiver<()>,
    ) {
        #[cfg(feature = "live-webrtc")]
        {
            if self
                .try_run_webrtc(
                    platform.as_ref(),
                    steering.as_ref(),
                    &masks,
                    &observations,
                    &mut shutdown,
                )
                .await
            {
                return;
            }
        }

        let mut image_enabled = true;
        let mut settings_shutdown = self.settings_shutdown.clone();
        for attempt in 0..=RECONNECT_DELAYS.len() {
            let open = LiveSessionAdapter::connect(
                LiveSessionProvider::OpenAiRealtime,
                &self.endpoint,
                &self.api_key,
                &self.model,
                self.language.as_deref(),
            );
            let connected = tokio::select! {
                biased;
                _ = shutdown.changed() => return,
                _ = settings_shutdown.changed() => return,
                result = open => result,
            };
            match connected {
                Ok(mut session) => {
                    info!(attempt, "live collaboration session ready");
                    let result = tokio::select! {
                        biased;
                        _ = shutdown.changed() => None,
                        _ = settings_shutdown.changed() => None,
                        result = self.listen(&mut session, platform.as_ref(), steering.as_ref(), &masks, &observations, &mut image_enabled) => Some(result),
                    };
                    observations.send_replace(None);
                    let _ = timeout(Duration::from_millis(250), session.close()).await;
                    match result {
                        None | Some(Ok(())) => return,
                        Some(Err(err)) => {
                            warn!(attempt, error = %err, "live collaboration session ended")
                        }
                    }
                }
                Err(err) => warn!(attempt, error = %err, "live collaboration connection failed"),
            }
            let Some(delay) = RECONNECT_DELAYS.get(attempt) else {
                break;
            };
            tokio::select! {
                biased;
                _ = shutdown.changed() => return,
                _ = settings_shutdown.changed() => return,
                _ = sleep(*delay) => {}
            }
        }
        warn!("live collaboration retries exhausted; continuing the desktop task");
    }

    async fn listen(
        &self,
        session: &mut LiveSessionAdapter,
        platform: &dyn PlatformBackend,
        steering: &SteeringController,
        masks: &PrivacyMaskConfig,
        observations: &watch::Sender<Option<LiveScreenObservation>>,
        image_enabled: &mut bool,
    ) -> Result<()> {
        let mut screens = interval(SCREEN_INTERVAL);
        screens.set_missed_tick_behavior(MissedTickBehavior::Skip);
        let mut heartbeat = interval(PING_INTERVAL);
        heartbeat.set_missed_tick_behavior(MissedTickBehavior::Skip);
        let mut health = interval(Duration::from_millis(200));
        health.set_missed_tick_behavior(MissedTickBehavior::Skip);
        let mut next_ping = 0u64;
        let mut outstanding_ping = None;
        let mut last_frame = None;
        let mut pending_frame: Option<CapturedFrame> = None;
        let mut capture: Option<ScreenCapture<'_>> = None;
        let mut image_failures = 0;
        let mut mic = None;
        let mut mic_failed = false;
        let mut recent_transcripts = VecDeque::with_capacity(16);
        let (audio_tx, mut audio_rx) = mpsc::channel(5);
        let audio_gap = Arc::new(AtomicBool::new(false));
        let mut last_audio = Instant::now();

        loop {
            tokio::select! {
                incoming = session.next_event() => match incoming?.context("live service closed the connection")? {
                    LiveSessionEvent::Pong(payload) if outstanding_ping.is_some_and(|nonce: [u8; 8]| payload == nonce) => {
                        outstanding_ping = None;
                    }
                    LiveSessionEvent::ScreenObservation(text) => {
                        let Some(sent) = pending_frame.take() else { continue };
                        if let Some(text) = text {
                            image_failures = 0;
                            if sent.captured_at.elapsed() <= Duration::from_secs(5) {
                                observations.send_replace(Some(LiveScreenObservation {
                                    frame: sent.frame,
                                    captured_at: sent.captured_at,
                                    text,
                                }));
                            }
                        } else {
                            observations.send_replace(None);
                            last_frame = None;
                            image_failures += 1;
                        }
                    }
                    LiveSessionEvent::Transcript { item_id, text } if mic.is_some() && !audio_gap.load(Ordering::Acquire) => {
                        if let Some(id) = &item_id && recent_transcripts.contains(id) {
                            continue;
                        }
                        if !text.is_empty() {
                            steering.submit_live_input(&text);
                            if steering.is_stop_requested() {
                                return Ok(());
                            }
                        }
                        if let Some(id) = item_id {
                            session.delete_item(&id).await?;
                            if recent_transcripts.len() == 16 {
                                recent_transcripts.pop_front();
                            }
                            recent_transcripts.push_back(id);
                        }
                    }
                    LiveSessionEvent::TranscriptionFailed { item_id: Some(id) } => session.delete_item(&id).await?,
                    LiveSessionEvent::ProviderError => bail!("live service reported a session error"),
                    _ => {}
                },
                _ = heartbeat.tick() => {
                    if outstanding_ping.is_some() {
                        bail!("live service did not answer the heartbeat");
                    }
                    next_ping += 1;
                    let nonce = next_ping.to_be_bytes();
                    session.ping(nonce).await?;
                    outstanding_ping = Some(nonce);
                }
                _ = health.tick() => {
                    if platform.is_cancelled() || steering.is_stop_requested() {
                        return Ok(());
                    }
                    if *image_enabled && image_failures >= 2 {
                        *image_enabled = false;
                        warn!("live service rejected screen observations; disabling the image stream for this task");
                    }
                    if !*image_enabled && (!self.continuous_audio || mic_failed) {
                        return Ok(());
                    }
                    if pending_frame.as_ref().is_some_and(|frame| frame.captured_at.elapsed() > SCREEN_TIMEOUT) {
                        bail!("live screen observation timed out");
                    }
                    if audio_gap.load(Ordering::Acquire) {
                        bail!("live audio fell behind; clearing incomplete speech before reconnecting");
                    }
                    if self.continuous_audio && mic.is_none() && !mic_failed
                        && let Some(lease) = MicrophoneLease::try_acquire()
                    {
                        mic = Some(ActiveMicrophone::start(lease, self.microphone.clone(), audio_tx.clone(), audio_gap.clone()));
                        last_audio = Instant::now();
                    }
                    if mic.is_some() && last_audio.elapsed() >= Duration::from_secs(4) {
                        warn!("live microphone unavailable; continuing without live audio");
                        mic.take();
                        mic_failed = true;
                    }
                }
                audio = audio_rx.recv(), if mic.is_some() => {
                    let Some(audio) = audio else { continue };
                    if audio_gap.load(Ordering::Acquire) {
                        bail!("live audio fell behind; clearing incomplete speech before reconnecting");
                    }
                    last_audio = Instant::now();
                    session.send_audio_pcm16(&audio).await?;
                }
                _ = screens.tick(), if *image_enabled && capture.is_none() && pending_frame.is_none() => {
                    capture = Some(Box::pin(capture_screen(platform, masks, last_frame.clone())));
                }
                captured = async { capture.as_mut().expect("capture is pending").await }, if capture.is_some() => {
                    capture = None;
                    if let Some((frame, jpeg)) = captured
                        && frame.captured_at.elapsed() <= MAX_FRAME_AGE
                        && audio_rx.len() < 2
                    {
                        session.observe_frame(&jpeg).await?;
                        last_frame = Some(frame.frame.clone());
                        pending_frame = Some(frame);
                    }
                }
            }
        }
    }

    /// Optional WebRTC continuous H.264 10fps video + Opus audio transport (`--features live-webrtc`).
    ///
    /// Returns `true` if the task ended cleanly on WebRTC (shutdown/stop/completed), or `false`
    /// if the endpoint does not support WebRTC SDP negotiation so the caller falls back cleanly
    /// to WebSocket snapshots.
    #[cfg(feature = "live-webrtc")]
    async fn try_run_webrtc(
        &self,
        platform: &dyn PlatformBackend,
        steering: &SteeringController,
        masks: &PrivacyMaskConfig,
        observations: &watch::Sender<Option<LiveScreenObservation>>,
        shutdown: &mut watch::Receiver<()>,
    ) -> bool {
        // Plain `ws://` endpoints (such as local snapshot relays/tests) use WebSocket directly.
        if self.endpoint.starts_with("ws://") {
            return false;
        }
        let cfg = WebRtcLiveConfig::new(
            self.endpoint.clone(),
            self.api_key.clone(),
            self.model.clone(),
            self.language.clone(),
        );
        let mut settings_shutdown = self.settings_shutdown.clone();
        let connected = tokio::select! {
            biased;
            _ = shutdown.changed() => return true,
            _ = settings_shutdown.changed() => return true,
            res = WebRtcLiveSession::connect_default(&cfg) => res,
        };
        let mut session = match connected {
            Ok(s) => s,
            Err(err) => {
                info!(
                    error = %err,
                    "WebRTC live SDP unavailable on endpoint; falling back to WebSocket live snapshots"
                );
                return false;
            }
        };

        info!(
            video = %session.stats().negotiated_video,
            "WebRTC live H.264 10fps + Opus collaboration active (with pre-encode privacy masking)"
        );

        let result = tokio::select! {
            biased;
            _ = shutdown.changed() => Ok(()),
            _ = settings_shutdown.changed() => Ok(()),
            res = self.drive_webrtc_session(&mut session, platform, steering, masks, observations) => res,
        };
        observations.send_replace(None);
        session.close().await;
        if let Err(err) = result {
            warn!(error = %err, "WebRTC live collaboration ended; falling back to WebSocket");
            return false;
        }
        true
    }

    #[cfg(feature = "live-webrtc")]
    async fn drive_webrtc_session(
        &self,
        session: &mut WebRtcLiveSession,
        platform: &dyn PlatformBackend,
        steering: &SteeringController,
        masks: &PrivacyMaskConfig,
        observations: &watch::Sender<Option<LiveScreenObservation>>,
    ) -> Result<()> {
        let mut video_tick = interval(Duration::from_millis(100)); // up to 10 FPS
        video_tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
        let mut health = interval(Duration::from_millis(200));
        health.set_missed_tick_behavior(MissedTickBehavior::Skip);
        let mut latest_masked: Option<Arc<ScreenFrame>> = None;
        let mut mic = None;
        let mut mic_failed = false;
        let (audio_tx, mut audio_rx) = mpsc::channel(8);
        let audio_gap = Arc::new(AtomicBool::new(false));
        let mut last_audio = Instant::now();

        loop {
            tokio::select! {
                incoming = session.next_event() => {
                    let Some(event) = incoming else {
                        bail!("WebRTC live event stream closed");
                    };
                    match event {
                        LiveTransportEvent::TranscriptDelta { text, .. } if !text.is_empty() => {
                            steering.submit_partial_speech(&text);
                        }
                        LiveTransportEvent::TranscriptFinal { text, .. } if !text.is_empty() => {
                            steering.submit_live_input(&text);
                            if steering.is_stop_requested() {
                                return Ok(());
                            }
                        }
                        LiveTransportEvent::WatchedScreenEvent { summary, .. } => {
                            if let (Some(frame), Some(text)) = (latest_masked.clone(), summary) {
                                observations.send_replace(Some(LiveScreenObservation {
                                    frame,
                                    captured_at: Instant::now(),
                                    text,
                                }));
                            }
                        }
                        LiveTransportEvent::ScreenObservation(Some(text)) => {
                            if let Some(frame) = latest_masked.clone() {
                                observations.send_replace(Some(LiveScreenObservation {
                                    frame,
                                    captured_at: Instant::now(),
                                    text,
                                }));
                            }
                        }
                        LiveTransportEvent::Disconnected(why) => bail!("{why}"),
                        LiveTransportEvent::Warning(msg) => warn!(%msg, "WebRTC live warning"),
                        _ => {}
                    }
                }
                _ = health.tick() => {
                    if platform.is_cancelled() || steering.is_stop_requested() {
                        return Ok(());
                    }
                    if self.continuous_audio
                        && mic.is_none()
                        && !mic_failed
                        && let Some(lease) = MicrophoneLease::try_acquire()
                    {
                        mic = Some(ActiveMicrophone::start(
                            lease,
                            self.microphone.clone(),
                            audio_tx.clone(),
                            audio_gap.clone(),
                        ));
                        last_audio = Instant::now();
                    }
                    if mic.is_some() && last_audio.elapsed() >= Duration::from_secs(4) {
                        warn!("WebRTC live microphone unavailable; continuing video-only");
                        mic.take();
                        mic_failed = true;
                    }
                }
                audio = audio_rx.recv(), if mic.is_some() => {
                    let Some(pcm) = audio else { continue };
                    last_audio = Instant::now();
                    session.send_audio_pcm16(&pcm).await?;
                }
                _ = video_tick.tick() => {
                    if let Some(masked) = capture_masked_video_frame(platform, masks).await {
                        latest_masked = Some(masked.frame().clone());
                        session.push_masked_frame(masked);
                    }
                }
            }
        }
    }
}

#[cfg(feature = "live-webrtc")]
async fn capture_masked_video_frame(
    platform: &dyn PlatformBackend,
    masks: &PrivacyMaskConfig,
) -> Option<MaskedVideoFrame> {
    let mut windows = platform.list_visible_windows().ok()?;
    let frame = timeout(
        Duration::from_millis(90),
        platform.capture_primary_cached(80),
    )
    .await
    .ok()?
    .ok()?;
    windows.extend(platform.list_visible_windows().ok()?);
    let masks = masks.clone();
    tokio::task::spawn_blocking(move || MaskedVideoFrame::from_raw(frame, &windows, &masks).ok())
        .await
        .ok()
        .flatten()
}

struct CapturedFrame {
    frame: Arc<ScreenFrame>,
    captured_at: Instant,
}

type ScreenCapture<'a> =
    Pin<Box<dyn Future<Output = Option<(CapturedFrame, Vec<u8>)>> + Send + 'a>>;

async fn capture_screen(
    platform: &dyn PlatformBackend,
    masks: &PrivacyMaskConfig,
    previous: Option<Arc<ScreenFrame>>,
) -> Option<(CapturedFrame, Vec<u8>)> {
    let mut windows = platform.list_visible_windows().ok()?;
    let frame = timeout(Duration::from_millis(250), platform.capture_primary())
        .await
        .ok()?
        .ok()?;
    let captured_at = Instant::now();
    windows.extend(platform.list_visible_windows().ok()?);
    let masks = masks.clone();
    tokio::task::spawn_blocking(move || {
        let mut frame = frame.into_comparable().ok()?;
        apply_privacy_masks(&mut frame, &windows, &masks);
        if previous
            .as_ref()
            .and_then(|last| frame_difference(last, &frame))
            .is_some_and(|diff| diff < 0.002)
        {
            return None;
        }
        let jpeg = encode_bgra_to_jpeg(
            &frame.bytes,
            frame.width,
            frame.height,
            ImageBudget::Economy,
            60,
        )
        .ok()?;
        Some((
            CapturedFrame {
                frame: Arc::new(frame),
                captured_at,
            },
            jpeg.jpeg_bytes,
        ))
    })
    .await
    .ok()
    .flatten()
}

struct ActiveMicrophone(Arc<AtomicBool>);

impl ActiveMicrophone {
    fn start(
        lease: MicrophoneLease,
        name: Option<String>,
        audio: mpsc::Sender<Vec<i16>>,
        gap: Arc<AtomicBool>,
    ) -> Self {
        let active = Arc::new(AtomicBool::new(true));
        let recording = active.clone();
        tokio::task::spawn_blocking(move || {
            let _lease = lease;
            if let Err(err) = stream_microphone_pcm16(
                name.as_deref(),
                LIVE_PCM_RATE,
                || recording.load(Ordering::Acquire) && !audio.is_closed(),
                |chunk| {
                    if matches!(
                        audio.try_send(chunk),
                        Err(mpsc::error::TrySendError::Full(_))
                    ) {
                        gap.store(true, Ordering::Release);
                        recording.store(false, Ordering::Release);
                    }
                },
            ) {
                warn!(error = %err, "live microphone capture failed");
            }
        });
        Self(active)
    }
}

impl Drop for ActiveMicrophone {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::{SinkExt, StreamExt};
    use serde_json::{Value, json};
    use swoop_platform::MockPlatform;
    use swoop_vision::{FrameFormat, ScreenRect, WindowRegion};
    use tokio::net::{TcpListener, TcpStream};
    use tokio_tungstenite::{WebSocketStream, accept_async, tungstenite::Message};

    async fn ready(listener: &TcpListener) -> WebSocketStream<TcpStream> {
        let (stream, _) = listener.accept().await.unwrap();
        let mut socket = accept_async(stream).await.unwrap();
        let update = read_event(&mut socket).await;
        assert_eq!(update["type"], "session.update");
        assert_eq!(
            update["session"]["audio"]["input"]["turn_detection"]["create_response"],
            false
        );
        socket
            .send(Message::text(r#"{"type":"session.updated"}"#))
            .await
            .unwrap();
        socket
    }

    async fn read_event(socket: &mut WebSocketStream<TcpStream>) -> Value {
        loop {
            match socket.next().await.unwrap().unwrap() {
                Message::Text(text) => return serde_json::from_str(&text).unwrap(),
                Message::Ping(_) => socket.flush().await.unwrap(),
                message => panic!("unexpected websocket message: {message:?}"),
            }
        }
    }

    #[tokio::test]
    async fn live_session_reconnects_with_a_fresh_masked_frame_and_closes_on_request() {
        timeout(Duration::from_secs(5), async {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let endpoint = format!("ws://{}", listener.local_addr().unwrap());
            let desktop = Arc::new(MockPlatform::default());
            let display = desktop.list_displays().unwrap().remove(0);
            desktop.set_frame(ScreenFrame {
                display,
                width: 32,
                height: 32,
                bytes: vec![255; 32 * 32 * 4],
                format: FrameFormat::RawBgra,
            });
            desktop.set_visible_windows(vec![WindowRegion {
                process_name: "keepass.exe".into(),
                title: "Private".into(),
                bounds: ScreenRect { x: 0, y: 0, width: 16, height: 32 },
            }]);
            let (tx, mut rx) = watch::channel(None);
            let (task, shutdown) = watch::channel(());
            let (settings, settings_shutdown) = watch::channel(());
            let live = LiveCollaboration {
                endpoint,
                api_key: "local-test".into(),
                model: "test-conversation-model".into(),
                language: None,
                microphone: None,
                continuous_audio: false,
                settings_shutdown,
            };
            let live_task = tokio::spawn(live.run(desktop, Arc::new(SteeringController::new()), PrivacyMaskConfig::default(), tx, shutdown));

            let mut first = ready(&listener).await;
            let request = read_event(&mut first).await;
            assert_eq!(request["type"], "response.create");
            drop(first);

            let mut second = ready(&listener).await;
            let request = read_event(&mut second).await;
            assert_eq!(request["response"]["conversation"], "none");
            assert!(request["response"]["input"][0]["content"][0]["image_url"].as_str().unwrap().starts_with("data:image/jpeg;base64,"));
            second.send(Message::text(json!({
                "type": "response.done",
                "response": {"status": "completed", "metadata": {"purpose": "screen_observation"},
                    "output": [{"content": [{"type": "output_text", "text": "A window is visible."}]}]}
            }).to_string())).await.unwrap();
            rx.wait_for(Option::is_some).await.unwrap();
            {
                let observed = rx.borrow();
                let observation = observed.as_ref().unwrap();
                assert_eq!(observation.text, "A window is visible.");
                assert!(observation.frame.bytes[..3].iter().all(|channel| *channel < 32));
                assert_eq!(&observation.frame.bytes[31 * 4..31 * 4 + 3], &[255, 255, 255]);
            }
            // A steady screen does not spend another observation after the next capture tick.
            assert!(timeout(SCREEN_INTERVAL + Duration::from_millis(100), read_event(&mut second)).await.is_err());

            settings.send_replace(());
            assert!(matches!(second.next().await.unwrap().unwrap(), Message::Close(_)));
            live_task.await.unwrap();
            assert!(rx.borrow().is_none());
            drop(task);
        }).await.unwrap();
    }
}
