//! Unified model provider abstractions, OpenAI/Anthropic vision adapters, and offline mock model.

pub mod anthropic;
pub mod chatgpt_oauth;
pub mod gemini;
pub mod openai;
pub mod probe;
pub mod responses_ws;
pub mod router;
pub mod schema;

pub use anthropic::AnthropicOperatorModel;
pub use chatgpt_oauth::{
    ChatGptOAuthCredentials, ChatGptOAuthStatus, OAuthTokenManager, chatgpt_oauth_status,
    clear_chatgpt_oauth, ensure_fresh_oauth_token, load_chatgpt_oauth, login_chatgpt_oauth,
    login_chatgpt_oauth_with_url,
};
pub use gemini::GeminiOperatorModel;
pub use openai::{OpenAiOperatorModel, OpenAiWireMode};
pub use probe::{ProbeReport, probe_protocol, probe_provider};
pub use responses_ws::{
    ResponsesWsConfig, ResponsesWsSession, probe_responses_ws_handshake, responses_ws_url,
};
pub use router::{FailoverOperatorModel, ProviderHealth};
pub use schema::CoordinateSpace;

use anyhow::{Result, bail};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use swoop_storage::{ProviderEntry, SecretVault, resolve_secret};
use swoop_tools::{AgentAction, ToolDescriptor};
use swoop_vision::{NormalizedPoint, ScreenFrame};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderKind {
    OpenAi,
    Anthropic,
    Gemini,
    DeepSeek,
    OpenAiCompatible,
    LocalOllama,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SpeedTier {
    Fast,
    Standard,
    Economy,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelProfile {
    pub name: String,
    pub provider: ProviderKind,
    pub base_url: String,
    pub model_id: String,
    pub tier: SpeedTier,
}

/// Callback fired mid-stream as soon as the first pointer target `(x, y)` arrives so the
/// floating cursor can begin flying in parallel with the rest of the streamed response.
#[derive(Clone)]
pub struct AimHook(pub Arc<dyn Fn(NormalizedPoint) + Send + Sync>);

impl std::fmt::Debug for AimHook {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("AimHook(..)")
    }
}

/// Optional 2× enlarged local crop attached alongside the full screenshot when recovering from
/// a missed click or inspecting a small UI target.
#[derive(Debug, Clone)]
pub struct ZoomCropAttachment {
    pub data_url: String,
    pub caption: String,
    /// Normalized `[left, top, right, bottom]` bounds in `[0.0, 1.0]` of the full screenshot,
    /// allowing each model adapter to project exact coordinates in the encoded image's space.
    pub region_norm: Option<[f32; 4]>,
}

impl ZoomCropAttachment {
    /// Format a coordinate-consistent caption using the exact dimensions `(img_w, img_h)` and
    /// `CoordinateSpace` of the full screenshot sent alongside this crop.
    pub fn format_caption(&self, img_w: u32, img_h: u32, space: CoordinateSpace) -> String {
        let Some([l, t, r, b]) = self.region_norm else {
            return self.caption.clone();
        };
        match space {
            CoordinateSpace::Normalized1000 => {
                let x0 = (l.clamp(0.0, 1.0) * 1000.0).round() as u32;
                let y0 = (t.clamp(0.0, 1.0) * 1000.0).round() as u32;
                let x1 = (r.clamp(0.0, 1.0) * 1000.0).round() as u32;
                let y1 = (b.clamp(0.0, 1.0) * 1000.0).round() as u32;
                format!(
                    "{} Covers region ({x0}, {y0})..({x1}, {y1}) in the 0..1000 coordinate space. Always return coordinates in the full screenshot's 0..1000 space:",
                    self.caption
                )
            }
            CoordinateSpace::Pixel => {
                let max_x = img_w.saturating_sub(1).max(1) as f32;
                let max_y = img_h.saturating_sub(1).max(1) as f32;
                let x0 = (l.clamp(0.0, 1.0) * max_x).round() as u32;
                let y0 = (t.clamp(0.0, 1.0) * max_y).round() as u32;
                let x1 = (r.clamp(0.0, 1.0) * max_x).round() as u32;
                let y1 = (b.clamp(0.0, 1.0) * max_y).round() as u32;
                format!(
                    "{} Covers region ({x0}, {y0})..({x1}, {y1}) inside the {img_w}x{img_h} full screenshot. Always return coordinates in the {img_w}x{img_h} full screenshot pixel space:",
                    self.caption
                )
            }
        }
    }
}

/// A single completed planning/execution turn passed back to the model for true multi-turn memory.
#[derive(Debug, Clone)]
pub struct TurnRecord {
    pub thought: String,
    pub actions_summary: String,
    pub outcome: String,
    /// Optional compressed data URL of the screenshot from that turn (kept only for recent turns).
    pub image_data_url: Option<String>,
    /// Native tool-call ID for structured `tool_calls`/`function_call` conversation replay.
    pub call_id: Option<String>,
    /// Native tool name invoked in this turn (e.g. `"act"`, `"click"`, `"browser__open_url"`).
    pub tool_name: Option<String>,
    /// Raw JSON arguments passed to `tool_name` for structured history replay.
    pub tool_arguments: Option<String>,
}

/// Observation and user instruction sent to the operator model.
#[derive(Debug, Clone)]
pub struct PlanRequest {
    pub instruction: String,
    pub step_index: u32,
    pub frame: ScreenFrame,
    pub foreground_process: Option<String>,
    pub foreground_title: Option<String>,
    pub foreground_elevated: bool,
    pub is_admin: bool,
    pub high_res: bool,
    pub history: Vec<TurnRecord>,
    /// Concise catalog of registered deterministic local/MCP tools (`server:tool — description`).
    pub available_tools: Vec<String>,
    /// Full parameter schemas of registered local/MCP tools expanded into first-class model tools.
    pub tool_descriptors: Vec<ToolDescriptor>,
    /// Optional 2× zoomed local crop around a missed click or small target.
    pub zoom_crop: Option<ZoomCropAttachment>,
    /// Optional note explaining a red crosshair drawn on `frame` at the previous missed click.
    pub miss_cross_hint: Option<String>,
    /// Scratchpad notes recorded via `take_note` during long multi-step tasks.
    pub working_notes: Vec<String>,
    /// A recent, untrusted observation of the same screen from the live vision session.
    pub live_screen_context: Option<String>,
    /// Persistent user preferences recorded via `remember`.
    pub user_preferences: Vec<String>,
    /// Optional streaming callback invoked as soon as the first pointer `(x, y)` is parsed.
    pub on_aim: Option<AimHook>,
}

/// Structured batch of actions planned by the model.
#[derive(Debug, Clone)]
pub struct PlanResponse {
    pub thought: String,
    pub actions: Vec<AgentAction>,
    pub estimated_cost_usd: f64,
}

/// Incremental event emitted while a vision model streams tool calls.
#[derive(Debug, Clone)]
pub enum PlanStreamEvent {
    /// A complete, validated action parsed mid-stream and ready for immediate verification & execution.
    Action(AgentAction),
    /// The model response finished cleanly with final thought text and estimated cost.
    Completed {
        thought: String,
        estimated_cost_usd: f64,
    },
}

/// Trait implemented by all operator model adapters (OpenAI, Anthropic, DeepSeek, Mock, etc.).
#[async_trait]
pub trait OperatorModel: Send + Sync {
    fn profile(&self) -> &ModelProfile;
    /// Active coordinate convention used when prompting and parsing responses from this model.
    fn coordinate_space(&self) -> CoordinateSpace {
        CoordinateSpace::Pixel
    }
    /// Exact `(width, height)` of the screenshot image this model encodes and receives for `frame`.
    fn sent_image_dimensions(&self, frame: &ScreenFrame, _high_res: bool) -> (u32, u32) {
        (frame.width, frame.height)
    }
    async fn plan(&self, request: &PlanRequest) -> Result<PlanResponse>;
    /// Stream validated actions as soon as individual tool calls or `act.steps` objects complete
    /// on the wire. Defaults to emitting all actions from `plan` once complete.
    async fn plan_stream(
        &self,
        request: &PlanRequest,
        tx: tokio::sync::mpsc::UnboundedSender<PlanStreamEvent>,
    ) -> Result<()> {
        let resp = self.plan(request).await?;
        for action in resp.actions {
            if tx.send(PlanStreamEvent::Action(action)).is_err() {
                return Ok(());
            }
        }
        let _ = tx.send(PlanStreamEvent::Completed {
            thought: resp.thought,
            estimated_cost_usd: resp.estimated_cost_usd,
        });
        Ok(())
    }
    /// Optionally pre-warm TLS/HTTP2 connection to the model endpoint before the first task.
    async fn warm(&self) {}
}

/// Build a concrete [`OperatorModel`] from a configured [`ProviderEntry`] and [`SecretVault`].
pub fn build_operator_model(
    entry: &ProviderEntry,
    vault: &dyn SecretVault,
    jpeg_quality: u8,
) -> Result<Arc<dyn OperatorModel>> {
    build_operator_model_inner(entry, vault, None, jpeg_quality)
}

/// Build an [`OperatorModel`] with shared [`SecretVault`] persistence (enables OAuth token refresh write-back).
pub fn build_operator_model_arc(
    entry: &ProviderEntry,
    vault: Arc<dyn SecretVault>,
    jpeg_quality: u8,
) -> Result<Arc<dyn OperatorModel>> {
    build_operator_model_inner(entry, vault.as_ref(), Some(vault.clone()), jpeg_quality)
}

fn build_operator_model_inner(
    entry: &ProviderEntry,
    vault: &dyn SecretVault,
    vault_arc: Option<Arc<dyn SecretVault>>,
    jpeg_quality: u8,
) -> Result<Arc<dyn OperatorModel>> {
    let protocol = entry.protocol.to_lowercase();
    let provider = match protocol.as_str() {
        "anthropic" => ProviderKind::Anthropic,
        "gemini" | "genai" | "google_genai" => ProviderKind::Gemini,
        "deepseek" => ProviderKind::DeepSeek,
        "ollama" => ProviderKind::LocalOllama,
        "openai" | "openai_chat" | "openai_responses" | "chatgpt_oauth" => ProviderKind::OpenAi,
        _ => ProviderKind::OpenAiCompatible,
    };

    let profile = ModelProfile {
        name: entry.name.clone(),
        provider,
        base_url: entry.base_url.clone(),
        model_id: entry.model_id.clone(),
        tier: SpeedTier::Standard,
    };

    let coord_space = CoordinateSpace::from_config_str(entry.coordinate_space.as_deref());

    if protocol == "chatgpt_oauth" {
        let Some(creds) = load_chatgpt_oauth(vault, &entry.key_name) else {
            bail!(
                "ChatGPT OAuth credentials not found under '{}'. Please sign in with ChatGPT in Control Center or run `swoop login`.",
                entry.key_name
            );
        };
        let mgr = Arc::new(OAuthTokenManager::new(
            entry.key_name.clone(),
            vault_arc,
            creds,
        ));
        return Ok(Arc::new(
            OpenAiOperatorModel::new_oauth(profile, mgr, jpeg_quality)?
                .with_coordinate_space(coord_space),
        ));
    }

    let api_key = resolve_secret(vault, &entry.key_name);
    let is_local = protocol == "ollama"
        || entry.base_url.starts_with("http://127.0.0.1")
        || entry.base_url.starts_with("http://localhost");
    let key = match api_key {
        Some(k) => k,
        None if is_local => "local".to_string(),
        None => {
            bail!(
                "API key '{}' not found in secret vault or environment variables. Set it with `swoop key set {}` or env var.",
                entry.key_name,
                entry.key_name
            );
        }
    };

    match protocol.as_str() {
        "anthropic" => Ok(Arc::new(
            AnthropicOperatorModel::new(profile, key, jpeg_quality)?
                .with_coordinate_space(coord_space),
        )),
        "gemini" | "genai" | "google_genai" => Ok(Arc::new(
            GeminiOperatorModel::new(profile, key, jpeg_quality)?
                .with_coordinate_space(coord_space),
        )),
        "openai_responses" => Ok(Arc::new(
            OpenAiOperatorModel::new(profile, key, OpenAiWireMode::Responses, jpeg_quality)?
                .with_coordinate_space(coord_space),
        )),
        _ => Ok(Arc::new(
            OpenAiOperatorModel::new(profile, key, OpenAiWireMode::ChatCompletions, jpeg_quality)?
                .with_coordinate_space(coord_space),
        )),
    }
}

/// Deterministic offline model used for unit tests, dry-run demos, and CI verification.
pub struct MockOperatorModel {
    profile: ModelProfile,
}

impl Default for MockOperatorModel {
    fn default() -> Self {
        Self {
            profile: ModelProfile {
                name: "mock-operator".into(),
                provider: ProviderKind::OpenAiCompatible,
                base_url: "http://localhost:0/mock".into(),
                model_id: "swoop-mock-v1".into(),
                tier: SpeedTier::Fast,
            },
        }
    }
}

#[async_trait]
impl OperatorModel for MockOperatorModel {
    fn profile(&self) -> &ModelProfile {
        &self.profile
    }

    async fn plan(&self, request: &PlanRequest) -> Result<PlanResponse> {
        Ok(PlanResponse {
            thought: format!(
                "Mock plan for '{}' at step {}",
                request.instruction, request.step_index
            ),
            actions: vec![AgentAction::Finish {
                summary: format!("Dry-run completed for: {}", request.instruction),
            }],
            estimated_cost_usd: 0.0,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use swoop_tools::MouseButton;
    use swoop_vision::{DisplayInfo, FrameFormat, ScreenRect};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    async fn spawn_one_shot_http(response_body: String) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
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
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                response_body.len(),
                response_body
            );
            let _ = socket.write_all(resp.as_bytes()).await;
            let _ = socket.shutdown().await;
        });
        format!("http://{addr}/v1")
    }

    fn sample_request() -> PlanRequest {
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
            instruction: "Click the search box".into(),
            step_index: 0,
            frame: ScreenFrame {
                display,
                width: 1920,
                height: 1080,
                bytes: Vec::new(),
                format: FrameFormat::Jpeg,
            },
            foreground_process: Some("chrome.exe".into()),
            foreground_title: Some("New Tab".into()),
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

    #[tokio::test]
    async fn openai_chat_adapter_parses_tool_calls_offline() {
        let body = serde_json::json!({
            "choices": [{
                "message": {
                    "content": "Clicking search box",
                    "tool_calls": [{
                        "id": "call_1",
                        "type": "function",
                        "function": {
                            "name": "click",
                            "arguments": "{\"x\":0.5,\"y\":0.25,\"button\":\"left\"}"
                        }
                    }]
                }
            }],
            "usage": { "prompt_tokens": 1000, "completion_tokens": 50 }
        })
        .to_string();

        let base_url = spawn_one_shot_http(body).await;
        let model = OpenAiOperatorModel::new(
            ModelProfile {
                name: "test-openai".into(),
                provider: ProviderKind::OpenAi,
                base_url,
                model_id: "gpt-4.1".into(),
                tier: SpeedTier::Fast,
            },
            "sk-test",
            OpenAiWireMode::ChatCompletions,
            80,
        )
        .unwrap();

        let plan = model.plan(&sample_request()).await.unwrap();
        assert_eq!(plan.actions.len(), 1);
        assert!(matches!(
            plan.actions[0],
            AgentAction::Click {
                button: MouseButton::Left,
                double: false,
                ..
            }
        ));
        assert!(plan.estimated_cost_usd > 0.0);
    }

    #[tokio::test]
    async fn anthropic_adapter_parses_tool_use_offline() {
        let body = serde_json::json!({
            "content": [
                { "type": "text", "text": "Typing greeting" },
                {
                    "type": "tool_use",
                    "id": "toolu_1",
                    "name": "type_text",
                    "input": { "text": "Hello Swoop" }
                }
            ],
            "usage": { "input_tokens": 1200, "output_tokens": 40 }
        })
        .to_string();

        let base_url = spawn_one_shot_http(body).await;
        let model = AnthropicOperatorModel::new(
            ModelProfile {
                name: "test-anthropic".into(),
                provider: ProviderKind::Anthropic,
                base_url,
                model_id: "claude-sonnet-4-20250514".into(),
                tier: SpeedTier::Standard,
            },
            "sk-ant-test",
            80,
        )
        .unwrap();

        let plan = model.plan(&sample_request()).await.unwrap();
        assert_eq!(plan.actions.len(), 1);
        assert_eq!(
            plan.actions[0],
            AgentAction::TypeText {
                text: "Hello Swoop".into()
            }
        );
    }

    #[tokio::test]
    async fn openai_chat_adapter_parses_sse_streaming_tool_calls() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let _ = socket.read(&mut buf).await;
            let sse = concat!(
                "data: {\"choices\":[{\"delta\":{\"content\":\"Opening \"}}]}\n\n",
                "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_sse\",\"function\":{\"name\":\"open_app\",\"arguments\":\"{\\\"app_name\\\":\"}}]}}]}\n\n",
                "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"\\\"Notepad\\\"}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\n",
                "data: {\"usage\":{\"prompt_tokens\":500,\"completion_tokens\":20},\"choices\":[]}\n\n",
                "data: [DONE]\n\n"
            );
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                sse.len(),
                sse
            );
            let _ = socket.write_all(resp.as_bytes()).await;
            let _ = socket.shutdown().await;
        });

        let model = OpenAiOperatorModel::new(
            ModelProfile {
                name: "test-sse".into(),
                provider: ProviderKind::OpenAi,
                base_url: format!("http://{addr}/v1"),
                model_id: "gpt-4.1".into(),
                tier: SpeedTier::Fast,
            },
            "sk-test",
            OpenAiWireMode::ChatCompletions,
            80,
        )
        .unwrap();

        let plan = model.plan(&sample_request()).await.unwrap();
        assert_eq!(plan.thought, "Opening ");
        assert_eq!(
            plan.actions,
            vec![AgentAction::OpenApp {
                app_name: "Notepad".into()
            }]
        );
        assert!(plan.estimated_cost_usd > 0.0);
    }

    #[tokio::test]
    async fn openai_responses_adapter_streams_sse_and_fires_early_aim_hook() {
        use std::sync::Mutex;
        let captured_body = Arc::new(Mutex::new(String::new()));
        let captured_for_srv = captured_body.clone();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            for _ in 0..2 {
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
                let raw = String::from_utf8_lossy(&req_bytes).to_string();
                // Reject WebSocket GET upgrade so OpenAiOperatorModel seamlessly falls back to HTTP SSE.
                if raw.starts_with("GET ") {
                    let body = r#"{"error":"websocket unsupported"}"#;
                    let resp = format!(
                        "HTTP/1.1 405 Method Not Allowed\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = socket.write_all(resp.as_bytes()).await;
                    let _ = socket.shutdown().await;
                    continue;
                }
                if let Ok(mut g) = captured_for_srv.lock() {
                    *g = raw;
                }
                let sse = concat!(
                    "event: response.output_item.added\n",
                    "data: {\"type\":\"response.output_item.added\",\"item\":{\"id\":\"fc_1\",\"call_id\":\"call_1\",\"type\":\"function_call\",\"name\":\"click\",\"arguments\":\"\"}}\n\n",
                    "event: response.function_call_arguments.delta\n",
                    "data: {\"type\":\"response.function_call_arguments.delta\",\"item_id\":\"fc_1\",\"delta\":\"{\\\"x\\\":960,\\\"y\\\":540,\"}\n\n",
                    "event: response.function_call_arguments.delta\n",
                    "data: {\"type\":\"response.function_call_arguments.delta\",\"item_id\":\"fc_1\",\"delta\":\"\\\"button\\\":\\\"left\\\"}\"}\n\n",
                    "event: response.function_call_arguments.done\n",
                    "data: {\"type\":\"response.function_call_arguments.done\",\"item_id\":\"fc_1\",\"arguments\":\"{\\\"x\\\":960,\\\"y\\\":540,\\\"button\\\":\\\"left\\\"}\"}\n\n",
                    "event: response.completed\n",
                    "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"output\":[{\"type\":\"function_call\",\"status\":\"completed\",\"call_id\":\"call_1\",\"name\":\"click\",\"arguments\":\"{\\\"x\\\":960,\\\"y\\\":540,\\\"button\\\":\\\"left\\\"}\"}]}}\n\n"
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
        });

        let aimed = Arc::new(Mutex::new(None));
        let aimed_clone = aimed.clone();
        let mut req = sample_request();
        req.on_aim = Some(AimHook(Arc::new(move |pt| {
            if let Ok(mut g) = aimed_clone.lock() {
                *g = Some(pt);
            }
        })));
        req.history.push(TurnRecord {
            thought: "open browser".into(),
            actions_summary: "browser:open_url".into(),
            outcome: "Opened URL".into(),
            image_data_url: None,
            call_id: Some("call_prev".into()),
            tool_name: Some("browser__open_url".into()),
            tool_arguments: Some("{\"url\":\"https://example.com\"}".into()),
        });
        req.tool_descriptors.push(ToolDescriptor {
            server: "browser".into(),
            name: "open_url".into(),
            description: "Open URL".into(),
            input_schema: serde_json::json!({ "type": "object", "properties": { "url": { "type": "string" } } }),
        });

        let model = OpenAiOperatorModel::new(
            ModelProfile {
                name: "test-responses-sse".into(),
                provider: ProviderKind::OpenAi,
                base_url: format!("http://{addr}/v1"),
                model_id: "gpt-4.1".into(),
                tier: SpeedTier::Standard,
            },
            "sk-test",
            OpenAiWireMode::Responses,
            80,
        )
        .unwrap();

        let plan = model.plan(&req).await.unwrap();
        assert_eq!(plan.actions.len(), 1);
        assert!(matches!(plan.actions[0], AgentAction::Click { .. }));
        assert!(
            aimed.lock().unwrap().is_some(),
            "early AimHook should fire mid-SSE-stream"
        );
        let raw_req = captured_body.lock().unwrap().clone();
        assert!(raw_req.contains("\"stream\":true"));
        assert!(raw_req.contains("\"function_call_output\""));
        assert!(raw_req.contains("\"browser__open_url\""));
    }

    #[tokio::test]
    async fn chat_and_anthropic_never_emit_consecutive_user_messages() {
        use std::sync::Mutex;

        async fn capture_request(response_body: String) -> (String, Arc<Mutex<String>>) {
            let captured = Arc::new(Mutex::new(String::new()));
            let captured_srv = captured.clone();
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            tokio::spawn(async move {
                let (mut socket, _) = listener.accept().await.unwrap();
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
                let raw = String::from_utf8_lossy(&req_bytes).to_string();
                if let Some((_, body)) = raw.split_once("\r\n\r\n") {
                    *captured_srv.lock().unwrap() = body.to_string();
                }
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    response_body.len(),
                    response_body
                );
                let _ = socket.write_all(resp.as_bytes()).await;
                let _ = socket.shutdown().await;
            });
            (format!("http://{addr}/v1"), captured)
        }

        let mut req = sample_request();
        req.history.push(TurnRecord {
            thought: "click button".into(),
            actions_summary: "Click".into(),
            outcome: "full screen changed".into(),
            image_data_url: Some("data:image/jpeg;base64,/9j/4AAQ".into()),
            call_id: Some("call_1".into()),
            tool_name: Some("click".into()),
            tool_arguments: Some("{\"x\":960,\"y\":540}".into()),
        });

        // 1. OpenAI Chat Completions
        let chat_resp = serde_json::json!({
            "choices": [{
                "message": {
                    "tool_calls": [{
                        "id": "call_2",
                        "type": "function",
                        "function": { "name": "finish", "arguments": "{\"summary\":\"ok\"}" }
                    }]
                }
            }]
        })
        .to_string();
        let (chat_url, chat_cap) = capture_request(chat_resp).await;
        let chat_model = OpenAiOperatorModel::new(
            ModelProfile {
                name: "chat-roles".into(),
                provider: ProviderKind::OpenAi,
                base_url: chat_url,
                model_id: "gpt-4.1".into(),
                tier: SpeedTier::Standard,
            },
            "sk-test",
            OpenAiWireMode::ChatCompletions,
            80,
        )
        .unwrap();
        let _ = chat_model.plan(&req).await.unwrap();
        let chat_json: serde_json::Value = serde_json::from_str(&chat_cap.lock().unwrap()).unwrap();
        let chat_roles: Vec<&str> = chat_json["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|m| m["role"].as_str())
            .collect();
        assert!(
            !chat_roles
                .windows(2)
                .any(|w| w[0] == "user" && w[1] == "user"),
            "OpenAI Chat must never emit consecutive user messages: {chat_roles:?}"
        );

        // 2. Anthropic Messages
        let ant_resp = serde_json::json!({
            "content": [{ "type": "tool_use", "id": "t2", "name": "finish", "input": { "summary": "ok" } }],
            "stop_reason": "tool_use"
        })
        .to_string();
        let (ant_url, ant_cap) = capture_request(ant_resp).await;
        let ant_model = AnthropicOperatorModel::new(
            ModelProfile {
                name: "ant-roles".into(),
                provider: ProviderKind::Anthropic,
                base_url: ant_url,
                model_id: "claude-sonnet-4-20250514".into(),
                tier: SpeedTier::Standard,
            },
            "sk-ant-test",
            80,
        )
        .unwrap();
        let _ = ant_model.plan(&req).await.unwrap();
        let ant_json: serde_json::Value = serde_json::from_str(&ant_cap.lock().unwrap()).unwrap();
        let ant_roles: Vec<&str> = ant_json["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|m| m["role"].as_str())
            .collect();
        assert!(
            !ant_roles
                .windows(2)
                .any(|w| w[0] == "user" && w[1] == "user"),
            "Anthropic Messages must never emit consecutive user messages: {ant_roles:?}"
        );
    }

    #[tokio::test]
    async fn openai_chat_plan_stream_emits_first_step_before_stream_closes() {
        let release_second = Arc::new(tokio::sync::Notify::new());
        let release_srv = release_second.clone();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let _ = socket.read(&mut buf).await;
            let headers = concat!(
                "HTTP/1.1 200 OK\r\n",
                "Content-Type: text/event-stream\r\n",
                "Transfer-Encoding: chunked\r\n",
                "Connection: close\r\n\r\n"
            );
            let _ = socket.write_all(headers.as_bytes()).await;

            let part1 = "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_s\",\"function\":{\"name\":\"act\",\"arguments\":\"{\\\"steps\\\":[{\\\"action\\\":\\\"click\\\",\\\"x\\\":640,\\\"y\\\":360},\"}}]}}]}\n\n";
            let chunk1 = format!("{:x}\r\n{}\r\n", part1.len(), part1);
            let _ = socket.write_all(chunk1.as_bytes()).await;
            let _ = socket.flush().await;

            // Block until the caller proves it ALREADY received step 0 mid-stream!
            release_srv.notified().await;

            let part2 = concat!(
                "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"{\\\"action\\\":\\\"type_text\\\",\\\"text\\\":\\\"hi\\\"}]}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\n",
                "data: [DONE]\n\n"
            );
            let chunk2 = format!("{:x}\r\n{}\r\n0\r\n\r\n", part2.len(), part2);
            let _ = socket.write_all(chunk2.as_bytes()).await;
            let _ = socket.flush().await;
            let _ = socket.shutdown().await;
        });

        let model = OpenAiOperatorModel::new(
            ModelProfile {
                name: "stream-live".into(),
                provider: ProviderKind::OpenAi,
                base_url: format!("http://{addr}/v1"),
                model_id: "gpt-4.1".into(),
                tier: SpeedTier::Fast,
            },
            "sk-test",
            OpenAiWireMode::ChatCompletions,
            80,
        )
        .unwrap();

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let req = sample_request();
        let handle = tokio::spawn(async move { model.plan_stream(&req, tx).await });

        // Must receive step 0 BEFORE we notify `release_second` (proving zero stream buffering)!
        let first = tokio::time::timeout(std::time::Duration::from_secs(2), rx.recv())
            .await
            .expect("step 0 should arrive mid-stream")
            .expect("channel open");
        assert!(matches!(
            first,
            PlanStreamEvent::Action(AgentAction::Click { .. })
        ));

        // Now release step 1 and verify no duplicate step 0 is emitted at stream end.
        release_second.notify_one();

        let second = rx.recv().await.unwrap();
        assert!(matches!(
            second,
            PlanStreamEvent::Action(AgentAction::TypeText { ref text }) if text == "hi"
        ));
        let done = rx.recv().await.unwrap();
        assert!(matches!(done, PlanStreamEvent::Completed { .. }));
        assert!(rx.recv().await.is_none());
        handle.await.unwrap().unwrap();
    }
}
