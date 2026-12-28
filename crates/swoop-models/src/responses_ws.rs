//! Persistent WebSocket session for the OpenAI Responses API (`wss://.../responses`).
//!
//! Features:
//! - Automatic lifecycle management: 55-minute idle/lifetime rotation, 15-second Ping heartbeat,
//!   and transparent reconnection on unexpected transport disconnects.
//! - Incremental multi-turn continuation via `previous_response_id`, sending only the latest
//!   `function_call_output` and fresh screenshot within the same task instead of resending full
//!   history every turn.
//! - Immediate cancellation of in-flight responses when the caller drops the request future or
//!   when a newer request arrives, sending a best-effort `response.cancel` frame and resetting
//!   the stream so stale frames can never bleed into the next turn.
//! - Shared streaming event accumulator with early `AimHook` coordinate firing and live
//!   `PlanStreamEvent::Action` emission, plus structured fallback signaling so callers can
//!   seamlessly degrade to HTTP SSE whenever WebSocket is unsupported or handshake fails.

use crate::schema::{
    CoordinateSpace, extract_completed_act_steps, extract_early_aim_point_with_space,
    parse_tool_call_with_space,
};
use crate::{AimHook, PlanStreamEvent};
use anyhow::{Context, Result, anyhow};
use futures_util::{SinkExt, StreamExt};
use reqwest::Url;
use reqwest::header::{AUTHORIZATION, HeaderValue};
use serde_json::{Value, json};
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};
use tokio::net::TcpStream;
use tokio::sync::{mpsc, oneshot, watch};
use tokio_tungstenite::tungstenite::Error as WsError;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::{Message, Utf8Bytes};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async};

/// Default proactive connection rotation threshold (55 minutes) to stay safely under 60m limits.
pub const DEFAULT_IDLE_ROTATION: Duration = Duration::from_secs(55 * 60);
/// Default WebSocket Ping heartbeat interval (15 seconds).
pub const DEFAULT_PING_INTERVAL: Duration = Duration::from_secs(15);
/// Default WebSocket upgrade handshake timeout.
pub const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(8);
/// Default timeout for waiting on server frames during an active response.
pub const DEFAULT_RESPONSE_TIMEOUT: Duration = Duration::from_secs(75);
/// Cooldown after a clear HTTP rejection of WebSocket upgrade before retrying WebSocket.
pub const DEFAULT_UNSUPPORTED_COOLDOWN: Duration = Duration::from_secs(5 * 60);

const WRITE_TIMEOUT: Duration = Duration::from_secs(5);
const CANCEL_WRITE_TIMEOUT: Duration = Duration::from_millis(250);

/// Lifecycle configuration for [`ResponsesWsSession`].
#[derive(Debug, Clone)]
pub struct ResponsesWsConfig {
    pub idle_rotation: Duration,
    pub ping_interval: Duration,
    pub connect_timeout: Duration,
    pub response_timeout: Duration,
    pub unsupported_cooldown: Duration,
}

impl Default for ResponsesWsConfig {
    fn default() -> Self {
        Self {
            idle_rotation: DEFAULT_IDLE_ROTATION,
            ping_interval: DEFAULT_PING_INTERVAL,
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
            response_timeout: DEFAULT_RESPONSE_TIMEOUT,
            unsupported_cooldown: DEFAULT_UNSUPPORTED_COOLDOWN,
        }
    }
}

/// Structured error returned by [`ResponsesWsSession::execute`].
#[derive(Debug)]
pub(crate) enum ResponsesWsError {
    /// Endpoint does not support WebSocket or transport failed before any action was emitted;
    /// caller should log a warning and seamlessly fall back to HTTP SSE.
    FallbackToSse(anyhow::Error),
    /// The in-flight request was cancelled because the caller dropped it or issued a newer turn.
    Cancelled,
    /// Unrecoverable error after at least one action was already emitted to the caller.
    Fatal(anyhow::Error),
}

/// Turn payload carrying both full history (for turn 0 / reconnect / rotation) and minimal
/// incremental items (for continuing via `previous_response_id` on an active WS connection).
#[derive(Debug, Clone)]
pub(crate) struct WsTurnPayload {
    pub model: String,
    pub instructions: String,
    pub tools: Vec<Value>,
    pub task_instruction: String,
    pub step_index: u32,
    pub history_len: usize,
    pub full_input: Vec<Value>,
    pub latest_turn_outcome: Option<String>,
    pub latest_turn_call_id: Option<String>,
    pub latest_user_message: Value,
}

impl WsTurnPayload {
    fn context_fingerprint(&self) -> u64 {
        let mut hasher = DefaultHasher::new();
        self.model.hash(&mut hasher);
        self.instructions.hash(&mut hasher);
        if let Ok(serialized) = serde_json::to_string(&self.tools) {
            serialized.hash(&mut hasher);
        }
        hasher.finish()
    }
}

/// Convert an HTTP/HTTPS/WS/WSS base URL into the corresponding `/responses` WebSocket URL.
pub fn responses_ws_url(base_url: &str) -> Result<String> {
    let trimmed = base_url.trim().trim_end_matches('/');
    let with_suffix = if trimmed.ends_with("/responses") {
        trimmed.to_string()
    } else {
        format!("{trimmed}/responses")
    };
    let mut url = Url::parse(&with_suffix)
        .with_context(|| format!("invalid OpenAI Responses base URL '{base_url}'"))?;
    match url.scheme() {
        "https" => {
            url.set_scheme("wss")
                .map_err(|_| anyhow!("failed to switch scheme to wss"))?;
        }
        "http" => {
            url.set_scheme("ws")
                .map_err(|_| anyhow!("failed to switch scheme to ws"))?;
        }
        "ws" | "wss" => {}
        other => anyhow::bail!("unsupported URL scheme '{other}' for Responses WebSocket"),
    }
    Ok(url.to_string())
}

/// Probe whether `base_url` accepts an authenticated WebSocket upgrade on `/responses`.
pub async fn probe_responses_ws_handshake(
    base_url: &str,
    bearer_token: &str,
    timeout: Duration,
) -> bool {
    let Ok(url) = responses_ws_url(base_url) else {
        return false;
    };
    let Ok(mut ws) = connect_ws(&url, bearer_token, timeout).await else {
        return false;
    };
    let _ = tokio::time::timeout(Duration::from_millis(250), ws.close(None)).await;
    true
}

async fn connect_ws(
    ws_url: &str,
    bearer_token: &str,
    timeout: Duration,
) -> std::result::Result<WebSocketStream<MaybeTlsStream<TcpStream>>, ConnectFailure> {
    let mut req = ws_url
        .into_client_request()
        .context("build Responses WebSocket request")
        .map_err(ConnectFailure::Transient)?;
    let auth_header = HeaderValue::from_str(&format!("Bearer {}", bearer_token.trim()))
        .context("invalid bearer token for Responses WebSocket")
        .map_err(ConnectFailure::Transient)?;
    req.headers_mut().insert(AUTHORIZATION, auth_header);

    match tokio::time::timeout(timeout, connect_async(req)).await {
        Ok(Ok((ws, _resp))) => Ok(ws),
        Ok(Err(WsError::Http(resp))) => {
            let status = resp.status();
            let err = anyhow!("WebSocket handshake rejected with HTTP {status} at {ws_url}");
            if matches!(status.as_u16(), 400 | 404 | 405 | 415 | 426 | 501) {
                Err(ConnectFailure::Unsupported(err))
            } else {
                Err(ConnectFailure::Transient(err))
            }
        }
        Ok(Err(err)) => Err(ConnectFailure::Transient(
            anyhow::Error::new(err).context(format!("connect Responses WebSocket {ws_url}")),
        )),
        Err(_) => Err(ConnectFailure::Transient(anyhow!(
            "Responses WebSocket handshake timed out after {:?} at {ws_url}",
            timeout
        ))),
    }
}

enum ConnectFailure {
    Unsupported(anyhow::Error),
    Transient(anyhow::Error),
}

impl ConnectFailure {
    fn into_error(self) -> anyhow::Error {
        match self {
            Self::Unsupported(e) | Self::Transient(e) => e,
        }
    }

    fn is_unsupported(&self) -> bool {
        matches!(self, Self::Unsupported(_))
    }
}

struct ActorHandle {
    cmd_tx: mpsc::UnboundedSender<ActorCommand>,
    task: tokio::task::JoinHandle<()>,
}

struct ExecuteRequest {
    seq: u64,
    bearer_token: String,
    turn: WsTurnPayload,
    img_w: u32,
    img_h: u32,
    coordinate_space: CoordinateSpace,
    on_aim: Option<AimHook>,
    stream_tx: Option<mpsc::UnboundedSender<PlanStreamEvent>>,
    emitted_counter: Arc<AtomicUsize>,
    reply_tx: oneshot::Sender<std::result::Result<Value, ResponsesWsError>>,
}

enum ActorCommand {
    Execute(Box<ExecuteRequest>),
    Warm {
        bearer_token: String,
        reply_tx: oneshot::Sender<bool>,
    },
    Reset,
}

struct LiveConnection {
    ws: WebSocketStream<MaybeTlsStream<TcpStream>>,
    connected_at: Instant,
    last_activity: Instant,
    last_response_id: Option<String>,
    last_call_ids: Vec<String>,
    last_task_instruction: String,
    last_step_index: u32,
    last_history_len: usize,
    last_context_fingerprint: u64,
}

impl LiveConnection {
    fn new(ws: WebSocketStream<MaybeTlsStream<TcpStream>>) -> Self {
        let now = Instant::now();
        Self {
            ws,
            connected_at: now,
            last_activity: now,
            last_response_id: None,
            last_call_ids: Vec::new(),
            last_task_instruction: String::new(),
            last_step_index: 0,
            last_history_len: 0,
            last_context_fingerprint: 0,
        }
    }

    fn needs_rotation(&self, idle_rotation: Duration) -> bool {
        self.connected_at.elapsed() >= idle_rotation
            || self.last_activity.elapsed() >= idle_rotation
    }

    fn clear_continuation(&mut self) {
        self.last_response_id = None;
        self.last_call_ids.clear();
        self.last_task_instruction.clear();
        self.last_step_index = 0;
        self.last_history_len = 0;
        self.last_context_fingerprint = 0;
    }

    fn can_continue(&self, turn: &WsTurnPayload, fingerprint: u64) -> Option<String> {
        let prev_id = self.last_response_id.as_ref()?;
        let progressed =
            turn.step_index > self.last_step_index || turn.history_len > self.last_history_len;
        if progressed
            && turn.task_instruction == self.last_task_instruction
            && fingerprint == self.last_context_fingerprint
            && turn.latest_turn_outcome.is_some()
        {
            Some(prev_id.clone())
        } else {
            None
        }
    }

    fn record_completed(
        &mut self,
        response_id: Option<String>,
        call_ids: Vec<String>,
        turn: &WsTurnPayload,
        fingerprint: u64,
    ) {
        self.last_activity = Instant::now();
        self.last_response_id = response_id;
        self.last_call_ids = call_ids;
        self.last_task_instruction = turn.task_instruction.clone();
        self.last_step_index = turn.step_index;
        self.last_history_len = turn.history_len;
        self.last_context_fingerprint = fingerprint;
    }
}

/// Thread-safe persistent WebSocket session handle for OpenAI Responses API.
pub struct ResponsesWsSession {
    base_url: String,
    config: ResponsesWsConfig,
    active_seq_tx: watch::Sender<u64>,
    unsupported_until: Arc<std::sync::Mutex<Option<Instant>>>,
    actor: std::sync::Mutex<Option<ActorHandle>>,
}

impl ResponsesWsSession {
    /// Create a new persistent WebSocket session (lazily spawns its driver task on first async use).
    pub fn new(base_url: impl Into<String>, config: ResponsesWsConfig) -> Self {
        let (active_seq_tx, _) = watch::channel(0u64);
        Self {
            base_url: base_url.into(),
            config,
            active_seq_tx,
            unsupported_until: Arc::new(std::sync::Mutex::new(None)),
            actor: std::sync::Mutex::new(None),
        }
    }

    fn is_in_unsupported_cooldown(&self) -> bool {
        if let Ok(mut guard) = self.unsupported_until.lock()
            && let Some(until) = *guard
        {
            if Instant::now() < until {
                return true;
            }
            *guard = None;
        }
        false
    }

    fn ensure_actor(&self) -> mpsc::UnboundedSender<ActorCommand> {
        let mut guard = self.actor.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(handle) = guard.as_ref()
            && !handle.cmd_tx.is_closed()
            && !handle.task.is_finished()
        {
            return handle.cmd_tx.clone();
        }
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let base_url = self.base_url.clone();
        let config = self.config.clone();
        let active_seq_rx = self.active_seq_tx.subscribe();
        let unsupported_until = self.unsupported_until.clone();
        let task = tokio::spawn(run_ws_actor(
            base_url,
            config,
            cmd_rx,
            active_seq_rx,
            unsupported_until,
        ));
        *guard = Some(ActorHandle {
            cmd_tx: cmd_tx.clone(),
            task,
        });
        cmd_tx
    }

    /// Pre-warm the persistent WebSocket connection in the background. Returns `true` if connected.
    pub async fn warm(&self, bearer_token: String) -> bool {
        if self.is_in_unsupported_cooldown() {
            return false;
        }
        let cmd_tx = self.ensure_actor();
        let (reply_tx, reply_rx) = oneshot::channel();
        if cmd_tx
            .send(ActorCommand::Warm {
                bearer_token,
                reply_tx,
            })
            .is_err()
        {
            return false;
        }
        reply_rx.await.unwrap_or(false)
    }

    /// Explicitly close the active connection and reset `previous_response_id` state.
    pub fn reset(&self) {
        self.active_seq_tx.send_modify(|s| *s += 1);
        if let Ok(guard) = self.actor.lock()
            && let Some(handle) = guard.as_ref()
        {
            let _ = handle.cmd_tx.send(ActorCommand::Reset);
        }
    }

    /// Execute one Responses turn over the persistent WebSocket session.
    ///
    /// Issuing a new request immediately cancels any prior in-flight response stream.
    /// Dropping the returned future also immediately cancels the in-flight response stream.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn execute(
        &self,
        bearer_token: String,
        turn: WsTurnPayload,
        img_w: u32,
        img_h: u32,
        coordinate_space: CoordinateSpace,
        on_aim: Option<AimHook>,
        stream_tx: Option<mpsc::UnboundedSender<PlanStreamEvent>>,
        emitted_counter: Arc<AtomicUsize>,
    ) -> std::result::Result<Value, ResponsesWsError> {
        if self.is_in_unsupported_cooldown() {
            return Err(ResponsesWsError::FallbackToSse(anyhow!(
                "Responses WebSocket is in unsupported cooldown for '{}'",
                self.base_url
            )));
        }

        // Advance active sequence number immediately so any currently streaming turn aborts.
        let mut seq = 0u64;
        self.active_seq_tx.send_modify(|s| {
            *s += 1;
            seq = *s;
        });

        let cmd_tx = self.ensure_actor();
        let (reply_tx, reply_rx) = oneshot::channel();
        if cmd_tx
            .send(ActorCommand::Execute(Box::new(ExecuteRequest {
                seq,
                bearer_token,
                turn,
                img_w,
                img_h,
                coordinate_space,
                on_aim,
                stream_tx,
                emitted_counter,
                reply_tx,
            })))
            .is_err()
        {
            return Err(ResponsesWsError::FallbackToSse(anyhow!(
                "Responses WebSocket actor stopped unexpectedly"
            )));
        }

        match reply_rx.await {
            Ok(res) => res,
            Err(_) => Err(ResponsesWsError::Cancelled),
        }
    }
}

impl Drop for ResponsesWsSession {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.actor.lock()
            && let Some(handle) = guard.take()
        {
            handle.task.abort();
        }
    }
}

async fn run_ws_actor(
    base_url: String,
    config: ResponsesWsConfig,
    mut cmd_rx: mpsc::UnboundedReceiver<ActorCommand>,
    mut active_seq_rx: watch::Receiver<u64>,
    unsupported_until: Arc<std::sync::Mutex<Option<Instant>>>,
) {
    let mut conn: Option<LiveConnection> = None;
    let mut ping_ticker = tokio::time::interval(config.ping_interval);
    ping_ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    loop {
        tokio::select! {
            biased;
            cmd = cmd_rx.recv() => {
                let Some(cmd) = cmd else {
                    close_conn(&mut conn).await;
                    break;
                };
                match cmd {
                    ActorCommand::Reset => {
                        close_conn(&mut conn).await;
                    }
                    ActorCommand::Warm { bearer_token, reply_tx } => {
                        if let Some(c) = conn.as_ref()
                            && !c.needs_rotation(config.idle_rotation)
                        {
                            let _ = reply_tx.send(true);
                            continue;
                        }
                        close_conn(&mut conn).await;
                        match responses_ws_url(&base_url) {
                            Ok(url) => match connect_ws(&url, &bearer_token, config.connect_timeout).await {
                                Ok(ws) => {
                                    conn = Some(LiveConnection::new(ws));
                                    ping_ticker.reset();
                                    let _ = reply_tx.send(true);
                                }
                                Err(failure) => {
                                    if failure.is_unsupported()
                                        && !config.unsupported_cooldown.is_zero()
                                        && let Ok(mut g) = unsupported_until.lock()
                                    {
                                        *g = Some(Instant::now() + config.unsupported_cooldown);
                                    }
                                    let _ = reply_tx.send(false);
                                }
                            },
                            Err(_) => {
                                let _ = reply_tx.send(false);
                            }
                        }
                    }
                    ActorCommand::Execute(req) => {
                        let ExecuteRequest {
                            seq,
                            bearer_token,
                            turn,
                            img_w,
                            img_h,
                            coordinate_space,
                            on_aim,
                            stream_tx,
                            emitted_counter,
                            mut reply_tx,
                        } = *req;
                        // Mark current sequence as observed and drop stale queued requests immediately.
                        if *active_seq_rx.borrow_and_update() != seq || reply_tx.is_closed() {
                            let _ = reply_tx.send(Err(ResponsesWsError::Cancelled));
                            continue;
                        }

                        let outcome = execute_on_actor(
                            &base_url,
                            &config,
                            &mut conn,
                            &mut ping_ticker,
                            &mut active_seq_rx,
                            &unsupported_until,
                            seq,
                            &bearer_token,
                            &turn,
                            img_w,
                            img_h,
                            coordinate_space,
                            on_aim,
                            stream_tx,
                            emitted_counter,
                            &mut reply_tx,
                        )
                        .await;
                        let _ = reply_tx.send(outcome);
                    }
                }
            }
            _ = ping_ticker.tick(), if conn.is_some() => {
                let should_rotate = conn
                    .as_ref()
                    .is_some_and(|c| c.needs_rotation(config.idle_rotation));
                if should_rotate {
                    tracing::info!(
                        base_url = %base_url,
                        "rotating OpenAI Responses WebSocket connection after idle/lifetime threshold"
                    );
                    close_conn(&mut conn).await;
                } else if let Some(c) = conn.as_mut()
                    && send_ping(&mut c.ws).await.is_err()
                {
                    tracing::warn!(
                        base_url = %base_url,
                        "OpenAI Responses WebSocket heartbeat ping failed; closing for auto-reconnect"
                    );
                    close_conn(&mut conn).await;
                }
            }
            frame = next_idle_frame(&mut conn), if conn.is_some() => {
                match frame {
                    Some(Ok(Message::Ping(payload))) => {
                        if let Some(c) = conn.as_mut() {
                            let _ = tokio::time::timeout(
                                WRITE_TIMEOUT,
                                c.ws.send(Message::Pong(payload)),
                            )
                            .await;
                        }
                    }
                    Some(Ok(Message::Pong(_))) => {}
                    Some(Ok(Message::Close(_))) | None => {
                        tracing::info!(
                            base_url = %base_url,
                            "OpenAI Responses WebSocket closed by peer while idle; will auto-reconnect"
                        );
                        close_conn(&mut conn).await;
                    }
                    Some(Err(err)) => {
                        tracing::warn!(
                            base_url = %base_url,
                            error = %err,
                            "OpenAI Responses WebSocket error while idle; will auto-reconnect"
                        );
                        close_conn(&mut conn).await;
                    }
                    Some(Ok(_)) => {}
                }
            }
        }
    }
}

async fn next_idle_frame(
    conn: &mut Option<LiveConnection>,
) -> Option<std::result::Result<Message, WsError>> {
    match conn.as_mut() {
        Some(c) => c.ws.next().await,
        None => std::future::pending().await,
    }
}

async fn send_ping(ws: &mut WebSocketStream<MaybeTlsStream<TcpStream>>) -> Result<()> {
    tokio::time::timeout(
        WRITE_TIMEOUT,
        ws.send(Message::Ping(b"swoop-ping".to_vec().into())),
    )
    .await
    .context("WebSocket ping timed out")?
    .context("WebSocket ping send failed")
}

async fn close_conn(conn: &mut Option<LiveConnection>) {
    if let Some(mut c) = conn.take() {
        let _ = tokio::time::timeout(Duration::from_millis(250), c.ws.close(None)).await;
    }
}

async fn cancel_and_reset_conn(conn: &mut Option<LiveConnection>, response_id: Option<&str>) {
    if let Some(mut c) = conn.take() {
        let mut cancel_msg = json!({ "type": "response.cancel" });
        if let Some(id) = response_id.filter(|s| !s.is_empty()) {
            cancel_msg["response_id"] = Value::String(id.to_string());
        }
        let text = cancel_msg.to_string();
        let _ = tokio::time::timeout(
            CANCEL_WRITE_TIMEOUT,
            c.ws.send(Message::Text(Utf8Bytes::from(text))),
        )
        .await;
        let _ = tokio::time::timeout(CANCEL_WRITE_TIMEOUT, c.ws.close(None)).await;
        // Brief graceful drain so TCP does not emit RST while `response.cancel` is still in flight.
        let _ = tokio::time::timeout(Duration::from_millis(50), async {
            while let Some(Ok(msg)) = c.ws.next().await {
                if matches!(msg, Message::Close(_)) {
                    break;
                }
            }
        })
        .await;
    }
}

fn build_ws_create_event(
    turn: &WsTurnPayload,
    prev_response_id: Option<&str>,
    prev_call_ids: &[String],
) -> Value {
    if let Some(prev_id) = prev_response_id {
        let mut incremental_input = Vec::new();
        if let Some(outcome) = turn.latest_turn_outcome.as_ref() {
            if !prev_call_ids.is_empty() {
                for call_id in prev_call_ids {
                    incremental_input.push(json!({
                        "type": "function_call_output",
                        "call_id": call_id,
                        "output": outcome,
                    }));
                }
            } else if let Some(call_id) = turn.latest_turn_call_id.as_ref() {
                incremental_input.push(json!({
                    "type": "function_call_output",
                    "call_id": call_id,
                    "output": outcome,
                }));
            }
        }
        incremental_input.push(turn.latest_user_message.clone());

        json!({
            "type": "response.create",
            "model": turn.model,
            "instructions": turn.instructions,
            "store": false,
            "previous_response_id": prev_id,
            "input": incremental_input,
            "tools": turn.tools,
            "tool_choice": "required",
        })
    } else {
        json!({
            "type": "response.create",
            "model": turn.model,
            "instructions": turn.instructions,
            "store": false,
            "input": turn.full_input,
            "tools": turn.tools,
            "tool_choice": "required",
        })
    }
}

#[allow(clippy::too_many_arguments)]
async fn execute_on_actor(
    base_url: &str,
    config: &ResponsesWsConfig,
    conn: &mut Option<LiveConnection>,
    ping_ticker: &mut tokio::time::Interval,
    active_seq_rx: &mut watch::Receiver<u64>,
    unsupported_until: &Arc<std::sync::Mutex<Option<Instant>>>,
    seq: u64,
    bearer_token: &str,
    turn: &WsTurnPayload,
    img_w: u32,
    img_h: u32,
    coordinate_space: CoordinateSpace,
    on_aim: Option<AimHook>,
    stream_tx: Option<mpsc::UnboundedSender<PlanStreamEvent>>,
    emitted_counter: Arc<AtomicUsize>,
    reply_tx: &mut oneshot::Sender<std::result::Result<Value, ResponsesWsError>>,
) -> std::result::Result<Value, ResponsesWsError> {
    let ws_url = responses_ws_url(base_url).map_err(ResponsesWsError::FallbackToSse)?;
    let fingerprint = turn.context_fingerprint();

    // Up to 2 attempts: initial (possibly reusing existing socket + previous_response_id),
    // and 1 automatic reconnect / full-history retry if disconnected or previous_response_id expired
    // before any action was emitted to the caller.
    for attempt in 0..2u8 {
        if *active_seq_rx.borrow() != seq || reply_tx.is_closed() {
            return Err(ResponsesWsError::Cancelled);
        }

        // Proactively rotate stale/aged connections before sending a new turn.
        if conn
            .as_ref()
            .is_some_and(|c| c.needs_rotation(config.idle_rotation))
        {
            tracing::info!(
                base_url = %base_url,
                "rotating OpenAI Responses WebSocket connection before sending turn"
            );
            close_conn(conn).await;
        }

        // Establish connection if needed.
        if conn.is_none() {
            match connect_ws(&ws_url, bearer_token, config.connect_timeout).await {
                Ok(ws) => {
                    *conn = Some(LiveConnection::new(ws));
                    ping_ticker.reset();
                }
                Err(failure) => {
                    if failure.is_unsupported()
                        && !config.unsupported_cooldown.is_zero()
                        && let Ok(mut g) = unsupported_until.lock()
                    {
                        *g = Some(Instant::now() + config.unsupported_cooldown);
                    }
                    return Err(ResponsesWsError::FallbackToSse(failure.into_error()));
                }
            }
        }

        let Some(live) = conn.as_mut() else {
            return Err(ResponsesWsError::FallbackToSse(anyhow!(
                "WebSocket connection unavailable"
            )));
        };

        let prev_response_id = live.can_continue(turn, fingerprint);
        let used_incremental = prev_response_id.is_some();
        let create_event =
            build_ws_create_event(turn, prev_response_id.as_deref(), &live.last_call_ids);
        let create_text = create_event.to_string();

        // Send `response.create`.
        let send_res = tokio::time::timeout(
            WRITE_TIMEOUT,
            live.ws.send(Message::Text(Utf8Bytes::from(create_text))),
        )
        .await;
        match send_res {
            Ok(Ok(())) => {
                live.last_activity = Instant::now();
            }
            Ok(Err(err)) => {
                tracing::warn!(
                    attempt,
                    error = %err,
                    "OpenAI Responses WebSocket send failed; resetting connection"
                );
                close_conn(conn).await;
                if attempt == 0 && emitted_counter.load(Ordering::SeqCst) == 0 {
                    continue;
                }
                return Err(ResponsesWsError::FallbackToSse(
                    anyhow::Error::new(err).context("send response.create over WebSocket"),
                ));
            }
            Err(_) => {
                tracing::warn!(
                    attempt,
                    "OpenAI Responses WebSocket send timed out; resetting connection"
                );
                close_conn(conn).await;
                if attempt == 0 && emitted_counter.load(Ordering::SeqCst) == 0 {
                    continue;
                }
                return Err(ResponsesWsError::FallbackToSse(anyhow!(
                    "send response.create over WebSocket timed out"
                )));
            }
        }

        // Stream response events until terminal event, cancellation, disconnect, or timeout.
        let mut acc = ResponsesEventAccumulator::new(
            img_w,
            img_h,
            coordinate_space,
            on_aim.clone(),
            stream_tx.clone(),
            emitted_counter.clone(),
        );
        let deadline = tokio::time::sleep(config.response_timeout);
        tokio::pin!(deadline);

        enum StreamStop {
            Completed,
            Cancelled,
            TransportError(anyhow::Error),
        }

        let stop = loop {
            if *active_seq_rx.borrow() != seq || reply_tx.is_closed() {
                break StreamStop::Cancelled;
            }
            let Some(live) = conn.as_mut() else {
                break StreamStop::TransportError(anyhow!("WebSocket connection closed"));
            };

            tokio::select! {
                biased;
                _ = active_seq_rx.changed() => {
                    if *active_seq_rx.borrow() != seq {
                        break StreamStop::Cancelled;
                    }
                }
                _ = reply_tx.closed() => {
                    break StreamStop::Cancelled;
                }
                _ = &mut deadline => {
                    break StreamStop::TransportError(anyhow!(
                        "OpenAI Responses WebSocket stream timed out after {:?}",
                        config.response_timeout
                    ));
                }
                _ = ping_ticker.tick() => {
                    if let Err(err) = send_ping(&mut live.ws).await {
                        break StreamStop::TransportError(err);
                    }
                }
                frame = live.ws.next() => {
                    match frame {
                        Some(Ok(Message::Text(text))) => {
                            live.last_activity = Instant::now();
                            let ev: Value = match serde_json::from_str(&text) {
                                Ok(v) => v,
                                Err(err) => {
                                    break StreamStop::TransportError(
                                        anyhow::Error::new(err).context("decode Responses WebSocket event"),
                                    );
                                }
                            };
                            match acc.feed_event(&ev) {
                                Ok(true) => break StreamStop::Completed,
                                Ok(false) => {}
                                Err(err) => break StreamStop::TransportError(err),
                            }
                        }
                        Some(Ok(Message::Binary(bytes))) => {
                            live.last_activity = Instant::now();
                            let ev: Value = match serde_json::from_slice(&bytes) {
                                Ok(v) => v,
                                Err(err) => {
                                    break StreamStop::TransportError(
                                        anyhow::Error::new(err).context("decode binary Responses WebSocket event"),
                                    );
                                }
                            };
                            match acc.feed_event(&ev) {
                                Ok(true) => break StreamStop::Completed,
                                Ok(false) => {}
                                Err(err) => break StreamStop::TransportError(err),
                            }
                        }
                        Some(Ok(Message::Ping(payload))) => {
                            live.last_activity = Instant::now();
                            let _ = tokio::time::timeout(
                                WRITE_TIMEOUT,
                                live.ws.send(Message::Pong(payload)),
                            )
                            .await;
                        }
                        Some(Ok(Message::Pong(_))) => {
                            live.last_activity = Instant::now();
                        }
                        Some(Ok(Message::Close(_))) | None => {
                            break StreamStop::TransportError(anyhow!(
                                "OpenAI Responses WebSocket closed before response.completed"
                            ));
                        }
                        Some(Err(err)) => {
                            break StreamStop::TransportError(
                                anyhow::Error::new(err).context("read Responses WebSocket frame"),
                            );
                        }
                        Some(Ok(_)) => {}
                    }
                }
            }
        };

        match stop {
            StreamStop::Cancelled => {
                let active_resp_id = acc.current_response_id().map(str::to_string);
                cancel_and_reset_conn(conn, active_resp_id.as_deref()).await;
                return Err(ResponsesWsError::Cancelled);
            }
            StreamStop::TransportError(err) => {
                close_conn(conn).await;
                if emitted_counter.load(Ordering::SeqCst) > 0 {
                    return Err(ResponsesWsError::Fatal(err));
                }
                if attempt == 0 {
                    tracing::warn!(
                        error = %err,
                        "OpenAI Responses WebSocket interrupted before first action; reconnecting with full history"
                    );
                    continue;
                }
                return Err(ResponsesWsError::FallbackToSse(err));
            }
            StreamStop::Completed => {
                // If an incremental `previous_response_id` was rejected by the server before
                // emitting any actions, clear continuation state and retry once with full history.
                if used_incremental
                    && acc.is_previous_response_error()
                    && emitted_counter.load(Ordering::SeqCst) == 0
                    && attempt == 0
                {
                    tracing::warn!(
                        "OpenAI Responses WebSocket rejected previous_response_id; retrying with full history"
                    );
                    if let Some(live) = conn.as_mut() {
                        live.clear_continuation();
                    }
                    continue;
                }

                let (payload, response_id, call_ids) = acc.into_result();
                let is_completed = payload.get("error").is_none_or(Value::is_null)
                    && payload
                        .get("status")
                        .and_then(Value::as_str)
                        .is_none_or(|s| s == "completed");
                if let Some(live) = conn.as_mut() {
                    if is_completed && response_id.is_some() {
                        live.record_completed(response_id, call_ids, turn, fingerprint);
                    } else {
                        live.clear_continuation();
                    }
                }
                return Ok(payload);
            }
        }
    }

    Err(ResponsesWsError::FallbackToSse(anyhow!(
        "OpenAI Responses WebSocket failed after reconnect attempt"
    )))
}

#[derive(Default)]
struct ResponsesCallItem {
    item_id: String,
    call_id: String,
    name: String,
    arguments: String,
    emitted_steps: usize,
    done: bool,
    finalized: bool,
}

/// Streaming event accumulator shared by both OpenAI Responses WebSocket and Responses HTTP SSE.
pub(crate) struct ResponsesEventAccumulator {
    final_response: Option<Value>,
    response_id: Option<String>,
    calls: Vec<ResponsesCallItem>,
    text: String,
    status: String,
    error: Option<Value>,
    usage: Option<Value>,
    img_w: u32,
    img_h: u32,
    space: CoordinateSpace,
    on_aim: Option<AimHook>,
    aim_fired: bool,
    stream_tx: Option<mpsc::UnboundedSender<PlanStreamEvent>>,
    emitted_counter: Arc<AtomicUsize>,
    next_emit_slot: usize,
}

impl ResponsesEventAccumulator {
    pub(crate) fn new(
        img_w: u32,
        img_h: u32,
        space: CoordinateSpace,
        on_aim: Option<AimHook>,
        stream_tx: Option<mpsc::UnboundedSender<PlanStreamEvent>>,
        emitted_counter: Arc<AtomicUsize>,
    ) -> Self {
        Self {
            final_response: None,
            response_id: None,
            calls: Vec::new(),
            text: String::new(),
            status: "completed".to_string(),
            error: None,
            usage: None,
            img_w,
            img_h,
            space,
            on_aim,
            aim_fired: false,
            stream_tx,
            emitted_counter,
            next_emit_slot: 0,
        }
    }

    pub(crate) fn current_response_id(&self) -> Option<&str> {
        self.response_id.as_deref()
    }

    pub(crate) fn is_previous_response_error(&self) -> bool {
        let Some(err) = self.error.as_ref() else {
            return false;
        };
        let serialized = err.to_string().to_ascii_lowercase();
        serialized.contains("previous_response")
    }

    fn maybe_fire_aim(&mut self, idx: usize) {
        if self.aim_fired || self.on_aim.is_none() {
            return;
        }
        if let Some(slot) = self.calls.get(idx)
            && let Some(pt) = extract_early_aim_point_with_space(
                &slot.name,
                &slot.arguments,
                self.img_w,
                self.img_h,
                self.space,
            )
        {
            self.aim_fired = true;
            if let Some(hook) = &self.on_aim {
                (hook.0)(pt);
            }
        }
    }

    fn maybe_emit_ready(&mut self) {
        let Some(tx) = self.stream_tx.clone() else {
            return;
        };
        while self.next_emit_slot < self.calls.len() {
            let idx = self.next_emit_slot;
            if self.calls[idx].name == "act" && !self.calls[idx].finalized {
                let steps = extract_completed_act_steps(
                    &self.calls[idx].arguments,
                    self.calls[idx].emitted_steps,
                );
                for step in steps {
                    if let Ok(parsed) = parse_tool_call_with_space(
                        "act",
                        &json!({ "steps": [step] }),
                        self.img_w,
                        self.img_h,
                        self.space,
                    ) {
                        self.calls[idx].emitted_steps += 1;
                        for action in parsed {
                            if tx.send(PlanStreamEvent::Action(action)).is_ok() {
                                self.emitted_counter.fetch_add(1, Ordering::SeqCst);
                            }
                        }
                    } else {
                        break;
                    }
                }
            }
            if !self.calls[idx].done {
                break;
            }
            if !self.calls[idx].finalized && !self.calls[idx].name.is_empty() {
                let raw = if self.calls[idx].arguments.is_empty() {
                    "{}"
                } else {
                    self.calls[idx].arguments.as_str()
                };
                if let Ok(args) = serde_json::from_str::<Value>(raw)
                    && let Ok(actions) = parse_tool_call_with_space(
                        &self.calls[idx].name,
                        &args,
                        self.img_w,
                        self.img_h,
                        self.space,
                    )
                {
                    let skip = self.calls[idx].emitted_steps;
                    for action in actions.into_iter().skip(skip) {
                        if tx.send(PlanStreamEvent::Action(action)).is_ok() {
                            self.emitted_counter.fetch_add(1, Ordering::SeqCst);
                        }
                    }
                    self.calls[idx].finalized = true;
                }
            }
            self.next_emit_slot += 1;
        }
    }

    fn find_or_push_call(&mut self, item_id: &str) -> usize {
        if !item_id.is_empty()
            && let Some(pos) = self.calls.iter().position(|c| c.item_id == item_id)
        {
            return pos;
        }
        if !self.calls.is_empty() && item_id.is_empty() {
            return self.calls.len() - 1;
        }
        self.calls.push(ResponsesCallItem {
            item_id: item_id.to_string(),
            ..Default::default()
        });
        self.calls.len() - 1
    }

    pub(crate) fn feed_sse_line(&mut self, line: &str) -> Result<bool> {
        let Some(data) = line.strip_prefix("data:") else {
            return Ok(false);
        };
        let data = data.trim();
        if data.is_empty() {
            return Ok(false);
        }
        if data == "[DONE]" {
            return Ok(true);
        }
        let ev: Value = serde_json::from_str(data).with_context(|| {
            format!(
                "decode OpenAI Responses SSE event: {}",
                &data[..data.len().min(120)]
            )
        })?;
        self.feed_event(&ev)
    }

    pub(crate) fn feed_event(&mut self, ev: &Value) -> Result<bool> {
        match ev.get("type").and_then(Value::as_str) {
            Some("response.created") | Some("response.in_progress") => {
                if let Some(id) = ev.pointer("/response/id").and_then(Value::as_str)
                    && !id.is_empty()
                {
                    self.response_id = Some(id.to_string());
                }
            }
            Some("response.output_item.added") => {
                if let Some(item) = ev.get("item")
                    && item.get("type").and_then(Value::as_str) == Some("function_call")
                {
                    let item_id = item.get("id").and_then(Value::as_str).unwrap_or("");
                    let idx = self.find_or_push_call(item_id);
                    let slot = &mut self.calls[idx];
                    if let Some(cid) = item.get("call_id").and_then(Value::as_str) {
                        slot.call_id = cid.to_string();
                    }
                    if let Some(name) = item.get("name").and_then(Value::as_str) {
                        slot.name = name.to_string();
                    }
                    if let Some(args) = item.get("arguments").and_then(Value::as_str)
                        && !args.is_empty()
                    {
                        slot.arguments = args.to_string();
                    }
                    self.maybe_fire_aim(idx);
                }
            }
            Some("response.function_call_arguments.delta") => {
                let item_id = ev.get("item_id").and_then(Value::as_str).unwrap_or("");
                let idx = self.find_or_push_call(item_id);
                if let Some(delta) = ev.get("delta").and_then(Value::as_str) {
                    self.calls[idx].arguments.push_str(delta);
                }
                self.maybe_fire_aim(idx);
                self.maybe_emit_ready();
            }
            Some("response.function_call_arguments.done") => {
                let item_id = ev.get("item_id").and_then(Value::as_str).unwrap_or("");
                let idx = self.find_or_push_call(item_id);
                if let Some(name) = ev.get("name").and_then(Value::as_str)
                    && self.calls[idx].name.is_empty()
                {
                    self.calls[idx].name = name.to_string();
                }
                if let Some(args) = ev.get("arguments").and_then(Value::as_str) {
                    self.calls[idx].arguments = args.to_string();
                }
                self.calls[idx].done = true;
                self.maybe_fire_aim(idx);
                self.maybe_emit_ready();
            }
            Some("response.output_item.done") => {
                if let Some(item) = ev.get("item")
                    && item.get("type").and_then(Value::as_str) == Some("function_call")
                {
                    let item_id = item.get("id").and_then(Value::as_str).unwrap_or("");
                    let idx = self.find_or_push_call(item_id);
                    if let Some(cid) = item.get("call_id").and_then(Value::as_str)
                        && !cid.is_empty()
                    {
                        self.calls[idx].call_id = cid.to_string();
                    }
                    if let Some(name) = item.get("name").and_then(Value::as_str)
                        && !name.is_empty()
                    {
                        self.calls[idx].name = name.to_string();
                    }
                    if let Some(args) = item.get("arguments").and_then(Value::as_str)
                        && !args.is_empty()
                    {
                        self.calls[idx].arguments = args.to_string();
                    }
                    self.calls[idx].done = true;
                    self.maybe_fire_aim(idx);
                    self.maybe_emit_ready();
                }
            }
            Some("response.output_text.delta") => {
                if let Some(delta) = ev.get("delta").and_then(Value::as_str) {
                    self.text.push_str(delta);
                }
            }
            Some("response.completed") => {
                if let Some(resp) = ev.get("response") {
                    if let Some(id) = resp.get("id").and_then(Value::as_str)
                        && !id.is_empty()
                    {
                        self.response_id = Some(id.to_string());
                    }
                    self.final_response = Some(resp.clone());
                }
                return Ok(true);
            }
            Some("response.incomplete") => {
                self.status = "incomplete".to_string();
                if let Some(resp) = ev.get("response") {
                    if let Some(id) = resp.get("id").and_then(Value::as_str)
                        && !id.is_empty()
                    {
                        self.response_id = Some(id.to_string());
                    }
                    self.final_response = Some(resp.clone());
                }
                return Ok(true);
            }
            Some("response.failed") => {
                self.status = "failed".to_string();
                if let Some(resp) = ev.get("response") {
                    if let Some(id) = resp.get("id").and_then(Value::as_str)
                        && !id.is_empty()
                    {
                        self.response_id = Some(id.to_string());
                    }
                    self.final_response = Some(resp.clone());
                }
                return Ok(true);
            }
            Some("error") => {
                self.status = "failed".to_string();
                self.error = Some(ev.clone());
                return Ok(true);
            }
            _ => {}
        }
        Ok(false)
    }

    pub(crate) fn into_payload(self) -> Value {
        self.into_result().0
    }

    pub(crate) fn into_result(self) -> (Value, Option<String>, Vec<String>) {
        let mut response_id = self.response_id;
        let payload = if let Some(resp) = self.final_response
            && resp.get("output").and_then(Value::as_array).is_some()
        {
            if response_id.is_none() {
                response_id = resp
                    .get("id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
            }
            resp
        } else {
            let mut output = Vec::new();
            if !self.text.is_empty() {
                output.push(json!({
                    "type": "message",
                    "status": "completed",
                    "content": [{ "type": "output_text", "text": self.text }]
                }));
            }
            for (i, c) in self.calls.into_iter().enumerate() {
                if c.name.is_empty() {
                    continue;
                }
                output.push(json!({
                    "type": "function_call",
                    "status": "completed",
                    "call_id": if c.call_id.is_empty() { format!("fc_{i}") } else { c.call_id },
                    "name": c.name,
                    "arguments": if c.arguments.is_empty() { "{}".to_string() } else { c.arguments }
                }));
            }
            let mut root = json!({
                "status": self.status,
                "output": output
            });
            if let Some(id) = response_id.as_ref() {
                root["id"] = Value::String(id.clone());
            }
            if let Some(err) = self.error {
                root["error"] = err;
            }
            if let Some(usage) = self.usage {
                root["usage"] = usage;
            }
            root
        };

        let call_ids = payload
            .get("output")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter(|item| {
                        item.get("type").and_then(Value::as_str) == Some("function_call")
                    })
                    .filter_map(|item| item.get("call_id").and_then(Value::as_str))
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();

        (payload, response_id, call_ids)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chatgpt_oauth::{ChatGptOAuthCredentials, OAuthTokenManager};
    use crate::{
        ModelProfile, OpenAiOperatorModel, OpenAiWireMode, OperatorModel, PlanRequest,
        ProviderKind, SpeedTier, TurnRecord,
    };
    use std::sync::Mutex;
    use std::sync::atomic::AtomicBool;
    use swoop_tools::AgentAction;
    use swoop_vision::{DisplayInfo, FrameFormat, ScreenFrame, ScreenRect};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    fn sample_plan_request(instruction: &str, step_index: u32) -> PlanRequest {
        let display = DisplayInfo {
            id: "mock".into(),
            name: "Primary".into(),
            bounds: ScreenRect {
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
            },
            scale_factor: 1.0,
            is_primary: true,
        };
        PlanRequest {
            instruction: instruction.into(),
            step_index,
            frame: ScreenFrame {
                display,
                width: 1920,
                height: 1080,
                bytes: vec![0xFF, 0xD8, 0xFF, 0xD9],
                format: FrameFormat::Jpeg,
            },
            foreground_process: Some("notepad.exe".into()),
            foreground_title: Some("Untitled".into()),
            foreground_elevated: false,
            is_admin: false,
            high_res: false,
            history: Vec::new(),
            available_tools: Vec::new(),
            tool_descriptors: Vec::new(),
            zoom_crop: None,
            miss_cross_hint: None,
            working_notes: Vec::new(),
            live_screen_context: None,
            user_preferences: Vec::new(),
            on_aim: None,
        }
    }

    #[test]
    fn responses_ws_url_converts_http_https_and_deduplicates_suffix() {
        assert_eq!(
            responses_ws_url("https://api.openai.com/v1").unwrap(),
            "wss://api.openai.com/v1/responses"
        );
        assert_eq!(
            responses_ws_url("https://api.openai.com/v1/responses/").unwrap(),
            "wss://api.openai.com/v1/responses"
        );
        assert_eq!(
            responses_ws_url("http://127.0.0.1:8080/v1/").unwrap(),
            "ws://127.0.0.1:8080/v1/responses"
        );
        assert_eq!(
            responses_ws_url("wss://example.com/v1/responses").unwrap(),
            "wss://example.com/v1/responses"
        );
    }

    #[tokio::test]
    async fn responses_ws_incremental_previous_response_id_and_streaming_aim() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let accept_count = Arc::new(AtomicUsize::new(0));
        let received_events: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let release_step1 = Arc::new(tokio::sync::Notify::new());

        let accept_srv = accept_count.clone();
        let received_srv = received_events.clone();
        let release_srv = release_step1.clone();

        tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            accept_srv.fetch_add(1, Ordering::SeqCst);
            let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();

            // Turn 0: stream an `act` with 2 steps; pause between step 0 and step 1.
            if let Some(Ok(Message::Text(text))) = ws.next().await {
                let req: Value = serde_json::from_str(&text).unwrap();
                received_srv.lock().unwrap().push(req);

                let evs_part1 = vec![
                    json!({ "type": "response.created", "response": { "id": "resp_turn_0" } }),
                    json!({
                        "type": "response.output_item.added",
                        "item": { "id": "fc_0", "call_id": "srv_call_0", "type": "function_call", "name": "act", "arguments": "" }
                    }),
                    json!({
                        "type": "response.function_call_arguments.delta",
                        "item_id": "fc_0",
                        "delta": "{\"steps\":[{\"action\":\"click\",\"x\":640,\"y\":360},"
                    }),
                ];
                for ev in evs_part1 {
                    ws.send(Message::Text(Utf8Bytes::from(ev.to_string())))
                        .await
                        .unwrap();
                }

                // Wait until caller proves step 0 arrived mid-stream AND AimHook fired!
                release_srv.notified().await;

                let full_args = "{\"steps\":[{\"action\":\"click\",\"x\":640,\"y\":360},{\"action\":\"type_text\",\"text\":\"hello\"}]}";
                let evs_part2 = vec![
                    json!({
                        "type": "response.function_call_arguments.delta",
                        "item_id": "fc_0",
                        "delta": "{\"action\":\"type_text\",\"text\":\"hello\"}]}"
                    }),
                    json!({
                        "type": "response.function_call_arguments.done",
                        "item_id": "fc_0",
                        "arguments": full_args
                    }),
                    json!({
                        "type": "response.completed",
                        "response": {
                            "id": "resp_turn_0",
                            "status": "completed",
                            "output": [{
                                "type": "function_call",
                                "status": "completed",
                                "call_id": "srv_call_0",
                                "name": "act",
                                "arguments": full_args
                            }],
                            "usage": { "input_tokens": 100, "output_tokens": 20 }
                        }
                    }),
                ];
                for ev in evs_part2 {
                    ws.send(Message::Text(Utf8Bytes::from(ev.to_string())))
                        .await
                        .unwrap();
                }
            }

            // Turn 1: incremental continuation on the SAME WebSocket connection.
            if let Some(Ok(Message::Text(text))) = ws.next().await {
                let req: Value = serde_json::from_str(&text).unwrap();
                received_srv.lock().unwrap().push(req);

                let done = json!({
                    "type": "response.completed",
                    "response": {
                        "id": "resp_turn_1",
                        "status": "completed",
                        "output": [{
                            "type": "function_call",
                            "status": "completed",
                            "call_id": "srv_call_1",
                            "name": "finish",
                            "arguments": "{\"summary\":\"done\"}"
                        }]
                    }
                });
                ws.send(Message::Text(Utf8Bytes::from(done.to_string())))
                    .await
                    .unwrap();
            }

            // Turn 2: fresh task (step_index 0, new instruction) -> no previous_response_id.
            if let Some(Ok(Message::Text(text))) = ws.next().await {
                let req: Value = serde_json::from_str(&text).unwrap();
                received_srv.lock().unwrap().push(req);

                let done = json!({
                    "type": "response.completed",
                    "response": {
                        "id": "resp_new_task",
                        "status": "completed",
                        "output": [{
                            "type": "function_call",
                            "status": "completed",
                            "call_id": "srv_call_2",
                            "name": "finish",
                            "arguments": "{\"summary\":\"fresh\"}"
                        }]
                    }
                });
                ws.send(Message::Text(Utf8Bytes::from(done.to_string())))
                    .await
                    .unwrap();
            }
        });

        let model = Arc::new(
            OpenAiOperatorModel::new(
                ModelProfile {
                    name: "ws-test".into(),
                    provider: ProviderKind::OpenAi,
                    base_url: format!("http://{addr}/v1"),
                    model_id: "gpt-5".into(),
                    tier: SpeedTier::Standard,
                },
                "sk-ws-test",
                OpenAiWireMode::Responses,
                80,
            )
            .unwrap(),
        );

        let aimed = Arc::new(AtomicBool::new(false));
        let aimed_hook = aimed.clone();
        let mut req0 = sample_plan_request("Type hello in notepad", 0);
        req0.on_aim = Some(AimHook(Arc::new(move |_| {
            aimed_hook.store(true, Ordering::SeqCst);
        })));

        let (tx, mut rx) = mpsc::unbounded_channel();
        let model_turn0 = model.clone();
        let handle = tokio::spawn(async move { model_turn0.plan_stream(&req0, tx).await });

        // Step 0 must arrive mid-stream BEFORE we notify `release_step1`.
        let first = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .expect("step 0 should stream before completion")
            .expect("stream channel open");
        assert!(matches!(
            first,
            PlanStreamEvent::Action(AgentAction::Click { .. })
        ));
        assert!(
            aimed.load(Ordering::SeqCst),
            "AimHook must fire early over Responses WebSocket"
        );

        release_step1.notify_one();
        let second = rx.recv().await.unwrap();
        assert!(matches!(
            second,
            PlanStreamEvent::Action(AgentAction::TypeText { ref text }) if text == "hello"
        ));
        let completed = rx.recv().await.unwrap();
        assert!(matches!(completed, PlanStreamEvent::Completed { .. }));
        handle.await.unwrap().unwrap();

        // Turn 1: same task, synthetic call_id in history -> must send previous_response_id + real srv_call_0!
        let mut req1 = sample_plan_request("Type hello in notepad", 1);
        req1.history.push(TurnRecord {
            thought: "old thought".into(),
            actions_summary: "click + type".into(),
            outcome: "Typed hello successfully".into(),
            image_data_url: None,
            call_id: Some("call_turn_1".into()),
            tool_name: Some("act".into()),
            tool_arguments: Some("{\"steps\":[]}".into()),
        });
        let resp1 = model.plan(&req1).await.unwrap();
        assert_eq!(
            resp1.actions,
            vec![AgentAction::Finish {
                summary: "done".into()
            }]
        );

        // Turn 2: brand new task -> must omit previous_response_id.
        let req2 = sample_plan_request("Open settings", 0);
        let resp2 = model.plan(&req2).await.unwrap();
        assert_eq!(
            resp2.actions,
            vec![AgentAction::Finish {
                summary: "fresh".into()
            }]
        );

        assert_eq!(
            accept_count.load(Ordering::SeqCst),
            1,
            "all 3 turns must reuse 1 persistent WebSocket connection"
        );

        let recorded = received_events.lock().unwrap();
        assert_eq!(recorded.len(), 3);
        // Turn 0 has no previous_response_id
        assert!(recorded[0].get("previous_response_id").is_none());
        assert_eq!(recorded[0]["type"], "response.create");

        // Turn 1 uses previous_response_id="resp_turn_0" and ONLY incremental output + new user frame!
        assert_eq!(recorded[1]["previous_response_id"], "resp_turn_0");
        let turn1_input = recorded[1]["input"].as_array().unwrap();
        assert_eq!(
            turn1_input.len(),
            2,
            "incremental input should only have tool output + latest user message"
        );
        assert_eq!(turn1_input[0]["type"], "function_call_output");
        assert_eq!(turn1_input[0]["call_id"], "srv_call_0");
        assert_eq!(turn1_input[0]["output"], "Typed hello successfully");
        assert_eq!(turn1_input[1]["role"], "user");
        // Must NOT re-send prior `function_call` history item!
        assert!(
            !turn1_input
                .iter()
                .any(|item| item.get("type").and_then(Value::as_str) == Some("function_call")),
            "incremental turn must not resend full prior function_call history"
        );

        // Turn 2 (new task) omits previous_response_id.
        assert!(recorded[2].get("previous_response_id").is_none());
    }

    #[tokio::test]
    async fn responses_ws_oauth_authenticates_and_persists_session() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let captured_auth = Arc::new(Mutex::new(String::new()));
        let auth_srv = captured_auth.clone();

        tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_hdr_async(
                tcp,
                move |req: &tokio_tungstenite::tungstenite::handshake::server::Request,
                      resp: tokio_tungstenite::tungstenite::handshake::server::Response| {
                    if let Some(val) = req.headers().get("authorization")
                        && let Ok(s) = val.to_str()
                    {
                        *auth_srv.lock().unwrap() = s.to_string();
                    }
                    Ok(resp)
                },
            )
            .await
            .unwrap();
            if let Some(Ok(Message::Text(_))) = ws.next().await {
                let done = json!({
                    "type": "response.completed",
                    "response": {
                        "id": "resp_oauth_1",
                        "status": "completed",
                        "output": [{
                            "type": "function_call",
                            "status": "completed",
                            "call_id": "call_o1",
                            "name": "finish",
                            "arguments": "{\"summary\":\"oauth ok\"}"
                        }]
                    }
                });
                ws.send(Message::Text(Utf8Bytes::from(done.to_string())))
                    .await
                    .unwrap();
            }
        });

        let creds = ChatGptOAuthCredentials {
            client_id: "cid".into(),
            host_id: "hid".into(),
            access_token: "oauth-secret-token".into(),
            refresh_token: "rt".into(),
            expires_at_unix: 0,
            email: Some("user@example.com".into()),
            plan_type: Some("plus".into()),
            account_id: None,
        };
        let mgr = Arc::new(OAuthTokenManager::new("SWOOP_OAUTH_TEST", None, creds));
        let model = OpenAiOperatorModel::new_oauth(
            ModelProfile {
                name: "oauth-ws".into(),
                provider: ProviderKind::OpenAi,
                base_url: format!("http://{addr}/v1"),
                model_id: "gpt-5".into(),
                tier: SpeedTier::Standard,
            },
            mgr,
            80,
        )
        .unwrap();

        let plan = model
            .plan(&sample_plan_request("Verify OAuth WS", 0))
            .await
            .unwrap();
        assert_eq!(
            plan.actions,
            vec![AgentAction::Finish {
                summary: "oauth ok".into()
            }]
        );
        assert_eq!(
            captured_auth.lock().unwrap().as_str(),
            "Bearer oauth-secret-token"
        );
    }

    #[tokio::test]
    async fn responses_ws_ping_heartbeat_idle_rotation_and_auto_reconnect() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let connections = Arc::new(AtomicUsize::new(0));
        let ping_seen = Arc::new(AtomicBool::new(false));
        let prev_ids: Arc<Mutex<Vec<Option<String>>>> = Arc::new(Mutex::new(Vec::new()));

        let conn_srv = connections.clone();
        let ping_srv = ping_seen.clone();
        let prev_srv = prev_ids.clone();

        tokio::spawn(async move {
            for conn_idx in 0..3usize {
                let Ok((tcp, _)) = listener.accept().await else {
                    break;
                };
                conn_srv.fetch_add(1, Ordering::SeqCst);
                let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
                while let Some(Ok(msg)) = ws.next().await {
                    match msg {
                        Message::Ping(p) => {
                            ping_srv.store(true, Ordering::SeqCst);
                            let _ = ws.send(Message::Pong(p)).await;
                        }
                        Message::Text(text) => {
                            let req: Value = serde_json::from_str(&text).unwrap();
                            prev_srv.lock().unwrap().push(
                                req.get("previous_response_id")
                                    .and_then(Value::as_str)
                                    .map(str::to_string),
                            );
                            let done = json!({
                                "type": "response.completed",
                                "response": {
                                    "id": format!("resp_conn_{conn_idx}"),
                                    "status": "completed",
                                    "output": [{
                                        "type": "function_call",
                                        "status": "completed",
                                        "call_id": format!("call_{conn_idx}"),
                                        "name": "finish",
                                        "arguments": format!("{{\"summary\":\"conn_{conn_idx}\"}}")
                                    }]
                                }
                            });
                            let _ = ws
                                .send(Message::Text(Utf8Bytes::from(done.to_string())))
                                .await;
                            // On connection 1, abruptly drop socket after replying to test auto-reconnect!
                            if conn_idx == 1 {
                                drop(ws);
                                break;
                            }
                        }
                        Message::Close(_) => break,
                        _ => {}
                    }
                }
            }
        });

        let model = OpenAiOperatorModel::new(
            ModelProfile {
                name: "ws-lifecycle".into(),
                provider: ProviderKind::OpenAi,
                base_url: format!("http://{addr}/v1"),
                model_id: "gpt-5".into(),
                tier: SpeedTier::Standard,
            },
            "sk-lifecycle",
            OpenAiWireMode::Responses,
            80,
        )
        .unwrap()
        .with_ws_config(ResponsesWsConfig {
            idle_rotation: Duration::from_millis(260),
            ping_interval: Duration::from_millis(60),
            connect_timeout: Duration::from_secs(3),
            response_timeout: Duration::from_secs(5),
            unsupported_cooldown: Duration::from_secs(1),
        });

        // Turn 0 opens connection 0.
        let r0 = model.plan(&sample_plan_request("Task A", 0)).await.unwrap();
        assert_eq!(
            r0.actions,
            vec![AgentAction::Finish {
                summary: "conn_0".into()
            }]
        );

        // Wait long enough for Ping heartbeat AND idle rotation (> 260ms).
        tokio::time::sleep(Duration::from_millis(340)).await;
        assert!(
            ping_seen.load(Ordering::SeqCst),
            "idle WebSocket must emit periodic Ping heartbeats"
        );

        // Turn 1 after rotation must open connection 1 with full input (no stale previous_response_id).
        let mut req1 = sample_plan_request("Task A", 1);
        req1.history.push(TurnRecord {
            thought: "t0".into(),
            actions_summary: "finish".into(),
            outcome: "ok".into(),
            image_data_url: None,
            call_id: Some("call_turn_1".into()),
            tool_name: Some("finish".into()),
            tool_arguments: Some("{}".into()),
        });
        let r1 = model.plan(&req1).await.unwrap();
        assert_eq!(
            r1.actions,
            vec![AgentAction::Finish {
                summary: "conn_1".into()
            }]
        );

        // Allow server's abrupt drop of connection 1 to propagate, then Turn 2 must auto-reconnect on connection 2!
        tokio::time::sleep(Duration::from_millis(50)).await;
        let mut req2 = sample_plan_request("Task A", 2);
        req2.history = req1.history.clone();
        let r2 = model.plan(&req2).await.unwrap();
        assert_eq!(
            r2.actions,
            vec![AgentAction::Finish {
                summary: "conn_2".into()
            }]
        );

        assert_eq!(connections.load(Ordering::SeqCst), 3);
        let seen_prev = prev_ids.lock().unwrap();
        assert_eq!(*seen_prev, vec![None, None, None]);
    }

    #[tokio::test]
    async fn responses_ws_cancels_in_flight_on_drop_and_on_new_request() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let cancel_count = Arc::new(AtomicUsize::new(0));
        let cancel_srv = cancel_count.clone();
        let turn_started = Arc::new(tokio::sync::Notify::new());
        let turn_started_srv = turn_started.clone();

        tokio::spawn(async move {
            for conn_idx in 0..3usize {
                let Ok((tcp, _)) = listener.accept().await else {
                    break;
                };
                let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
                if let Some(Ok(Message::Text(_))) = ws.next().await {
                    let created = json!({
                        "type": "response.created",
                        "response": { "id": format!("resp_inflight_{conn_idx}") }
                    });
                    let _ = ws
                        .send(Message::Text(Utf8Bytes::from(created.to_string())))
                        .await;
                    if conn_idx < 2 {
                        // Stall on connections 0 (Drop test) and 1 (Supersede test) until cancelled.
                        turn_started_srv.notify_one();
                        while let Some(Ok(msg)) = ws.next().await {
                            match msg {
                                Message::Text(t) if t.contains("response.cancel") => {
                                    cancel_srv.fetch_add(1, Ordering::SeqCst);
                                    break;
                                }
                                Message::Close(_) => break,
                                _ => {}
                            }
                        }
                    } else {
                        // Connection 2 (superseding request) completes normally!
                        let done = json!({
                            "type": "response.completed",
                            "response": {
                                "id": "resp_superseding",
                                "status": "completed",
                                "output": [{
                                    "type": "function_call",
                                    "status": "completed",
                                    "call_id": "call_new",
                                    "name": "finish",
                                    "arguments": "{\"summary\":\"new request won\"}"
                                }]
                            }
                        });
                        let _ = ws
                            .send(Message::Text(Utf8Bytes::from(done.to_string())))
                            .await;
                    }
                }
            }
        });

        let model = Arc::new(
            OpenAiOperatorModel::new(
                ModelProfile {
                    name: "ws-cancel".into(),
                    provider: ProviderKind::OpenAi,
                    base_url: format!("http://{addr}/v1"),
                    model_id: "gpt-5".into(),
                    tier: SpeedTier::Standard,
                },
                "sk-cancel",
                OpenAiWireMode::Responses,
                80,
            )
            .unwrap(),
        );

        // 1. Dropping an in-flight future immediately aborts and sends `response.cancel`.
        {
            let m = model.clone();
            let req = sample_plan_request("Stalled drop test", 0);
            let fut = tokio::spawn(async move { m.plan(&req).await });
            tokio::time::timeout(Duration::from_secs(2), turn_started.notified())
                .await
                .expect("turn 0 should start streaming");
            fut.abort();
            let _ = fut.await;
        }
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert_eq!(
            cancel_count.load(Ordering::SeqCst),
            1,
            "dropping an in-flight request must cancel the server stream"
        );

        // 2. Issuing a new request immediately cancels the prior in-flight stream and succeeds.
        let m_old = model.clone();
        let req_old = sample_plan_request("Stalled superseded test", 0);
        let old_handle = tokio::spawn(async move { m_old.plan(&req_old).await });
        tokio::time::timeout(Duration::from_secs(2), turn_started.notified())
            .await
            .expect("old request should start streaming");

        let req_new = sample_plan_request("Fresh superseding request", 0);
        let new_res = model.plan(&req_new).await.unwrap();
        assert_eq!(
            new_res.actions,
            vec![AgentAction::Finish {
                summary: "new request won".into()
            }]
        );

        let old_res = tokio::time::timeout(Duration::from_secs(2), old_handle)
            .await
            .expect("superseded request must terminate immediately")
            .unwrap();
        assert!(
            old_res.is_err(),
            "superseded request must fail as cancelled instead of hanging"
        );
        assert_eq!(
            cancel_count.load(Ordering::SeqCst),
            2,
            "new request must cancel the prior in-flight server stream"
        );
    }

    #[tokio::test]
    async fn responses_ws_falls_back_seamlessly_to_http_sse_on_handshake_failure() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let saw_ws_upgrade = Arc::new(AtomicBool::new(false));
        let saw_sse_post = Arc::new(AtomicBool::new(false));
        let ws_srv = saw_ws_upgrade.clone();
        let sse_srv = saw_sse_post.clone();

        tokio::spawn(async move {
            for _ in 0..3 {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let mut req_bytes = Vec::new();
                let mut buf = [0u8; 4096];
                let mut expected_total: Option<usize> = None;
                loop {
                    let n = socket.read(&mut buf).await.unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    req_bytes.extend_from_slice(&buf[..n]);
                    if expected_total.is_none()
                        && let Some(pos) = req_bytes.windows(4).position(|w| w == b"\r\n\r\n")
                    {
                        let headers = String::from_utf8_lossy(&req_bytes[..pos]);
                        let content_len = headers
                            .lines()
                            .find_map(|line| {
                                let (k, v) = line.split_once(':')?;
                                k.eq_ignore_ascii_case("content-length")
                                    .then(|| v.trim().parse::<usize>().ok())
                                    .flatten()
                            })
                            .unwrap_or(0);
                        expected_total = Some(pos + 4 + content_len);
                    }
                    if let Some(total) = expected_total
                        && req_bytes.len() >= total
                    {
                        break;
                    }
                }
                let raw = String::from_utf8_lossy(&req_bytes);
                if raw.starts_with("GET ") {
                    ws_srv.store(true, Ordering::SeqCst);
                    let body = r#"{"error":"websocket not supported on this relay"}"#;
                    let resp = format!(
                        "HTTP/1.1 426 Upgrade Required\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = socket.write_all(resp.as_bytes()).await;
                    let _ = socket.shutdown().await;
                } else {
                    sse_srv.store(true, Ordering::SeqCst);
                    let sse = concat!(
                        "event: response.output_item.added\n",
                        "data: {\"type\":\"response.output_item.added\",\"item\":{\"id\":\"fc_fb\",\"call_id\":\"call_fb\",\"type\":\"function_call\",\"name\":\"click\",\"arguments\":\"\"}}\n\n",
                        "event: response.function_call_arguments.delta\n",
                        "data: {\"type\":\"response.function_call_arguments.delta\",\"item_id\":\"fc_fb\",\"delta\":\"{\\\"x\\\":500,\\\"y\\\":400}\"}\n\n",
                        "event: response.function_call_arguments.done\n",
                        "data: {\"type\":\"response.function_call_arguments.done\",\"item_id\":\"fc_fb\",\"arguments\":\"{\\\"x\\\":500,\\\"y\\\":400}\"}\n\n",
                        "event: response.completed\n",
                        "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_sse\",\"status\":\"completed\",\"output\":[{\"type\":\"function_call\",\"status\":\"completed\",\"call_id\":\"call_fb\",\"name\":\"click\",\"arguments\":\"{\\\"x\\\":500,\\\"y\\\":400}\"}]}}\n\n"
                    );
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        sse.len(),
                        sse
                    );
                    let _ = socket.write_all(resp.as_bytes()).await;
                    let _ = socket.shutdown().await;
                    break;
                }
            }
        });

        let model = OpenAiOperatorModel::new(
            ModelProfile {
                name: "ws-fallback".into(),
                provider: ProviderKind::OpenAi,
                base_url: format!("http://{addr}/v1"),
                model_id: "gpt-4.1".into(),
                tier: SpeedTier::Standard,
            },
            "sk-fallback",
            OpenAiWireMode::Responses,
            80,
        )
        .unwrap();

        let aimed = Arc::new(AtomicBool::new(false));
        let aimed_hook = aimed.clone();
        let mut req = sample_plan_request("Click button", 0);
        req.on_aim = Some(AimHook(Arc::new(move |_| {
            aimed_hook.store(true, Ordering::SeqCst);
        })));

        let plan = model.plan(&req).await.unwrap();
        assert!(matches!(plan.actions[0], AgentAction::Click { .. }));
        assert!(saw_ws_upgrade.load(Ordering::SeqCst), "should try WS first");
        assert!(
            saw_sse_post.load(Ordering::SeqCst),
            "should seamlessly fall back to HTTP SSE"
        );
        assert!(
            aimed.load(Ordering::SeqCst),
            "AimHook must still fire on SSE fallback"
        );
        assert!(!model.last_response_used_ws());
        assert!(model.last_response_was_sse());
    }
}
