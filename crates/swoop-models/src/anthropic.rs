//! Anthropic Messages API vision operator model adapter.

use crate::openai::format_user_context;
use crate::schema::{OPERATOR_SYSTEM_PROMPT, anthropic_tools, parse_tool_call_with_size};
use crate::{ModelProfile, OperatorModel, PlanRequest, PlanResponse, SpeedTier};
use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use reqwest::Client;
use serde_json::{Value, json};
use std::time::Duration;
use swoop_tools::AgentAction;
use swoop_vision::ImageBudget;

/// Real HTTP vision-model adapter for Anthropic Messages API (`/v1/messages`).
pub struct AnthropicOperatorModel {
    profile: ModelProfile,
    api_key: String,
    jpeg_quality: u8,
    client: Client,
}

impl AnthropicOperatorModel {
    pub fn new(
        profile: ModelProfile,
        api_key: impl Into<String>,
        jpeg_quality: u8,
    ) -> Result<Self> {
        let client = Client::builder()
            .timeout(Duration::from_secs(60))
            .build()
            .context("build HTTP client for Anthropic adapter")?;
        Ok(Self {
            profile,
            api_key: api_key.into(),
            jpeg_quality,
            client,
        })
    }

    fn endpoint(&self) -> String {
        let base = self.profile.base_url.trim_end_matches('/');
        if base.ends_with("/messages") {
            base.to_string()
        } else if base.ends_with("/v1") {
            format!("{base}/messages")
        } else {
            format!("{base}/v1/messages")
        }
    }
}

#[async_trait]
impl OperatorModel for AnthropicOperatorModel {
    fn profile(&self) -> &ModelProfile {
        &self.profile
    }

    async fn plan(&self, request: &PlanRequest) -> Result<PlanResponse> {
        let budget = if !request.high_res || self.profile.tier == SpeedTier::Economy {
            ImageBudget::Economy
        } else {
            ImageBudget::Anthropic
        };
        let (mime, b64, img_w, img_h) = request
            .frame
            .to_model_image_sized(budget, self.jpeg_quality)?;
        let user_prompt = format_user_context(request, img_w, img_h);

        let mut messages = Vec::new();
        for turn in &request.history {
            messages.push(json!({
                "role": "assistant",
                "content": format!("{} [Executed: {}]", turn.thought.trim(), turn.actions_summary)
            }));
            messages.push(json!({
                "role": "user",
                "content": format!("Outcome of previous turn: {}", turn.outcome)
            }));
        }

        let mut content = Vec::new();
        if !b64.is_empty() {
            content.push(json!({
                "type": "image",
                "source": {
                    "type": "base64",
                    "media_type": mime,
                    "data": b64
                }
            }));
        }
        content.push(json!({ "type": "text", "text": user_prompt }));
        messages.push(json!({ "role": "user", "content": content }));

        let body = json!({
            "model": self.profile.model_id,
            "max_tokens": 1024,
            "system": OPERATOR_SYSTEM_PROMPT,
            "messages": messages,
            "tools": anthropic_tools()
        });

        let url = self.endpoint();
        let resp = self
            .client
            .post(&url)
            .header("x-api-key", &self.api_key)
            .header("anthropic-version", "2023-06-01")
            .json(&body)
            .send()
            .await
            .with_context(|| format!("POST {url}"))?;

        let status = resp.status();
        let payload: Value = resp
            .json()
            .await
            .context("decode Anthropic JSON response")?;
        if !status.is_success() {
            bail!("Anthropic messages API error ({status}): {payload}");
        }

        let mut thought_parts = Vec::new();
        let mut actions = Vec::new();
        if let Some(blocks) = payload.get("content").and_then(Value::as_array) {
            for block in blocks {
                match block.get("type").and_then(Value::as_str) {
                    Some("text") => {
                        if let Some(t) = block.get("text").and_then(Value::as_str) {
                            thought_parts.push(t.to_string());
                        }
                    }
                    Some("tool_use") => {
                        let name = block
                            .get("name")
                            .and_then(Value::as_str)
                            .context("tool_use missing name")?;
                        let input = block.get("input").cloned().unwrap_or_else(|| json!({}));
                        actions.extend(parse_tool_call_with_size(name, &input, img_w, img_h)?);
                    }
                    _ => {}
                }
            }
        }

        let thought = thought_parts.join("\n");
        if actions.is_empty() {
            actions.push(AgentAction::Finish {
                summary: if thought.is_empty() {
                    "Model returned no further actions".into()
                } else {
                    thought.clone()
                },
            });
        }

        let in_tok = payload
            .pointer("/usage/input_tokens")
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        let out_tok = payload
            .pointer("/usage/output_tokens")
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        let estimated_cost_usd = (in_tok * 3.0e-6) + (out_tok * 15.0e-6);

        Ok(PlanResponse {
            thought,
            actions,
            estimated_cost_usd,
        })
    }
}
