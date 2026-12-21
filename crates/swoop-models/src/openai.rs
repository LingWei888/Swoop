//! OpenAI Chat Completions & Responses API operator model adapter with true multi-turn
//! conversation memory, exact screenshot pixel dimensions, fast 720p-class default vision
//! budgeting (upgrading to full resolution on `look_closer`), and batch `act(steps)` parsing.

use crate::schema::{
    OPERATOR_SYSTEM_PROMPT, openai_chat_tools, openai_responses_tools, parse_tool_call_with_size,
};
use crate::{ModelProfile, OperatorModel, PlanRequest, PlanResponse, ProviderKind, SpeedTier};
use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use reqwest::Client;
use serde_json::{Value, json};
use std::time::Duration;
use swoop_tools::AgentAction;
use swoop_vision::ImageBudget;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpenAiWireMode {
    ChatCompletions,
    Responses,
}

/// Real HTTP vision-model adapter for OpenAI and OpenAI-compatible providers.
pub struct OpenAiOperatorModel {
    profile: ModelProfile,
    api_key: String,
    wire_mode: OpenAiWireMode,
    jpeg_quality: u8,
    client: Client,
}

impl OpenAiOperatorModel {
    pub fn new(
        profile: ModelProfile,
        api_key: impl Into<String>,
        wire_mode: OpenAiWireMode,
        jpeg_quality: u8,
    ) -> Result<Self> {
        let client = Client::builder()
            .timeout(Duration::from_secs(75))
            .connect_timeout(Duration::from_secs(15))
            .pool_idle_timeout(Duration::from_secs(12))
            .tcp_keepalive(Duration::from_secs(20))
            .build()
            .context("build HTTP client for OpenAI adapter")?;
        Ok(Self {
            profile,
            api_key: api_key.into(),
            wire_mode,
            jpeg_quality,
            client,
        })
    }

    fn image_budget(&self, high_res: bool) -> ImageBudget {
        if !high_res {
            // Compact 1280px (~720p) cuts payload & LLM vision latency by 2-3x while keeping UI crisp.
            return ImageBudget::Economy;
        }
        if self.profile.tier == SpeedTier::Economy {
            return ImageBudget::Economy;
        }
        match self.profile.provider {
            ProviderKind::DeepSeek => ImageBudget::DeepSeek,
            _ => ImageBudget::OpenAi,
        }
    }

    fn endpoint(&self, suffix: &str) -> String {
        let base = self.profile.base_url.trim_end_matches('/');
        if base.ends_with(suffix) {
            base.to_string()
        } else {
            format!("{base}{suffix}")
        }
    }

    async fn plan_chat_completions(&self, request: &PlanRequest) -> Result<PlanResponse> {
        let (mime, b64, img_w, img_h) = request
            .frame
            .to_model_image_sized(self.image_budget(request.high_res), self.jpeg_quality)?;
        let user_prompt = format_user_context(request, img_w, img_h);

        // Build real multi-turn conversation history so the model remembers prior thoughts,
        // actions, outcomes, and sees the last 2 screenshots for true before/after comparison.
        let mut messages = vec![json!({ "role": "system", "content": OPERATOR_SYSTEM_PROMPT })];
        let hist_len = request.history.len();
        for (idx, turn) in request.history.iter().enumerate() {
            let mut assistant_text = String::new();
            if !turn.thought.trim().is_empty() {
                assistant_text.push_str(turn.thought.trim());
                assistant_text.push('\n');
            }
            assistant_text.push_str(&format!("[Executed]: {}", turn.actions_summary));
            messages.push(json!({ "role": "assistant", "content": assistant_text }));

            // Keep only the single most recent historical screenshot to prevent oversized relay payloads.
            let keep_img = idx + 1 >= hist_len;
            let mut obs_parts = vec![json!({
                "type": "text",
                "text": format!("Outcome of previous turn: {}", turn.outcome)
            })];
            if keep_img && let Some(data_url) = &turn.image_data_url {
                obs_parts.push(json!({
                    "type": "image_url",
                    "image_url": { "url": data_url, "detail": "low" }
                }));
            }
            messages.push(json!({ "role": "user", "content": obs_parts }));
        }

        let mut content = vec![json!({ "type": "text", "text": user_prompt })];
        if !b64.is_empty() {
            let detail = if request.high_res { "high" } else { "auto" };
            content.push(json!({
                "type": "image_url",
                "image_url": {
                    "url": format!("data:{mime};base64,{b64}"),
                    "detail": detail
                }
            }));
        }
        messages.push(json!({ "role": "user", "content": content }));

        let body = json!({
            "model": self.profile.model_id,
            "messages": messages,
            "tools": openai_chat_tools(),
            "tool_choice": "auto",
            "temperature": 0.1
        });

        let url = self.endpoint("/chat/completions");
        let payload = self.post_json_with_retry(&url, &body).await?;

        let message = payload
            .pointer("/choices/0/message")
            .context("OpenAI response missing choices[0].message")?;
        let thought = message
            .get("content")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();

        let mut actions = Vec::new();
        if let Some(calls) = message.get("tool_calls").and_then(Value::as_array) {
            for call in calls {
                let name = call
                    .pointer("/function/name")
                    .and_then(Value::as_str)
                    .context("tool call missing function.name")?;
                let raw_args = call
                    .pointer("/function/arguments")
                    .and_then(Value::as_str)
                    .unwrap_or("{}");
                let args: Value = serde_json::from_str(raw_args)
                    .with_context(|| format!("invalid JSON args for tool '{name}': {raw_args}"))?;
                actions.extend(parse_tool_call_with_size(name, &args, img_w, img_h)?);
            }
        }

        if actions.is_empty() {
            actions.push(AgentAction::Finish {
                summary: if thought.is_empty() {
                    "Model returned no further actions".into()
                } else {
                    thought.clone()
                },
            });
        }

        Ok(PlanResponse {
            thought,
            actions,
            estimated_cost_usd: estimate_openai_cost(&payload),
        })
    }

    async fn plan_responses(&self, request: &PlanRequest) -> Result<PlanResponse> {
        let (mime, b64, img_w, img_h) = request
            .frame
            .to_model_image_sized(self.image_budget(request.high_res), self.jpeg_quality)?;
        let user_prompt = format_user_context(request, img_w, img_h);

        let mut input = Vec::new();
        let hist_len = request.history.len();
        for (idx, turn) in request.history.iter().enumerate() {
            input.push(json!({
                "role": "assistant",
                "content": [{
                    "type": "output_text",
                    "text": format!("{} [Executed: {}]", turn.thought.trim(), turn.actions_summary)
                }]
            }));
            let mut obs = vec![json!({
                "type": "input_text",
                "text": format!("Outcome of previous turn: {}", turn.outcome)
            })];
            if idx + 1 >= hist_len
                && let Some(data_url) = &turn.image_data_url
            {
                obs.push(json!({ "type": "input_image", "image_url": data_url }));
            }
            input.push(json!({ "role": "user", "content": obs }));
        }

        let mut user_content = vec![json!({ "type": "input_text", "text": user_prompt })];
        if !b64.is_empty() {
            user_content.push(json!({
                "type": "input_image",
                "image_url": format!("data:{mime};base64,{b64}")
            }));
        }
        input.push(json!({ "role": "user", "content": user_content }));

        let body = json!({
            "model": self.profile.model_id,
            "instructions": OPERATOR_SYSTEM_PROMPT,
            "store": false,
            "input": input,
            "tools": openai_responses_tools()
        });

        let url = self.endpoint("/responses");
        let payload = self.post_json_with_retry(&url, &body).await?;

        let mut thought_parts = Vec::new();
        let mut actions = Vec::new();

        if let Some(items) = payload.get("output").and_then(Value::as_array) {
            for item in items {
                match item.get("type").and_then(Value::as_str) {
                    Some("function_call") => {
                        let name = item
                            .get("name")
                            .and_then(Value::as_str)
                            .context("function_call missing name")?;
                        let raw_args = item
                            .get("arguments")
                            .and_then(Value::as_str)
                            .unwrap_or("{}");
                        let args: Value = serde_json::from_str(raw_args)?;
                        actions.extend(parse_tool_call_with_size(name, &args, img_w, img_h)?);
                    }
                    Some("message") => {
                        if let Some(parts) = item.get("content").and_then(Value::as_array) {
                            for p in parts {
                                if let Some(t) = p.get("text").and_then(Value::as_str) {
                                    thought_parts.push(t.to_string());
                                }
                            }
                        }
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

        Ok(PlanResponse {
            thought,
            actions,
            estimated_cost_usd: estimate_openai_cost(&payload),
        })
    }

    async fn post_json_with_retry(&self, url: &str, body: &Value) -> Result<Value> {
        let mut last_err: Option<anyhow::Error> = None;
        for attempt in 0..3u32 {
            if attempt > 0 {
                let backoff = Duration::from_millis(600 * u64::from(attempt));
                tracing::warn!(attempt, url = %url, "retrying OpenAI API request after transient failure");
                tokio::time::sleep(backoff).await;
            }
            let resp = match self
                .client
                .post(url)
                .bearer_auth(&self.api_key)
                .json(body)
                .send()
                .await
            {
                Ok(r) => r,
                Err(err) => {
                    let retryable = err.is_connect() || err.is_timeout() || err.is_request();
                    let wrapped = anyhow::Error::new(err).context(format!("POST {url}"));
                    if retryable && attempt < 2 {
                        last_err = Some(wrapped);
                        continue;
                    }
                    return Err(wrapped);
                }
            };
            let status = resp.status();
            let raw = match resp.text().await {
                Ok(t) => t,
                Err(err) => {
                    let wrapped = anyhow::Error::new(err).context(format!("read response {url}"));
                    if attempt < 2 {
                        last_err = Some(wrapped);
                        continue;
                    }
                    return Err(wrapped);
                }
            };
            if (status.is_server_error() || status.as_u16() == 429) && attempt < 2 {
                let preview: String = raw.chars().take(200).collect();
                last_err = Some(anyhow::anyhow!("HTTP {status} from {url}: {preview}"));
                continue;
            }
            if !status.is_success() {
                let preview: String = raw.chars().take(300).collect();
                bail!("OpenAI API error ({status}): {preview}");
            }
            let parsed: Value =
                serde_json::from_str(&raw).with_context(|| format!("decode JSON from {url}"))?;
            return Ok(parsed);
        }
        Err(last_err.unwrap_or_else(|| anyhow::anyhow!("POST {url} failed after retries")))
    }
}

#[async_trait]
impl OperatorModel for OpenAiOperatorModel {
    fn profile(&self) -> &ModelProfile {
        &self.profile
    }

    async fn plan(&self, request: &PlanRequest) -> Result<PlanResponse> {
        match self.wire_mode {
            OpenAiWireMode::ChatCompletions => self.plan_chat_completions(request).await,
            OpenAiWireMode::Responses => self.plan_responses(request).await,
        }
    }
}

pub(crate) fn format_user_context(request: &PlanRequest, img_w: u32, img_h: u32) -> String {
    let proc_name = request.foreground_process.as_deref().unwrap_or("unknown");
    let title = request.foreground_title.as_deref().unwrap_or("untitled");
    let mut out = format!(
        "User instruction: {}\nStep: {}\nScreenshot pixel size (use these exact coordinates): {}x{} (display scale {:.0}%)\nForeground window: [{}] {}",
        request.instruction,
        request.step_index,
        img_w,
        img_h,
        request.frame.display.scale_factor * 100.0,
        proc_name,
        title
    );
    if request.foreground_elevated && !request.is_admin {
        out.push_str("\nWARNING: The foreground window is running as Administrator while Swoop is standard privilege; Windows UIPI will block clicks/typing into this window.");
    }
    out
}

fn estimate_openai_cost(payload: &Value) -> f64 {
    let input_tokens = payload
        .pointer("/usage/prompt_tokens")
        .or_else(|| payload.pointer("/usage/input_tokens"))
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let output_tokens = payload
        .pointer("/usage/completion_tokens")
        .or_else(|| payload.pointer("/usage/output_tokens"))
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    (input_tokens * 2.5e-6) + (output_tokens * 10.0e-6)
}
