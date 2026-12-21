//! Unified model provider abstractions, OpenAI/Anthropic vision adapters, and offline mock model.

pub mod anthropic;
pub mod openai;
pub mod probe;
pub mod router;
pub mod schema;

pub use anthropic::AnthropicOperatorModel;
pub use openai::{OpenAiOperatorModel, OpenAiWireMode};
pub use probe::{ProbeReport, probe_provider};
pub use router::{FailoverOperatorModel, ProviderHealth};

use anyhow::{Result, bail};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use swoop_storage::{ProviderEntry, SecretVault, resolve_secret};
use swoop_tools::AgentAction;
use swoop_vision::ScreenFrame;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderKind {
    OpenAi,
    Anthropic,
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

/// A single completed planning/execution turn passed back to the model for true multi-turn memory.
#[derive(Debug, Clone)]
pub struct TurnRecord {
    pub thought: String,
    pub actions_summary: String,
    pub outcome: String,
    /// Optional compressed data URL of the screenshot from that turn (kept only for recent turns).
    pub image_data_url: Option<String>,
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
}

/// Structured batch of actions planned by the model.
#[derive(Debug, Clone)]
pub struct PlanResponse {
    pub thought: String,
    pub actions: Vec<AgentAction>,
    pub estimated_cost_usd: f64,
}

/// Trait implemented by all operator model adapters (OpenAI, Anthropic, DeepSeek, Mock, etc.).
#[async_trait]
pub trait OperatorModel: Send + Sync {
    fn profile(&self) -> &ModelProfile;
    async fn plan(&self, request: &PlanRequest) -> Result<PlanResponse>;
}

/// Build a concrete [`OperatorModel`] from a configured [`ProviderEntry`] and [`SecretVault`].
pub fn build_operator_model(
    entry: &ProviderEntry,
    vault: &dyn SecretVault,
    jpeg_quality: u8,
) -> Result<Arc<dyn OperatorModel>> {
    let api_key = resolve_secret(vault, &entry.key_name);
    let is_local = entry.protocol.eq_ignore_ascii_case("ollama")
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

    let protocol = entry.protocol.to_lowercase();
    let provider = match protocol.as_str() {
        "anthropic" => ProviderKind::Anthropic,
        "deepseek" => ProviderKind::DeepSeek,
        "ollama" => ProviderKind::LocalOllama,
        "openai" | "openai_chat" | "openai_responses" => ProviderKind::OpenAi,
        _ => ProviderKind::OpenAiCompatible,
    };

    let profile = ModelProfile {
        name: entry.name.clone(),
        provider,
        base_url: entry.base_url.clone(),
        model_id: entry.model_id.clone(),
        tier: SpeedTier::Standard,
    };

    match protocol.as_str() {
        "anthropic" => Ok(Arc::new(AnthropicOperatorModel::new(
            profile,
            key,
            jpeg_quality,
        )?)),
        "openai_responses" => Ok(Arc::new(OpenAiOperatorModel::new(
            profile,
            key,
            OpenAiWireMode::Responses,
            jpeg_quality,
        )?)),
        _ => Ok(Arc::new(OpenAiOperatorModel::new(
            profile,
            key,
            OpenAiWireMode::ChatCompletions,
            jpeg_quality,
        )?)),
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
}
