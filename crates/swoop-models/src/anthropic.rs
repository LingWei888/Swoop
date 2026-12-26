//! Anthropic Messages API vision operator model adapter.

use crate::openai::format_user_context_with_space;
use crate::schema::{
    CoordinateSpace, anthropic_tools_for, extract_early_aim_point_with_space,
    operator_system_prompt, parse_tool_call_with_space,
};
use crate::{AimHook, ModelProfile, OperatorModel, PlanRequest, PlanResponse, SpeedTier};
use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use reqwest::Client;
use serde_json::{Value, json};
use std::time::Duration;
use swoop_vision::ImageBudget;

/// Real HTTP vision-model adapter for Anthropic Messages API (`/v1/messages`).
pub struct AnthropicOperatorModel {
    profile: ModelProfile,
    api_key: String,
    jpeg_quality: u8,
    coordinate_space: CoordinateSpace,
    client: Client,
}

impl AnthropicOperatorModel {
    pub fn with_coordinate_space(mut self, coordinate_space: CoordinateSpace) -> Self {
        self.coordinate_space = coordinate_space;
        self
    }
    pub fn new(
        profile: ModelProfile,
        api_key: impl Into<String>,
        jpeg_quality: u8,
    ) -> Result<Self> {
        let client = Client::builder()
            .timeout(Duration::from_secs(75))
            .connect_timeout(Duration::from_secs(15))
            .pool_idle_timeout(Duration::from_secs(12))
            .tcp_keepalive(Duration::from_secs(20))
            .build()
            .context("build HTTP client for Anthropic adapter")?;
        Ok(Self {
            profile,
            api_key: api_key.into(),
            jpeg_quality,
            coordinate_space: CoordinateSpace::Pixel,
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

    fn coordinate_space(&self) -> CoordinateSpace {
        self.coordinate_space
    }

    fn sent_image_dimensions(
        &self,
        frame: &swoop_vision::ScreenFrame,
        high_res: bool,
    ) -> (u32, u32) {
        if frame.format == swoop_vision::FrameFormat::RawBgra && !frame.bytes.is_empty() {
            let budget = if self.profile.tier == SpeedTier::Economy && !high_res {
                ImageBudget::Economy
            } else {
                ImageBudget::Anthropic
            };
            budget.fit_dimensions(frame.width, frame.height)
        } else {
            (frame.width, frame.height)
        }
    }

    async fn plan(&self, request: &PlanRequest) -> Result<PlanResponse> {
        let budget = if self.profile.tier == SpeedTier::Economy && !request.high_res {
            ImageBudget::Economy
        } else {
            ImageBudget::Anthropic
        };
        let (mime, b64, img_w, img_h) = request
            .frame
            .to_model_image_sized(budget, self.jpeg_quality)?;
        let user_prompt =
            format_user_context_with_space(request, img_w, img_h, self.coordinate_space);
        let sys_prompt =
            operator_system_prompt(self.coordinate_space, !request.tool_descriptors.is_empty());

        // Emit native `tool_use` + `tool_result` history whenever structured call metadata exists.
        let mut messages = Vec::new();
        for turn in &request.history {
            if let (Some(call_id), Some(tool_name), Some(tool_args)) =
                (&turn.call_id, &turn.tool_name, &turn.tool_arguments)
            {
                let input_val: Value =
                    serde_json::from_str(tool_args).unwrap_or_else(|_| json!({}));
                let mut asst_blocks = Vec::new();
                if !turn.thought.trim().is_empty() {
                    asst_blocks.push(json!({ "type": "text", "text": turn.thought.trim() }));
                }
                asst_blocks.push(json!({
                    "type": "tool_use",
                    "id": call_id,
                    "name": tool_name,
                    "input": input_val
                }));
                messages.push(json!({ "role": "assistant", "content": asst_blocks }));
                messages.push(json!({
                    "role": "user",
                    "content": [{
                        "type": "tool_result",
                        "tool_use_id": call_id,
                        "content": turn.outcome
                    }]
                }));
            } else {
                messages.push(json!({
                    "role": "assistant",
                    "content": [{
                        "type": "text",
                        "text": format!("{} [Executed: {}]", turn.thought.trim(), turn.actions_summary)
                    }]
                }));
                messages.push(json!({
                    "role": "user",
                    "content": [{
                        "type": "text",
                        "text": format!("Outcome of previous turn: {}", turn.outcome)
                    }]
                }));
            }
        }

        let mut content = Vec::new();
        if let Some(zoom) = &request.zoom_crop
            && let Some((meta, data)) = zoom.data_url.split_once(',')
        {
            let media_type = meta
                .strip_prefix("data:")
                .and_then(|s| s.strip_suffix(";base64"))
                .unwrap_or("image/jpeg");
            content.push(json!({
                "type": "text",
                "text": zoom.format_caption(img_w, img_h, self.coordinate_space)
            }));
            content.push(json!({
                "type": "image",
                "source": {
                    "type": "base64",
                    "media_type": media_type,
                    "data": data
                }
            }));
        }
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
        // Anthropic Messages API strictly requires alternating user/assistant turns.
        // Merge the new screenshot & prompt directly into the trailing tool_result user turn.
        if messages
            .last()
            .and_then(|m| m.get("role"))
            .and_then(Value::as_str)
            == Some("user")
            && let Some(arr) = messages
                .last_mut()
                .and_then(|m| m.get_mut("content"))
                .and_then(Value::as_array_mut)
        {
            arr.extend(content);
        } else {
            messages.push(json!({ "role": "user", "content": content }));
        }

        let body = json!({
            "model": self.profile.model_id,
            "max_tokens": 1024,
            "system": sys_prompt,
            "messages": messages,
            "tools": anthropic_tools_for(&request.tool_descriptors, self.coordinate_space),
            "tool_choice": { "type": "any" },
            "stream": true
        });

        let url = self.endpoint();
        let resp = self
            .client
            .post(&url)
            .header("x-api-key", &self.api_key)
            .header("anthropic-version", "2023-06-01")
            .header(
                reqwest::header::ACCEPT,
                "text/event-stream, application/json",
            )
            .json(&body)
            .send()
            .await
            .with_context(|| format!("POST {url}"))?;

        let status = resp.status();
        let content_type = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_ascii_lowercase();
        if !status.is_success() {
            let err_text = resp.text().await.unwrap_or_default();
            bail!("Anthropic messages API error ({status}): {err_text}");
        }

        let payload: Value = if content_type.contains("text/event-stream") {
            consume_anthropic_sse(
                resp,
                img_w,
                img_h,
                self.coordinate_space,
                request.on_aim.clone(),
            )
            .await?
        } else {
            let raw = resp.text().await.context("read Anthropic response")?;
            if raw.trim_start().starts_with("event:") || raw.trim_start().starts_with("data:") {
                parse_anthropic_sse_buffer(
                    &raw,
                    img_w,
                    img_h,
                    self.coordinate_space,
                    request.on_aim.as_ref(),
                )?
            } else {
                serde_json::from_str(&raw).context("decode Anthropic JSON response")?
            }
        };

        if let Some(reason) = payload.get("stop_reason").and_then(Value::as_str)
            && !matches!(reason, "tool_use" | "end_turn")
        {
            bail!("Incomplete messages response ({reason})");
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
                        actions.extend(parse_tool_call_with_space(
                            name,
                            &input,
                            img_w,
                            img_h,
                            self.coordinate_space,
                        )?);
                    }
                    _ => {}
                }
            }
        }

        let thought = thought_parts.join("\n");
        if actions.is_empty() {
            bail!("模型未返回有效工具调用，无法确认任务结果。请检查模型的工具调用能力。");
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

async fn consume_anthropic_sse(
    mut resp: reqwest::Response,
    img_w: u32,
    img_h: u32,
    space: CoordinateSpace,
    on_aim: Option<AimHook>,
) -> Result<Value> {
    let mut pending = String::new();
    let mut acc = AnthropicSseAccumulator::new(img_w, img_h, space, on_aim);
    while let Some(chunk) = resp.chunk().await.context("read Anthropic SSE chunk")? {
        let piece = String::from_utf8_lossy(&chunk);
        pending.push_str(&piece);
        while let Some(nl) = pending.find('\n') {
            let line = pending[..nl].trim().to_string();
            pending.drain(..=nl);
            acc.feed_line(&line)?;
        }
    }
    if !pending.trim().is_empty() {
        let _ = acc.feed_line(pending.trim());
    }
    Ok(acc.into_payload())
}

fn parse_anthropic_sse_buffer(
    raw: &str,
    img_w: u32,
    img_h: u32,
    space: CoordinateSpace,
    on_aim: Option<&AimHook>,
) -> Result<Value> {
    let mut acc = AnthropicSseAccumulator::new(img_w, img_h, space, on_aim.cloned());
    for line in raw.lines() {
        acc.feed_line(line.trim())?;
    }
    Ok(acc.into_payload())
}

struct AnthropicBlock {
    kind: String,
    id: String,
    name: String,
    text: String,
    input_json: String,
    input_obj: Option<Value>,
}

struct AnthropicSseAccumulator {
    blocks: Vec<AnthropicBlock>,
    stop_reason: Option<String>,
    input_tokens: u64,
    output_tokens: u64,
    img_w: u32,
    img_h: u32,
    space: CoordinateSpace,
    on_aim: Option<AimHook>,
    aim_fired: bool,
}

impl AnthropicSseAccumulator {
    fn new(img_w: u32, img_h: u32, space: CoordinateSpace, on_aim: Option<AimHook>) -> Self {
        Self {
            blocks: Vec::new(),
            stop_reason: None,
            input_tokens: 0,
            output_tokens: 0,
            img_w,
            img_h,
            space,
            on_aim,
            aim_fired: false,
        }
    }

    fn maybe_fire_aim(&mut self, idx: usize) {
        if self.aim_fired || self.on_aim.is_none() {
            return;
        }
        if let Some(slot) = self.blocks.get(idx)
            && slot.kind == "tool_use"
            && let Some(pt) = extract_early_aim_point_with_space(
                &slot.name,
                &slot.input_json,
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
    fn feed_line(&mut self, line: &str) -> Result<()> {
        let Some(data) = line.strip_prefix("data:") else {
            return Ok(());
        };
        let data = data.trim();
        if data.is_empty() || data == "[DONE]" {
            return Ok(());
        }
        let ev: Value = serde_json::from_str(data).with_context(|| {
            format!(
                "decode Anthropic SSE event: {}",
                &data[..data.len().min(120)]
            )
        })?;
        match ev.get("type").and_then(Value::as_str) {
            Some("message_start") => {
                if let Some(in_tok) = ev
                    .pointer("/message/usage/input_tokens")
                    .and_then(Value::as_u64)
                {
                    self.input_tokens = in_tok;
                }
            }
            Some("content_block_start") => {
                let idx = ev
                    .get("index")
                    .and_then(Value::as_u64)
                    .map(|v| v as usize)
                    .unwrap_or(self.blocks.len());
                while self.blocks.len() <= idx {
                    self.blocks.push(AnthropicBlock {
                        kind: String::new(),
                        id: String::new(),
                        name: String::new(),
                        text: String::new(),
                        input_json: String::new(),
                        input_obj: None,
                    });
                }
                if let Some(cb) = ev.get("content_block") {
                    let slot = &mut self.blocks[idx];
                    slot.kind = cb
                        .get("type")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    slot.id = cb
                        .get("id")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    slot.name = cb
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    if let Some(t) = cb.get("text").and_then(Value::as_str) {
                        slot.text.push_str(t);
                    }
                    if let Some(inp) = cb.get("input")
                        && inp.is_object()
                        && !inp.as_object().is_some_and(|m| m.is_empty())
                    {
                        slot.input_obj = Some(inp.clone());
                    }
                }
            }
            Some("content_block_delta") => {
                let idx = ev
                    .get("index")
                    .and_then(Value::as_u64)
                    .map(|v| v as usize)
                    .unwrap_or_else(|| self.blocks.len().saturating_sub(1));
                if let Some(slot) = self.blocks.get_mut(idx)
                    && let Some(delta) = ev.get("delta")
                {
                    if let Some(t) = delta.get("text").and_then(Value::as_str) {
                        slot.text.push_str(t);
                    }
                    if let Some(pj) = delta.get("partial_json").and_then(Value::as_str) {
                        slot.input_json.push_str(pj);
                    }
                    self.maybe_fire_aim(idx);
                }
            }
            Some("message_delta") => {
                if let Some(sr) = ev.pointer("/delta/stop_reason").and_then(Value::as_str) {
                    self.stop_reason = Some(sr.to_string());
                }
                if let Some(out_tok) = ev.pointer("/usage/output_tokens").and_then(Value::as_u64) {
                    self.output_tokens = out_tok;
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn into_payload(self) -> Value {
        let mut content = Vec::new();
        for b in self.blocks {
            match b.kind.as_str() {
                "text" => content.push(json!({ "type": "text", "text": b.text })),
                "tool_use" => {
                    let input = if !b.input_json.trim().is_empty() {
                        serde_json::from_str(&b.input_json).unwrap_or_else(|_| json!({}))
                    } else {
                        b.input_obj.unwrap_or_else(|| json!({}))
                    };
                    content.push(json!({
                        "type": "tool_use",
                        "id": b.id,
                        "name": b.name,
                        "input": input
                    }));
                }
                _ => {}
            }
        }
        json!({
            "content": content,
            "stop_reason": self.stop_reason.unwrap_or_else(|| "tool_use".to_string()),
            "usage": {
                "input_tokens": self.input_tokens,
                "output_tokens": self.output_tokens
            }
        })
    }
}
