//! Google GenAI (Gemini) REST API vision operator model adapter (`/v1beta/models/{model}:generateContent`).

use crate::openai::format_user_context_with_space;
use crate::schema::{
    CoordinateSpace, gemini_tools_for, operator_system_prompt, parse_tool_call_with_space,
};
use crate::{ModelProfile, OperatorModel, PlanRequest, PlanResponse, SpeedTier};
use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use reqwest::Client;
use serde_json::{Value, json};
use std::time::Duration;
use swoop_vision::ImageBudget;

/// Real HTTP vision-model adapter for Google GenAI (`generateContent`) API.
pub struct GeminiOperatorModel {
    profile: ModelProfile,
    api_key: String,
    jpeg_quality: u8,
    coordinate_space: CoordinateSpace,
    client: Client,
}

impl GeminiOperatorModel {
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
            .pool_idle_timeout(Duration::from_secs(20))
            .tcp_keepalive(Duration::from_secs(20))
            .build()
            .context("build HTTP client for Gemini GenAI adapter")?;
        Ok(Self {
            profile,
            api_key: api_key.into(),
            jpeg_quality,
            coordinate_space: CoordinateSpace::Pixel,
            client,
        })
    }

    fn endpoint(&self) -> String {
        let base = self.profile.base_url.trim().trim_end_matches('/');
        if base.ends_with(":generateContent") || base.ends_with(":streamGenerateContent") {
            return base.to_string();
        }
        let clean_base = base.strip_suffix("/openai").unwrap_or(base);
        let model = self
            .profile
            .model_id
            .trim()
            .strip_prefix("models/")
            .unwrap_or(self.profile.model_id.trim());
        if clean_base.contains("/models/") {
            format!("{clean_base}:generateContent")
        } else if clean_base.ends_with("/v1beta") || clean_base.ends_with("/v1") {
            format!("{clean_base}/models/{model}:generateContent")
        } else {
            format!("{clean_base}/v1beta/models/{model}:generateContent")
        }
    }
}

#[async_trait]
impl OperatorModel for GeminiOperatorModel {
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
                ImageBudget::OpenAi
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
            ImageBudget::OpenAi
        };
        let (mime, b64, img_w, img_h) = request
            .frame
            .to_model_image_sized(budget, self.jpeg_quality)?;
        let user_prompt =
            format_user_context_with_space(request, img_w, img_h, self.coordinate_space);
        let sys_prompt =
            operator_system_prompt(self.coordinate_space, !request.tool_descriptors.is_empty());

        let mut contents: Vec<Value> = Vec::new();
        for turn in &request.history {
            if let (Some(tool_name), Some(tool_args)) = (&turn.tool_name, &turn.tool_arguments) {
                let args_val: Value = serde_json::from_str(tool_args).unwrap_or_else(|_| json!({}));
                let mut model_parts = Vec::new();
                if !turn.thought.trim().is_empty() {
                    model_parts.push(json!({ "text": turn.thought.trim() }));
                }
                model_parts.push(json!({
                    "functionCall": {
                        "name": tool_name,
                        "args": args_val
                    }
                }));
                contents.push(json!({ "role": "model", "parts": model_parts }));
                contents.push(json!({
                    "role": "user",
                    "parts": [{
                        "functionResponse": {
                            "name": tool_name,
                            "response": { "result": turn.outcome }
                        }
                    }]
                }));
            } else {
                contents.push(json!({
                    "role": "model",
                    "parts": [{ "text": format!("{} [Executed: {}]", turn.thought.trim(), turn.actions_summary) }]
                }));
                contents.push(json!({
                    "role": "user",
                    "parts": [{ "text": format!("Outcome of previous turn: {}", turn.outcome) }]
                }));
            }
        }

        let mut user_parts = Vec::new();
        if let Some(zoom) = &request.zoom_crop
            && let Some((meta, data)) = zoom.data_url.split_once(',')
        {
            let media_type = meta
                .strip_prefix("data:")
                .and_then(|s| s.strip_suffix(";base64"))
                .unwrap_or("image/jpeg");
            user_parts.push(json!({
                "text": zoom.format_caption(img_w, img_h, self.coordinate_space)
            }));
            user_parts.push(json!({
                "inlineData": {
                    "mimeType": media_type,
                    "data": data
                }
            }));
        }
        if !b64.is_empty() {
            user_parts.push(json!({
                "inlineData": {
                    "mimeType": mime,
                    "data": b64
                }
            }));
        }
        user_parts.push(json!({ "text": user_prompt }));

        if contents
            .last()
            .and_then(|c| c.get("role"))
            .and_then(Value::as_str)
            == Some("user")
            && let Some(arr) = contents
                .last_mut()
                .and_then(|c| c.get_mut("parts"))
                .and_then(Value::as_array_mut)
        {
            arr.extend(user_parts);
        } else {
            contents.push(json!({ "role": "user", "parts": user_parts }));
        }

        let body = json!({
            "systemInstruction": {
                "parts": [{ "text": sys_prompt }]
            },
            "contents": contents,
            "tools": [{
                "functionDeclarations": gemini_tools_for(&request.tool_descriptors, self.coordinate_space)
            }],
            "toolConfig": {
                "functionCallingConfig": {
                    "mode": "ANY"
                }
            }
        });

        let url = self.endpoint();
        let mut req = self.client.post(&url).json(&body);
        if self.api_key.starts_with("ya29.") {
            req = req.bearer_auth(&self.api_key);
        } else {
            req = req.header("x-goog-api-key", &self.api_key);
        }
        let resp = req.send().await.with_context(|| format!("POST {url}"))?;
        let status = resp.status();
        if !status.is_success() {
            let err_text = resp.text().await.unwrap_or_default();
            bail!("Gemini GenAI API error ({status}): {err_text}");
        }

        let payload: Value = resp.json().await.context("decode Gemini GenAI JSON")?;
        let mut thought_parts = Vec::new();
        let mut actions = Vec::new();

        if let Some(parts) = payload
            .pointer("/candidates/0/content/parts")
            .and_then(Value::as_array)
        {
            for part in parts {
                if let Some(text) = part.get("text").and_then(Value::as_str) {
                    thought_parts.push(text.to_string());
                }
                if let Some(fc) = part.get("functionCall") {
                    let name = fc
                        .get("name")
                        .and_then(Value::as_str)
                        .context("Gemini functionCall missing name")?;
                    let args = fc.get("args").cloned().unwrap_or_else(|| json!({}));
                    actions.extend(parse_tool_call_with_space(
                        name,
                        &args,
                        img_w,
                        img_h,
                        self.coordinate_space,
                    )?);
                }
            }
        }

        if actions.is_empty() {
            bail!("Gemini 模型未返回有效工具调用，无法确认任务结果。请检查模型的工具调用能力。");
        }

        let in_tok = payload
            .pointer("/usageMetadata/promptTokenCount")
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        let out_tok = payload
            .pointer("/usageMetadata/candidatesTokenCount")
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        let estimated_cost_usd = (in_tok * 0.3e-6) + (out_tok * 2.5e-6);

        Ok(PlanResponse {
            thought: thought_parts.join("\n"),
            actions,
            estimated_cost_usd,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ProviderKind;
    use swoop_tools::{AgentAction, MouseButton};
    use swoop_vision::{DisplayInfo, FrameFormat, ScreenFrame, ScreenRect};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn gemini_adapter_parses_function_call_offline() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut req_bytes = Vec::new();
            let mut buf = [0u8; 4096];
            let mut expected_total: Option<usize> = None;
            loop {
                let n = sock.read(&mut buf).await.unwrap_or(0);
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
            let body = serde_json::json!({
                "candidates": [{
                    "content": {
                        "role": "model",
                        "parts": [
                            { "text": "Click target" },
                            {
                                "functionCall": {
                                    "name": "act",
                                    "args": {
                                        "steps": [{ "action": "click", "x": 640, "y": 360 }]
                                    }
                                }
                            }
                        ]
                    }
                }],
                "usageMetadata": { "promptTokenCount": 120, "candidatesTokenCount": 24 }
            })
            .to_string();
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = sock.write_all(resp.as_bytes()).await;
        });

        let model = GeminiOperatorModel::new(
            ModelProfile {
                name: "gemini".into(),
                provider: ProviderKind::Gemini,
                base_url: format!("http://{addr}/v1beta"),
                model_id: "gemini-2.5-flash".into(),
                tier: SpeedTier::Fast,
            },
            "AIzaFakeTestKey1234567890",
            75,
        )
        .unwrap();

        let req = PlanRequest {
            instruction: "Click center".into(),
            step_index: 0,
            frame: ScreenFrame {
                display: DisplayInfo {
                    id: "d".into(),
                    name: "d".into(),
                    bounds: ScreenRect {
                        x: 0,
                        y: 0,
                        width: 1280,
                        height: 720,
                    },
                    scale_factor: 1.0,
                    is_primary: true,
                },
                width: 1280,
                height: 720,
                bytes: vec![1, 2, 3],
                format: FrameFormat::Jpeg,
            },
            foreground_process: None,
            foreground_title: None,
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
        };

        let resp = model.plan(&req).await.unwrap();
        assert_eq!(resp.thought, "Click target");
        assert!(matches!(
            resp.actions.as_slice(),
            [AgentAction::Click {
                button: MouseButton::Left,
                double: false,
                ..
            }]
        ));
    }
}
