//! Cross-press keep-alive streaming ASR worker.
//!
//! Eliminates per-keypress WebSocket cold-start latency by maintaining a warm standby connection
//! across push-to-talk presses or continuous-listening utterances:
//! - Never transmits silent audio frames while idle (no idle ASR audio billing).
//! - Sends lightweight WebSocket Ping heartbeats every 15 seconds while in hot standby.
//! - Automatically sleeps (closes the socket) after 10 minutes of inactivity.
//! - Automatically reconnects before the next utterance if the socket sleeps or drops.
//! - Retains a 300 ms pre-speech PCM16 ring buffer so opening syllables are never clipped.
//! - Emits real-time `Partial` and `Final` events and commits with timeout recovery on stream end.

use crate::TARGET_SAMPLE_RATE;
use crate::realtime::{
    RealtimeVoiceEvent, RealtimeVoiceProtocol, connect_realtime_socket, message_json,
    parse_transcription_event, resample_pcm16, send_json,
};
use anyhow::{Context, Result, anyhow};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use futures_util::{SinkExt, StreamExt};
use serde_json::json;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::net::TcpStream;
use tokio::sync::{mpsc, oneshot};
use tokio::time::Instant;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};
use tracing::{debug, warn};

/// Default WebSocket keep-alive Ping interval during hot standby (15 seconds).
pub const DEFAULT_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(15);
/// Default inactivity window before closing the standby socket (10 minutes).
pub const DEFAULT_IDLE_SLEEP_TIMEOUT: Duration = Duration::from_secs(600);
/// Default timeout waiting for the provider's final transcript after `input_audio_buffer.commit`.
pub const DEFAULT_FINAL_COMMIT_TIMEOUT: Duration = Duration::from_secs(3);
/// Default WebSocket connection handshake timeout.
pub const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(8);
/// Default pre-speech ring buffer duration (300 ms).
pub const DEFAULT_PRE_ROLL_MS: u32 = 300;

/// Configuration for [`KeepAliveRealtimeWorker`].
#[derive(Debug, Clone)]
pub struct KeepAliveConfig {
    pub base_url: String,
    pub api_key: String,
    pub model: String,
    pub language: Option<String>,
    pub protocol: RealtimeVoiceProtocol,
    /// Interval between WebSocket Ping keep-alive frames in `HotStandby`.
    pub heartbeat_interval: Duration,
    /// Idle time without utterance activity before entering `Dormant` sleep.
    pub idle_sleep_timeout: Duration,
    /// Maximum time to wait for a `Final` transcript after sending `input_audio_buffer.commit`.
    pub final_commit_timeout: Duration,
    /// Timeout for establishing/re-establishing the WebSocket connection.
    pub connect_timeout: Duration,
    /// Pre-speech ring buffer length in milliseconds (default 300 ms).
    pub pre_roll_ms: u32,
    /// Incoming mono PCM16 sample rate from microphone/VAD (default 16 kHz).
    pub input_sample_rate: u32,
}

impl KeepAliveConfig {
    pub fn new(
        base_url: impl Into<String>,
        api_key: impl Into<String>,
        model: impl Into<String>,
        language: Option<String>,
        protocol: RealtimeVoiceProtocol,
    ) -> Self {
        Self {
            base_url: base_url.into(),
            api_key: api_key.into(),
            model: model.into(),
            language,
            protocol,
            heartbeat_interval: DEFAULT_HEARTBEAT_INTERVAL,
            idle_sleep_timeout: DEFAULT_IDLE_SLEEP_TIMEOUT,
            final_commit_timeout: DEFAULT_FINAL_COMMIT_TIMEOUT,
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
            pre_roll_ms: DEFAULT_PRE_ROLL_MS,
            input_sample_rate: TARGET_SAMPLE_RATE,
        }
    }

    pub fn with_heartbeat_interval(mut self, interval: Duration) -> Self {
        self.heartbeat_interval = interval.max(Duration::from_millis(10));
        self
    }

    pub fn with_idle_sleep_timeout(mut self, timeout: Duration) -> Self {
        self.idle_sleep_timeout = timeout.max(Duration::from_millis(20));
        self
    }

    pub fn with_final_commit_timeout(mut self, timeout: Duration) -> Self {
        self.final_commit_timeout = timeout.max(Duration::from_millis(20));
        self
    }

    pub fn with_connect_timeout(mut self, timeout: Duration) -> Self {
        self.connect_timeout = timeout.max(Duration::from_millis(50));
        self
    }

    pub fn with_pre_roll_ms(mut self, pre_roll_ms: u32) -> Self {
        self.pre_roll_ms = pre_roll_ms;
        self
    }

    pub fn with_input_sample_rate(mut self, sample_rate: u32) -> Self {
        self.input_sample_rate = sample_rate.max(8_000);
        self
    }
}

/// Lifecycle state of [`KeepAliveRealtimeWorker`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeepAliveState {
    /// Not connected yet or sleeping after inactivity timeout.
    Dormant,
    /// Connected and configured; idle with no audio frames transmitted (Ping heartbeat only).
    HotStandby,
    /// Actively streaming audio frames for an utterance.
    Streaming,
    /// End of audio received; `input_audio_buffer.commit` sent, awaiting final transcript.
    Committing,
    /// Connection dropped unexpectedly; will automatically reconnect before the next utterance.
    Disconnected,
    /// Worker loop has shut down.
    Shutdown,
}

/// Observable operational metrics for diagnostics and UI indicators.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct KeepAliveMetrics {
    pub connect_count: u64,
    pub reconnect_count: u64,
    pub heartbeat_pings_sent: u64,
    pub idle_sleeps: u64,
    pub utterances_completed: u64,
    pub commit_timeouts: u64,
    pub pre_roll_samples_flushed: u64,
}

/// Fixed-duration circular ring buffer holding pre-speech PCM16 samples so first syllables
/// are preserved when the user begins speaking or presses the push-to-talk hotkey.
#[derive(Debug, Clone)]
pub struct PreRollRingBuffer {
    buffer: VecDeque<i16>,
    capacity: usize,
}

impl PreRollRingBuffer {
    pub fn new(sample_rate: u32, duration_ms: u32) -> Self {
        let capacity = (sample_rate as usize) * (duration_ms as usize) / 1000;
        Self {
            buffer: VecDeque::with_capacity(capacity),
            capacity,
        }
    }

    /// Append mono PCM16 samples, evicting the oldest samples if capacity is exceeded.
    pub fn push(&mut self, samples: &[i16]) {
        if self.capacity == 0 || samples.is_empty() {
            return;
        }
        if samples.len() >= self.capacity {
            self.buffer.clear();
            let start = samples.len() - self.capacity;
            self.buffer.extend(samples[start..].iter().copied());
            return;
        }
        let overflow = (self.buffer.len() + samples.len()).saturating_sub(self.capacity);
        for _ in 0..overflow {
            self.buffer.pop_front();
        }
        self.buffer.extend(samples.iter().copied());
    }

    /// Drain all buffered pre-speech samples in chronological order.
    pub fn take_all(&mut self) -> Vec<i16> {
        self.buffer.drain(..).collect()
    }

    pub fn clear(&mut self) {
        self.buffer.clear();
    }

    pub fn len(&self) -> usize {
        self.buffer.len()
    }

    pub fn capacity(&self) -> usize {
        self.capacity
    }

    pub fn is_empty(&self) -> bool {
        self.buffer.is_empty()
    }
}

enum WorkerCommand {
    Warmup {
        reply: oneshot::Sender<Result<()>>,
    },
    TranscribeStream {
        audio_rx: mpsc::UnboundedReceiver<Vec<i16>>,
        events_tx: mpsc::UnboundedSender<RealtimeVoiceEvent>,
        reply: oneshot::Sender<Result<Option<String>>>,
    },
    Sleep {
        reply: oneshot::Sender<()>,
    },
    Shutdown {
        reply: oneshot::Sender<()>,
    },
}

struct SharedStatus {
    state: KeepAliveState,
    metrics: KeepAliveMetrics,
}

/// Long-lived streaming ASR worker that maintains a hot WebSocket connection across utterances.
///
/// Safe to share via `Arc<KeepAliveRealtimeWorker>` between audio capture threads and UI tasks.
pub struct KeepAliveRealtimeWorker {
    cmd_tx: mpsc::UnboundedSender<WorkerCommand>,
    pre_roll: Arc<Mutex<PreRollRingBuffer>>,
    status: Arc<Mutex<SharedStatus>>,
}

impl KeepAliveRealtimeWorker {
    /// Spawn a background keep-alive worker task. The connection starts in [`KeepAliveState::Dormant`]
    /// until [`Self::warmup`] or [`Self::transcribe_stream`] is invoked.
    pub fn spawn(config: KeepAliveConfig) -> Self {
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let pre_roll = Arc::new(Mutex::new(PreRollRingBuffer::new(
            config.input_sample_rate,
            config.pre_roll_ms,
        )));
        let status = Arc::new(Mutex::new(SharedStatus {
            state: KeepAliveState::Dormant,
            metrics: KeepAliveMetrics::default(),
        }));

        let actor = WorkerActor {
            config,
            pre_roll: pre_roll.clone(),
            status: status.clone(),
            socket: None,
            has_connected_once: false,
            last_activity: Instant::now(),
            ping_seq: 0,
            awaiting_pong: false,
        };
        tokio::spawn(actor.run(cmd_rx));

        Self {
            cmd_tx,
            pre_roll,
            status,
        }
    }

    /// Pre-warm the WebSocket connection into [`KeepAliveState::HotStandby`] so the next keypress
    /// starts streaming immediately without handshake latency.
    pub async fn warmup(&self) -> Result<()> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.cmd_tx
            .send(WorkerCommand::Warmup { reply: reply_tx })
            .map_err(|_| anyhow!("keep-alive realtime worker has shut down"))?;
        reply_rx
            .await
            .map_err(|_| anyhow!("keep-alive realtime worker stopped during warmup"))?
    }

    /// Feed idle/background mono PCM16 samples into the 300 ms pre-speech ring buffer.
    ///
    /// Samples stored here are **not** sent over the WebSocket during silence; they are flushed
    /// immediately at the start of the next [`Self::transcribe_stream`] call so opening syllables
    /// are never lost.
    pub fn push_pre_roll(&self, samples: &[i16]) {
        if let Ok(mut ring) = self.pre_roll.lock() {
            ring.push(samples);
        }
    }

    /// Clear any buffered pre-speech audio.
    pub fn clear_pre_roll(&self) {
        if let Ok(mut ring) = self.pre_roll.lock() {
            ring.clear();
        }
    }

    /// Number of mono PCM16 samples currently stored in the pre-speech ring buffer.
    pub fn pre_roll_len(&self) -> usize {
        self.pre_roll.lock().map(|r| r.len()).unwrap_or(0)
    }

    /// Stream one utterance over the hot WebSocket connection (connecting or reconnecting
    /// automatically if dormant or previously disconnected).
    ///
    /// - Flushes any buffered 300 ms pre-roll PCM first.
    /// - Streams live PCM chunks from `audio_rx` while forwarding `RealtimeVoiceEvent::Partial`
    ///   and `Final` events in real time to `events_tx`.
    /// - Sends `input_audio_buffer.commit` when `audio_rx` closes and collects the final transcript
    ///   within `final_commit_timeout`, keeping the socket warm in `HotStandby` afterwards.
    pub async fn transcribe_stream(
        &self,
        audio_rx: mpsc::UnboundedReceiver<Vec<i16>>,
        events_tx: mpsc::UnboundedSender<RealtimeVoiceEvent>,
    ) -> Result<Option<String>> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.cmd_tx
            .send(WorkerCommand::TranscribeStream {
                audio_rx,
                events_tx,
                reply: reply_tx,
            })
            .map_err(|_| anyhow!("keep-alive realtime worker has shut down"))?;
        reply_rx
            .await
            .map_err(|_| anyhow!("keep-alive realtime worker stopped during utterance"))?
    }

    /// Put the worker to sleep immediately, closing any open standby WebSocket.
    pub async fn sleep(&self) {
        let (reply_tx, reply_rx) = oneshot::channel();
        if self
            .cmd_tx
            .send(WorkerCommand::Sleep { reply: reply_tx })
            .is_ok()
        {
            let _ = reply_rx.await;
        }
    }

    /// Cleanly close the WebSocket and terminate the background worker task.
    pub async fn shutdown(&self) {
        let (reply_tx, reply_rx) = oneshot::channel();
        if self
            .cmd_tx
            .send(WorkerCommand::Shutdown { reply: reply_tx })
            .is_ok()
        {
            let _ = reply_rx.await;
        }
    }

    /// Current worker connection state.
    pub fn state(&self) -> KeepAliveState {
        self.status
            .lock()
            .map(|s| s.state)
            .unwrap_or(KeepAliveState::Shutdown)
    }

    /// Snapshot of connection, heartbeat, sleep, and utterance metrics.
    pub fn metrics(&self) -> KeepAliveMetrics {
        self.status
            .lock()
            .map(|s| s.metrics.clone())
            .unwrap_or_default()
    }
}

struct ActiveSocket {
    stream: WebSocketStream<MaybeTlsStream<TcpStream>>,
    target_rate: u32,
}

struct WorkerActor {
    config: KeepAliveConfig,
    pre_roll: Arc<Mutex<PreRollRingBuffer>>,
    status: Arc<Mutex<SharedStatus>>,
    socket: Option<ActiveSocket>,
    has_connected_once: bool,
    last_activity: Instant,
    ping_seq: u64,
    awaiting_pong: bool,
}

impl WorkerActor {
    async fn run(mut self, mut cmd_rx: mpsc::UnboundedReceiver<WorkerCommand>) {
        let mut next_heartbeat = Instant::now() + self.config.heartbeat_interval;

        loop {
            if let Some(active) = self.socket.as_mut() {
                let sleep_deadline = self.last_activity + self.config.idle_sleep_timeout;

                tokio::select! {
                    cmd = cmd_rx.recv() => {
                        match cmd {
                            Some(cmd) => {
                                if !self.handle_command(cmd).await {
                                    break;
                                }
                                next_heartbeat = Instant::now() + self.config.heartbeat_interval;
                            }
                            None => break,
                        }
                    }
                    _ = tokio::time::sleep_until(next_heartbeat) => {
                        if self.awaiting_pong {
                            warn!("realtime ASR standby heartbeat pong timed out; marking disconnected");
                            self.awaiting_pong = false;
                            self.drop_socket_disconnected();
                            continue;
                        }
                        self.ping_seq = self.ping_seq.wrapping_add(1);
                        let nonce = self.ping_seq.to_le_bytes().to_vec();
                        match active.stream.send(Message::Ping(nonce.into())).await {
                            Ok(()) => {
                                self.awaiting_pong = true;
                                self.update_metrics(|m| m.heartbeat_pings_sent += 1);
                                next_heartbeat = Instant::now() + self.config.heartbeat_interval;
                                debug!(seq = self.ping_seq, "sent realtime ASR standby heartbeat ping");
                            }
                            Err(err) => {
                                warn!(error = %err, "realtime ASR standby heartbeat failed; marking disconnected");
                                self.awaiting_pong = false;
                                self.drop_socket_disconnected();
                            }
                        }
                    }
                    _ = tokio::time::sleep_until(sleep_deadline) => {
                        debug!("realtime ASR worker idle timeout reached; entering dormant sleep");
                        self.close_socket_dormant(true).await;
                    }
                    incoming = active.stream.next() => {
                        match incoming {
                            Some(Ok(Message::Ping(payload))) => {
                                if let Err(err) = active.stream.send(Message::Pong(payload)).await {
                                    warn!(error = %err, "failed to reply pong in standby");
                                    self.drop_socket_disconnected();
                                }
                            }
                            Some(Ok(Message::Pong(_))) => {
                                self.awaiting_pong = false;
                                debug!("received realtime ASR standby pong");
                            }
                            Some(Ok(Message::Close(_))) | None => {
                                debug!("realtime ASR standby connection closed by peer");
                                self.drop_socket_disconnected();
                            }
                            Some(Err(err)) => {
                                warn!(error = %err, "realtime ASR standby read error");
                                self.drop_socket_disconnected();
                            }
                            Some(Ok(_)) => {}
                        }
                    }
                }
            } else {
                match cmd_rx.recv().await {
                    Some(cmd) => {
                        if !self.handle_command(cmd).await {
                            break;
                        }
                        next_heartbeat = Instant::now() + self.config.heartbeat_interval;
                    }
                    None => break,
                }
            }
        }

        if let Some(mut active) = self.socket.take() {
            let _ = active.stream.close(None).await;
        }
        self.set_state(KeepAliveState::Shutdown);
    }

    /// Returns `false` when the actor should exit.
    async fn handle_command(&mut self, cmd: WorkerCommand) -> bool {
        match cmd {
            WorkerCommand::Warmup { reply } => {
                let res = self.ensure_connected().await;
                let _ = reply.send(res);
                true
            }
            WorkerCommand::TranscribeStream {
                audio_rx,
                events_tx,
                reply,
            } => {
                let res = self.run_utterance(audio_rx, events_tx).await;
                let _ = reply.send(res);
                true
            }
            WorkerCommand::Sleep { reply } => {
                self.close_socket_dormant(false).await;
                let _ = reply.send(());
                true
            }
            WorkerCommand::Shutdown { reply } => {
                if let Some(mut active) = self.socket.take() {
                    let _ = active.stream.close(None).await;
                }
                self.set_state(KeepAliveState::Shutdown);
                let _ = reply.send(());
                false
            }
        }
    }

    async fn ensure_connected(&mut self) -> Result<()> {
        if self.socket.is_some() {
            self.last_activity = Instant::now();
            self.set_state(KeepAliveState::HotStandby);
            return Ok(());
        }
        self.connect_fresh().await
    }

    async fn connect_fresh(&mut self) -> Result<()> {
        let is_reconnect = self.has_connected_once;
        let connect_fut = connect_realtime_socket(
            &self.config.base_url,
            &self.config.api_key,
            &self.config.model,
            self.config.language.as_deref(),
            self.config.protocol,
        );
        let (stream, target_rate) = tokio::time::timeout(self.config.connect_timeout, connect_fut)
            .await
            .context("realtime ASR connect timed out")??;
        self.socket = Some(ActiveSocket {
            stream,
            target_rate,
        });
        self.has_connected_once = true;
        self.awaiting_pong = false;
        self.last_activity = Instant::now();
        self.update_metrics(|m| {
            m.connect_count += 1;
            if is_reconnect {
                m.reconnect_count += 1;
            }
        });
        self.set_state(KeepAliveState::HotStandby);
        Ok(())
    }

    async fn run_utterance(
        &mut self,
        mut audio_rx: mpsc::UnboundedReceiver<Vec<i16>>,
        events_tx: mpsc::UnboundedSender<RealtimeVoiceEvent>,
    ) -> Result<Option<String>> {
        self.ensure_connected().await?;
        self.set_state(KeepAliveState::Streaming);

        let pre_roll_samples = self
            .pre_roll
            .lock()
            .map(|mut ring| ring.take_all())
            .unwrap_or_default();

        let mut sent_any_audio = false;
        if !pre_roll_samples.is_empty() {
            let sample_count = pre_roll_samples.len() as u64;
            if let Err(err) = self
                .send_pcm_with_initial_retry(&pre_roll_samples, false)
                .await
            {
                let _ = events_tx.send(RealtimeVoiceEvent::Error(err.to_string()));
                return Err(err);
            }
            self.update_metrics(|m| m.pre_roll_samples_flushed += sample_count);
            sent_any_audio = true;
        }

        let mut transcript = String::new();
        let mut final_text: Option<String> = None;

        // Phase 1: stream live PCM chunks while concurrently forwarding real-time Partial/Final events.
        loop {
            let Some(active) = self.socket.as_mut() else {
                self.set_state(KeepAliveState::Disconnected);
                return Err(anyhow!("realtime ASR socket unavailable during streaming"));
            };

            tokio::select! {
                chunk = audio_rx.recv() => {
                    match chunk {
                        Some(samples) if samples.is_empty() => {}
                        Some(samples) => {
                            let res = self.send_pcm_with_initial_retry(&samples, sent_any_audio).await;
                            if let Err(err) = res {
                                let _ = events_tx.send(RealtimeVoiceEvent::Error(err.to_string()));
                                return Err(err);
                            }
                            sent_any_audio = true;
                        }
                        None => {
                            if !sent_any_audio {
                                // Never send `input_audio_buffer.commit` on an empty buffer.
                                self.last_activity = Instant::now();
                                self.awaiting_pong = false;
                                self.set_state(KeepAliveState::HotStandby);
                                return Ok(None);
                            }
                            // End of audio stream: commit buffer and enter final collection phase.
                            let commit_res = if let Some(active) = self.socket.as_mut() {
                                send_json(&mut active.stream, json!({"type": "input_audio_buffer.commit"})).await
                            } else {
                                Err(anyhow!("realtime ASR socket unavailable before commit"))
                            };
                            if let Err(err) = commit_res {
                                self.drop_socket_disconnected();
                                let _ = events_tx.send(RealtimeVoiceEvent::Error(err.to_string()));
                                return Err(err);
                            }
                            break;
                        }
                    }
                }
                incoming = active.stream.next() => {
                    match incoming {
                        Some(Ok(Message::Ping(payload))) => {
                            if let Err(err) = active.stream.send(Message::Pong(payload)).await {
                                self.drop_socket_disconnected();
                                let _ = events_tx.send(RealtimeVoiceEvent::Error(err.to_string()));
                                return Err(err).context("reply ping during streaming");
                            }
                        }
                        Some(Ok(Message::Pong(_))) => {}
                        Some(Ok(Message::Close(_))) | None => {
                            self.drop_socket_disconnected();
                            let err = anyhow!("realtime ASR connection closed during streaming");
                            let _ = events_tx.send(RealtimeVoiceEvent::Error(err.to_string()));
                            return Err(err);
                        }
                        Some(Err(err)) => {
                            self.drop_socket_disconnected();
                            let wrapped = anyhow!(err).context("read realtime ASR event during streaming");
                            let _ = events_tx.send(RealtimeVoiceEvent::Error(wrapped.to_string()));
                            return Err(wrapped);
                        }
                        Some(Ok(message)) => {
                            if let Some(value) = message_json(message)
                                && let Some(event) = parse_transcription_event(&value, &mut transcript)
                            {
                                if let RealtimeVoiceEvent::Final(ref text) = event {
                                    final_text = Some(text.clone());
                                }
                                let _ = events_tx.send(event);
                            }
                        }
                    }
                }
            }
        }

        // Phase 2: collect final transcript with bounded timeout after commit.
        self.set_state(KeepAliveState::Committing);
        if final_text.is_none() {
            let deadline = Instant::now() + self.config.final_commit_timeout;
            while let Some(active) = self.socket.as_mut() {
                match tokio::time::timeout_at(deadline, active.stream.next()).await {
                    Ok(Some(Ok(Message::Ping(payload)))) => {
                        if active.stream.send(Message::Pong(payload)).await.is_err() {
                            self.drop_socket_disconnected();
                            break;
                        }
                    }
                    Ok(Some(Ok(Message::Pong(_)))) => {}
                    Ok(Some(Ok(Message::Close(_)))) | Ok(None) => {
                        self.drop_socket_disconnected();
                        break;
                    }
                    Ok(Some(Err(err))) => {
                        warn!(error = %err, "realtime ASR error while waiting for final transcript");
                        let _ = events_tx.send(RealtimeVoiceEvent::Error(err.to_string()));
                        self.drop_socket_disconnected();
                        break;
                    }
                    Ok(Some(Ok(message))) => {
                        if let Some(value) = message_json(message)
                            && let Some(event) = parse_transcription_event(&value, &mut transcript)
                        {
                            let done = matches!(
                                event,
                                RealtimeVoiceEvent::Final(_) | RealtimeVoiceEvent::Error(_)
                            );
                            if let RealtimeVoiceEvent::Final(ref text) = event {
                                final_text = Some(text.clone());
                            }
                            let _ = events_tx.send(event);
                            if done {
                                break;
                            }
                        }
                    }
                    Err(_) => {
                        // Commit timeout: recover any accumulated partial transcript gracefully.
                        self.update_metrics(|m| m.commit_timeouts += 1);
                        let recovered = transcript.trim().to_string();
                        if !recovered.is_empty() {
                            let _ = events_tx.send(RealtimeVoiceEvent::Final(recovered.clone()));
                            final_text = Some(recovered);
                        }
                        break;
                    }
                }
            }
        }

        self.last_activity = Instant::now();
        self.update_metrics(|m| m.utterances_completed += 1);
        if self.socket.is_some() {
            self.set_state(KeepAliveState::HotStandby);
        } else {
            self.set_state(KeepAliveState::Disconnected);
        }
        Ok(final_text)
    }

    async fn send_pcm_with_initial_retry(
        &mut self,
        samples: &[i16],
        sent_any_audio: bool,
    ) -> Result<()> {
        let first_attempt = self.send_pcm_frame(samples).await;
        match first_attempt {
            Ok(()) => Ok(()),
            Err(_) if !sent_any_audio => {
                // Standby TCP connection may have silently gone stale before the first write.
                // Reconnect once transparently and retry sending the opening audio frame.
                self.drop_socket_disconnected();
                self.connect_fresh().await?;
                self.set_state(KeepAliveState::Streaming);
                self.send_pcm_frame(samples).await
            }
            Err(err) => {
                self.drop_socket_disconnected();
                Err(err)
            }
        }
    }

    async fn send_pcm_frame(&mut self, samples: &[i16]) -> Result<()> {
        let active = self
            .socket
            .as_mut()
            .ok_or_else(|| anyhow!("realtime ASR socket is not connected"))?;
        let pcm = if active.target_rate == self.config.input_sample_rate {
            samples.to_vec()
        } else {
            resample_pcm16(samples, self.config.input_sample_rate, active.target_rate)
        };
        let bytes: Vec<u8> = pcm.iter().flat_map(|s| s.to_le_bytes()).collect();
        send_json(
            &mut active.stream,
            json!({
                "type": "input_audio_buffer.append",
                "audio": BASE64.encode(bytes)
            }),
        )
        .await
    }

    async fn close_socket_dormant(&mut self, counted_as_idle_sleep: bool) {
        if let Some(mut active) = self.socket.take() {
            let _ = active.stream.close(None).await;
            if counted_as_idle_sleep {
                self.update_metrics(|m| m.idle_sleeps += 1);
            }
        }
        self.set_state(KeepAliveState::Dormant);
    }

    fn drop_socket_disconnected(&mut self) {
        self.socket = None;
        self.set_state(KeepAliveState::Disconnected);
    }

    fn set_state(&self, state: KeepAliveState) {
        if let Ok(mut guard) = self.status.lock() {
            guard.state = state;
        }
    }

    fn update_metrics(&self, f: impl FnOnce(&mut KeepAliveMetrics)) {
        if let Ok(mut guard) = self.status.lock() {
            f(&mut guard.metrics);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::net::TcpListener;

    #[derive(Debug, Clone)]
    struct ServerStats {
        connections: Arc<AtomicUsize>,
        pings_received: Arc<AtomicUsize>,
        audio_frames_received: Arc<AtomicUsize>,
        commits_received: Arc<AtomicUsize>,
        received_pcm_bytes: Arc<Mutex<Vec<Vec<u8>>>>,
    }

    impl ServerStats {
        fn new() -> Self {
            Self {
                connections: Arc::new(AtomicUsize::new(0)),
                pings_received: Arc::new(AtomicUsize::new(0)),
                audio_frames_received: Arc::new(AtomicUsize::new(0)),
                commits_received: Arc::new(AtomicUsize::new(0)),
                received_pcm_bytes: Arc::new(Mutex::new(Vec::new())),
            }
        }
    }

    #[derive(Clone, Copy)]
    enum MockBehavior {
        Normal,
        DropAfterFirstCommit,
        StallAfterPartial,
    }

    async fn spawn_mock_asr_server(behavior: MockBehavior) -> (String, ServerStats) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let stats = ServerStats::new();
        let stats_bg = stats.clone();

        tokio::spawn(async move {
            let mut global_turn = 0usize;
            while let Ok((stream, _)) = listener.accept().await {
                let stats = stats_bg.clone();
                let conn_idx = stats.connections.fetch_add(1, Ordering::SeqCst);
                tokio::spawn(async move {
                    let mut ws = match tokio_tungstenite::accept_async(stream).await {
                        Ok(ws) => ws,
                        Err(_) => return,
                    };
                    let mut local_turn = 0usize;
                    while let Some(Ok(msg)) = ws.next().await {
                        match msg {
                            Message::Ping(payload) => {
                                stats.pings_received.fetch_add(1, Ordering::SeqCst);
                                let _ = ws.send(Message::Pong(payload)).await;
                            }
                            Message::Close(_) => {
                                let _ = ws.close(None).await;
                                break;
                            }
                            Message::Text(text) => {
                                let Ok(val) = serde_json::from_str::<Value>(&text) else {
                                    continue;
                                };
                                match val["type"].as_str().unwrap_or_default() {
                                    "session.update" => {
                                        let _ = ws
                                            .send(Message::text(r#"{"type":"session.updated"}"#))
                                            .await;
                                    }
                                    "input_audio_buffer.append" => {
                                        stats.audio_frames_received.fetch_add(1, Ordering::SeqCst);
                                        if let Some(b64) = val["audio"].as_str()
                                            && let Ok(bytes) = BASE64.decode(b64)
                                            && let Ok(mut guard) = stats.received_pcm_bytes.lock()
                                        {
                                            guard.push(bytes);
                                        }
                                        let _ = ws
                                            .send(Message::text(
                                                json!({
                                                    "type": "conversation.item.input_audio_transcription.delta",
                                                    "delta": "打开"
                                                })
                                                .to_string(),
                                            ))
                                            .await;
                                    }
                                    "input_audio_buffer.commit" => {
                                        local_turn += 1;
                                        let commit_num =
                                            stats.commits_received.fetch_add(1, Ordering::SeqCst)
                                                + 1;
                                        match behavior {
                                            MockBehavior::StallAfterPartial => {
                                                // Intentionally never send `.completed` to exercise timeout recovery.
                                            }
                                            MockBehavior::Normal
                                            | MockBehavior::DropAfterFirstCommit => {
                                                let transcript =
                                                    format!("第{commit_num}次语音指令");
                                                let _ = ws
                                                    .send(Message::text(
                                                        json!({
                                                            "type": "conversation.item.input_audio_transcription.completed",
                                                            "transcript": transcript
                                                        })
                                                        .to_string(),
                                                    ))
                                                    .await;
                                                if matches!(
                                                    behavior,
                                                    MockBehavior::DropAfterFirstCommit
                                                ) && conn_idx == 0
                                                    && local_turn == 1
                                                {
                                                    let _ = ws.close(None).await;
                                                    break;
                                                }
                                            }
                                        }
                                    }
                                    _ => {}
                                }
                            }
                            _ => {}
                        }
                    }
                });
                global_turn += 1;
                let _ = global_turn;
            }
        });

        (format!("ws://{addr}/v1"), stats)
    }

    fn synth_pcm(len: usize, value: i16) -> Vec<i16> {
        vec![value; len]
    }

    #[test]
    fn pre_roll_ring_buffer_retains_latest_300ms_in_order() {
        // 16 kHz * 300 ms = 4800 samples.
        let mut ring = PreRollRingBuffer::new(TARGET_SAMPLE_RATE, DEFAULT_PRE_ROLL_MS);
        assert_eq!(ring.capacity(), 4800);

        ring.push(&vec![10i16; 3000]);
        assert_eq!(ring.len(), 3000);

        ring.push(&vec![20i16; 3000]);
        assert_eq!(ring.len(), 4800);

        let drained = ring.take_all();
        assert_eq!(drained.len(), 4800);
        assert!(ring.is_empty());
        // First 1800 samples are from the first chunk (10), last 3000 from the second chunk (20).
        assert!(drained[..1800].iter().all(|&s| s == 10));
        assert!(drained[1800..].iter().all(|&s| s == 20));
    }

    #[tokio::test]
    async fn reuses_hot_connection_across_presses_and_flushes_preroll_first() {
        let (endpoint, stats) = spawn_mock_asr_server(MockBehavior::Normal).await;
        // Use Alibaba protocol (16 kHz native, no resampling distortion) so exact PCM bytes match.
        let config = KeepAliveConfig::new(
            endpoint,
            "sk-test",
            "asr-realtime-test",
            Some("zh".into()),
            RealtimeVoiceProtocol::Alibaba,
        )
        .with_heartbeat_interval(Duration::from_secs(15))
        .with_idle_sleep_timeout(Duration::from_secs(600));

        let worker = KeepAliveRealtimeWorker::spawn(config);
        worker.warmup().await.unwrap();
        assert_eq!(worker.state(), KeepAliveState::HotStandby);

        // Push 300 ms pre-roll during silence: must NOT transmit audio frames yet!
        worker.push_pre_roll(&synth_pcm(4800, 1234));
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert_eq!(stats.audio_frames_received.load(Ordering::SeqCst), 0);

        // Press 1: stream live PCM and verify pre-roll arrives BEFORE live PCM.
        let (audio_tx, audio_rx) = mpsc::unbounded_channel();
        let (ev_tx, mut ev_rx) = mpsc::unbounded_channel();
        audio_tx.send(synth_pcm(1600, 5678)).unwrap();
        drop(audio_tx);

        let first = worker.transcribe_stream(audio_rx, ev_tx).await.unwrap();
        assert_eq!(first.as_deref(), Some("第1次语音指令"));
        assert_eq!(worker.state(), KeepAliveState::HotStandby);

        // Collect emitted Partial and Final events.
        let mut saw_partial = false;
        let mut saw_final = false;
        while let Ok(ev) = ev_rx.try_recv() {
            match ev {
                RealtimeVoiceEvent::Partial(t) if !t.is_empty() => saw_partial = true,
                RealtimeVoiceEvent::Final(t) if t == "第1次语音指令" => saw_final = true,
                _ => {}
            }
        }
        assert!(saw_partial && saw_final);

        // Verify exact pre-roll + live ordering on the wire.
        {
            let frames = stats.received_pcm_bytes.lock().unwrap();
            assert_eq!(frames.len(), 2);
            assert_eq!(frames[0].len(), 4800 * 2);
            assert_eq!(i16::from_le_bytes([frames[0][0], frames[0][1]]), 1234);
            assert_eq!(frames[1].len(), 1600 * 2);
            assert_eq!(i16::from_le_bytes([frames[1][0], frames[1][1]]), 5678);
        }

        // Press 2: reuses the SAME warm WebSocket connection (no second TCP/WS connect!).
        let (audio_tx2, audio_rx2) = mpsc::unbounded_channel();
        let (ev_tx2, _ev_rx2) = mpsc::unbounded_channel();
        audio_tx2.send(synth_pcm(1600, 999)).unwrap();
        drop(audio_tx2);

        let second = worker.transcribe_stream(audio_rx2, ev_tx2).await.unwrap();
        assert_eq!(second.as_deref(), Some("第2次语音指令"));
        assert_eq!(stats.connections.load(Ordering::SeqCst), 1);

        let metrics = worker.metrics();
        assert_eq!(metrics.connect_count, 1);
        assert_eq!(metrics.reconnect_count, 0);
        assert_eq!(metrics.utterances_completed, 2);
        assert_eq!(metrics.pre_roll_samples_flushed, 4800);

        worker.shutdown().await;
    }

    #[tokio::test]
    async fn sends_heartbeats_with_zero_idle_audio_and_sleeps_on_inactivity() {
        let (endpoint, stats) = spawn_mock_asr_server(MockBehavior::Normal).await;
        let config = KeepAliveConfig::new(
            endpoint,
            "sk-test",
            "gpt-4o-mini-transcribe",
            None,
            RealtimeVoiceProtocol::OpenAi,
        )
        .with_heartbeat_interval(Duration::from_millis(40))
        .with_idle_sleep_timeout(Duration::from_millis(180));

        let worker = KeepAliveRealtimeWorker::spawn(config);
        worker.warmup().await.unwrap();
        assert_eq!(worker.state(), KeepAliveState::HotStandby);

        // Wait long enough for >= 2 heartbeats and then idle sleep.
        tokio::time::sleep(Duration::from_millis(260)).await;

        assert_eq!(worker.state(), KeepAliveState::Dormant);
        assert_eq!(
            stats.audio_frames_received.load(Ordering::SeqCst),
            0,
            "no audio frames may be transmitted during silent standby"
        );
        assert!(
            stats.pings_received.load(Ordering::SeqCst) >= 2,
            "expected heartbeat pings while in hot standby"
        );
        assert_eq!(worker.metrics().idle_sleeps, 1);

        // Next utterance automatically wakes up & reconnects cleanly.
        let (audio_tx, audio_rx) = mpsc::unbounded_channel();
        let (ev_tx, _ev_rx) = mpsc::unbounded_channel();
        audio_tx.send(synth_pcm(1600, 2000)).unwrap();
        drop(audio_tx);

        let text = worker.transcribe_stream(audio_rx, ev_tx).await.unwrap();
        assert_eq!(text.as_deref(), Some("第1次语音指令"));
        assert_eq!(stats.connections.load(Ordering::SeqCst), 2);
        assert_eq!(worker.metrics().reconnect_count, 1);
        assert_eq!(worker.state(), KeepAliveState::HotStandby);

        worker.shutdown().await;
    }

    #[tokio::test]
    async fn auto_reconnects_after_unexpected_server_disconnect() {
        let (endpoint, stats) = spawn_mock_asr_server(MockBehavior::DropAfterFirstCommit).await;
        let config = KeepAliveConfig::new(
            endpoint,
            "sk-test",
            "gpt-4o-mini-transcribe",
            None,
            RealtimeVoiceProtocol::OpenAi,
        );

        let worker = KeepAliveRealtimeWorker::spawn(config);
        worker.warmup().await.unwrap();

        // First utterance succeeds, after which the mock server drops the socket.
        let (tx1, rx1) = mpsc::unbounded_channel();
        let (ev_tx1, _ev_rx1) = mpsc::unbounded_channel();
        tx1.send(synth_pcm(1600, 1200)).unwrap();
        drop(tx1);
        let first = worker.transcribe_stream(rx1, ev_tx1).await.unwrap();
        assert_eq!(first.as_deref(), Some("第1次语音指令"));

        // Allow standby reader loop to observe peer Close frame.
        tokio::time::sleep(Duration::from_millis(60)).await;
        assert_eq!(worker.state(), KeepAliveState::Disconnected);

        // Next utterance transparently reconnects before streaming.
        let (tx2, rx2) = mpsc::unbounded_channel();
        let (ev_tx2, _ev_rx2) = mpsc::unbounded_channel();
        tx2.send(synth_pcm(1600, 1400)).unwrap();
        drop(tx2);
        let second = worker.transcribe_stream(rx2, ev_tx2).await.unwrap();
        assert_eq!(second.as_deref(), Some("第2次语音指令"));
        assert_eq!(stats.connections.load(Ordering::SeqCst), 2);
        assert_eq!(worker.metrics().reconnect_count, 1);
        assert_eq!(worker.state(), KeepAliveState::HotStandby);

        worker.shutdown().await;
    }

    #[tokio::test]
    async fn commit_timeout_recovers_accumulated_partial_transcript() {
        let (endpoint, stats) = spawn_mock_asr_server(MockBehavior::StallAfterPartial).await;
        let config = KeepAliveConfig::new(
            endpoint,
            "sk-test",
            "gpt-4o-mini-transcribe",
            None,
            RealtimeVoiceProtocol::OpenAi,
        )
        .with_final_commit_timeout(Duration::from_millis(80));

        let worker = KeepAliveRealtimeWorker::spawn(config);
        let (tx, rx) = mpsc::unbounded_channel();
        let (ev_tx, mut ev_rx) = mpsc::unbounded_channel();
        tx.send(synth_pcm(1600, 1500)).unwrap();
        // Give the mock server a moment to push its delta before closing the audio stream.
        tokio::time::sleep(Duration::from_millis(30)).await;
        drop(tx);

        let recovered = worker.transcribe_stream(rx, ev_tx).await.unwrap();
        assert_eq!(recovered.as_deref(), Some("打开"));
        assert_eq!(stats.commits_received.load(Ordering::SeqCst), 1);
        assert_eq!(worker.metrics().commit_timeouts, 1);

        let mut saw_recovered_final = false;
        while let Ok(ev) = ev_rx.try_recv() {
            if matches!(ev, RealtimeVoiceEvent::Final(ref t) if t == "打开") {
                saw_recovered_final = true;
            }
        }
        assert!(saw_recovered_final);
        worker.shutdown().await;
    }
}
