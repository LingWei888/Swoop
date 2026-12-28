//! Automatic API protocol probing (`swoop probe`) for custom endpoints and relays.
//!
//! Verifies real multimodal vision localization + tool calling with ordered red/blue targets,
//! calibrates coordinate convention (`Pixel` vs `Normalized1000`), probes lossless large-image
//! resolution tiers (`1280` / `1568` / `1920`), and detects WebSocket / SSE streaming support
//! while maintaining zero false positives on plain-text, empty, or incomplete responses.

use crate::{
    AnthropicOperatorModel, CoordinateSpace, GeminiOperatorModel, ModelProfile,
    OpenAiOperatorModel, OpenAiWireMode, OperatorModel, PlanRequest, PlanResponse, ProviderKind,
    SpeedTier,
};
use anyhow::{Result, bail};
use image::RgbImage;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::time::{Duration, Instant};
use swoop_tools::{AgentAction, MouseButton};
use swoop_vision::{DisplayInfo, FrameFormat, ScreenFrame, ScreenRect};
use uuid::Uuid;

fn default_max_reliable_long_edge() -> u32 {
    LONG_EDGE_1280
}

/// Diagnostic result produced by probing a custom model endpoint.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProbeReport {
    pub base_url: String,
    pub model_id: String,
    pub detected_protocol: String,
    /// Calibrated coordinate convention (`"pixel"` or `"norm_1000"`).
    pub detected_coordinate_space: String,
    /// Recommended structured coordinate space (`Pixel` or `Normalized1000`).
    #[serde(default)]
    pub coordinate_space: CoordinateSpace,
    pub supports_vision: bool,
    pub supports_tools: bool,
    /// Whether the endpoint supports persistent Responses API WebSocket transport.
    #[serde(default)]
    pub supports_ws: bool,
    /// Whether the endpoint supports HTTP Server-Sent Events (`text/event-stream`).
    #[serde(default)]
    pub supports_sse: bool,
    /// Highest verified lossless image long-edge tier (`1280`, `1568`, or `1920`).
    #[serde(default = "default_max_reliable_long_edge")]
    pub max_reliable_long_edge: u32,
    pub latency_ms: u64,
    pub sample_actions: usize,
}

const LONG_EDGE_1280: u32 = 1280;
const LONG_EDGE_1568: u32 = 1568;
const LONG_EDGE_1920: u32 = 1920;

const WIDTH: u32 = LONG_EDGE_1280;
const HEIGHT: u32 = 720;
const HALF: u32 = 40;

struct Challenge {
    frame: ScreenFrame,
    centers: [(u32, u32); 2],
    half: u32,
}

impl Challenge {
    fn new() -> Result<Self> {
        Self::with_dimensions(WIDTH, HEIGHT, HALF)
    }

    fn with_dimensions(width: u32, height: u32, half: u32) -> Result<Self> {
        let seed = Uuid::new_v4();
        let r = seed.as_bytes();
        // Use a 4x3 grid and place the RED square in the rightmost column (col=3)
        // so Pixel coordinates (>1000) and Normalized1000 coordinates (~850) can never alias,
        // and silently downscaled high-res images miss their expected hit boxes.
        let cell_w = width / 4;
        let cell_h = height / 3;
        let margin_x = half + 16;
        let margin_y = half + 16;
        let jitter_x = cell_w.saturating_sub(2 * margin_x).max(1);
        let jitter_y = cell_h.saturating_sub(2 * margin_y).max(1);

        let first_row = u32::from(r[0] % 3);
        let first = first_row * 4 + 3;
        let second_raw = u32::from(r[1] % 11);
        let second = if second_raw >= first {
            second_raw + 1
        } else {
            second_raw
        };
        let mut img = RgbImage::from_pixel(width, height, image::Rgb([245, 245, 245]));
        let mut centers = [(0, 0); 2];
        for (i, (slot, rgb)) in [(first, [230, 30, 30]), (second, [30, 65, 230])]
            .into_iter()
            .enumerate()
        {
            let col = slot % 4;
            let row = slot / 4;
            let x = col * cell_w + margin_x + (u32::from(r[i + 2]) % jitter_x);
            let y = row * cell_h + margin_y + (u32::from(r[i + 4]) % jitter_y);
            centers[i] = (x, y);
            for py in y.saturating_sub(half)..(y + half).min(height) {
                for px in x.saturating_sub(half)..(x + half).min(width) {
                    img.put_pixel(px, py, image::Rgb(rgb));
                }
            }
        }
        let mut png = std::io::Cursor::new(Vec::new());
        img.write_to(&mut png, image::ImageFormat::Png)?;
        let frame = ScreenFrame {
            display: DisplayInfo {
                id: "probe".into(),
                name: "Virtual test image".into(),
                bounds: ScreenRect {
                    x: 0,
                    y: 0,
                    width,
                    height,
                },
                scale_factor: 1.0,
                is_primary: true,
            },
            width,
            height,
            bytes: png.into_inner(),
            format: FrameFormat::Png,
        };
        Ok(Self {
            frame,
            centers,
            half,
        })
    }

    fn passed(&self, actions: &[AgentAction]) -> bool {
        actions.len() == 2
            && actions.iter().zip(self.centers).all(|(action, (x, y))| {
                let AgentAction::Click {
                    point,
                    button: MouseButton::Left,
                    double: false,
                } = action
                else {
                    return false;
                };
                let p = self.frame.display.to_physical(*point);
                if p.x < 0 || p.y < 0 {
                    return false;
                }
                (x.saturating_sub(self.half)..x + self.half).contains(&(p.x as u32))
                    && (y.saturating_sub(self.half)..y + self.half).contains(&(p.y as u32))
            })
    }
}

fn build_probe_request(frame: ScreenFrame, space: CoordinateSpace) -> PlanRequest {
    let instruction = match space {
        CoordinateSpace::Pixel => format!(
            "This is a synthetic image test. In ONE act call return exactly two single left clicks, at the center of the RED square first and the BLUE square second. Use exact pixel coordinates of the {}x{} image. No other actions. These clicks will not be executed.",
            frame.width, frame.height
        ),
        CoordinateSpace::Normalized1000 => {
            "This is a synthetic image test. In ONE act call return exactly two single left clicks, at the center of the RED square first and the BLUE square second. Use 0..1000 normalized coordinates (top-left 0,0 to bottom-right 1000,1000). No other actions. These clicks will not be executed.".to_string()
        }
    };
    PlanRequest {
        instruction,
        step_index: 0,
        frame,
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
    }
}

enum ProbeAdapter {
    OpenAi(OpenAiOperatorModel),
    Anthropic(AnthropicOperatorModel),
    Gemini(GeminiOperatorModel),
}

impl ProbeAdapter {
    async fn plan(&self, request: &PlanRequest) -> Result<PlanResponse> {
        match self {
            Self::OpenAi(m) => m.plan(request).await,
            Self::Anthropic(m) => m.plan(request).await,
            Self::Gemini(m) => m.plan(request).await,
        }
    }

    fn last_response_was_sse(&self) -> Option<bool> {
        match self {
            Self::OpenAi(m) => Some(m.last_response_was_sse()),
            Self::Anthropic(_) | Self::Gemini(_) => None,
        }
    }

    fn last_response_used_ws(&self) -> bool {
        match self {
            Self::OpenAi(m) => m.last_response_used_ws(),
            Self::Anthropic(_) | Self::Gemini(_) => false,
        }
    }
}

fn build_probe_adapter(
    proto: &str,
    base_url: &str,
    api_key: &str,
    model_id: &str,
    space: CoordinateSpace,
) -> Result<ProbeAdapter> {
    match proto {
        "openai_chat" => Ok(ProbeAdapter::OpenAi(
            OpenAiOperatorModel::new(
                ModelProfile {
                    name: "probe".into(),
                    provider: ProviderKind::OpenAiCompatible,
                    base_url: base_url.to_string(),
                    model_id: model_id.to_string(),
                    tier: SpeedTier::Standard,
                },
                api_key,
                OpenAiWireMode::ChatCompletions,
                75,
            )?
            .with_coordinate_space(space),
        )),
        "openai_responses" => Ok(ProbeAdapter::OpenAi(
            OpenAiOperatorModel::new(
                ModelProfile {
                    name: "probe".into(),
                    provider: ProviderKind::OpenAi,
                    base_url: base_url.to_string(),
                    model_id: model_id.to_string(),
                    tier: SpeedTier::Standard,
                },
                api_key,
                OpenAiWireMode::Responses,
                75,
            )?
            .with_coordinate_space(space),
        )),
        "anthropic" => Ok(ProbeAdapter::Anthropic(
            AnthropicOperatorModel::new(
                ModelProfile {
                    name: "probe".into(),
                    provider: ProviderKind::Anthropic,
                    base_url: base_url.to_string(),
                    model_id: model_id.to_string(),
                    tier: SpeedTier::Standard,
                },
                api_key,
                75,
            )?
            .with_coordinate_space(space),
        )),
        "gemini" | "genai" | "google_genai" => Ok(ProbeAdapter::Gemini(
            GeminiOperatorModel::new(
                ModelProfile {
                    name: "probe".into(),
                    provider: ProviderKind::Gemini,
                    base_url: base_url.to_string(),
                    model_id: model_id.to_string(),
                    tier: SpeedTier::Standard,
                },
                api_key,
                75,
            )?
            .with_coordinate_space(space),
        )),
        other => bail!("unsupported probe protocol '{other}'"),
    }
}

/// Probe the highest lossless image long-edge tier (`1920`, `1568`, or baseline `1280`)
/// using the already-calibrated protocol and coordinate space.
async fn probe_max_reliable_long_edge(adapter: &ProbeAdapter, space: CoordinateSpace) -> u32 {
    // Try 1920x1080 first: models supporting full 1920px complete in 1 extra probe call.
    if let Ok(challenge_1920) = Challenge::with_dimensions(LONG_EDGE_1920, 1080, 32) {
        let req_1920 = build_probe_request(challenge_1920.frame.clone(), space);
        if let Ok(resp) = adapter.plan(&req_1920).await
            && challenge_1920.passed(&resp.actions)
        {
            return LONG_EDGE_1920;
        }
    }

    // Fall back to testing the 1568x882 tier before settling on verified baseline 1280.
    if let Ok(challenge_1568) = Challenge::with_dimensions(LONG_EDGE_1568, 882, 36) {
        let req_1568 = build_probe_request(challenge_1568.frame.clone(), space);
        if let Ok(resp) = adapter.plan(&req_1568).await
            && challenge_1568.passed(&resp.actions)
        {
            return LONG_EDGE_1568;
        }
    }

    LONG_EDGE_1280
}

/// Lightweight best-effort check for HTTP SSE (`text/event-stream`) support when the main probe
/// did not directly observe an HTTP SSE response (e.g. Responses succeeded over WebSocket or
/// Anthropic/Gemini adapter).
async fn probe_http_sse_support(
    proto: &str,
    base_url: &str,
    api_key: &str,
    model_id: &str,
) -> bool {
    let Ok(client) = Client::builder()
        .timeout(Duration::from_secs(4))
        .connect_timeout(Duration::from_secs(2))
        .build()
    else {
        return false;
    };
    let trimmed = base_url.trim().trim_end_matches('/');

    let req_builder = match proto {
        "openai_responses" => {
            let url = if trimmed.ends_with("/responses") {
                trimmed.to_string()
            } else {
                format!("{trimmed}/responses")
            };
            client
                .post(url)
                .bearer_auth(api_key)
                .header(reqwest::header::ACCEPT, "text/event-stream")
                .json(&json!({
                    "model": model_id,
                    "input": "ping",
                    "max_output_tokens": 16,
                    "store": false,
                    "stream": true
                }))
        }
        "anthropic" => {
            let url = if trimmed.ends_with("/messages") {
                trimmed.to_string()
            } else if trimmed.ends_with("/v1") {
                format!("{trimmed}/messages")
            } else {
                format!("{trimmed}/v1/messages")
            };
            client
                .post(url)
                .header("x-api-key", api_key)
                .header("anthropic-version", "2023-06-01")
                .header(reqwest::header::ACCEPT, "text/event-stream")
                .json(&json!({
                    "model": model_id,
                    "max_tokens": 16,
                    "messages": [{ "role": "user", "content": "ping" }],
                    "stream": true
                }))
        }
        "gemini" => {
            let clean_base = trimmed.strip_suffix("/openai").unwrap_or(trimmed);
            let model = model_id
                .trim()
                .strip_prefix("models/")
                .unwrap_or(model_id.trim());
            let base_endpoint = if clean_base.contains("/models/") {
                format!("{clean_base}:streamGenerateContent?alt=sse")
            } else if clean_base.ends_with("/v1beta") || clean_base.ends_with("/v1") {
                format!("{clean_base}/models/{model}:streamGenerateContent?alt=sse")
            } else {
                format!("{clean_base}/v1beta/models/{model}:streamGenerateContent?alt=sse")
            };
            client
                .post(base_endpoint)
                .header("x-goog-api-key", api_key)
                .header(reqwest::header::ACCEPT, "text/event-stream")
                .json(&json!({
                    "contents": [{ "role": "user", "parts": [{ "text": "ping" }] }],
                    "generationConfig": { "maxOutputTokens": 16 }
                }))
        }
        _ => return false,
    };

    let Ok(resp) = req_builder.send().await else {
        return false;
    };
    if !resp.status().is_success() {
        return false;
    }
    resp.headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|ct| ct.to_ascii_lowercase().contains("text/event-stream"))
}

struct ProbeTarget<'a> {
    proto: &'a str,
    base_url: &'a str,
    api_key: &'a str,
    model_id: &'a str,
}

async fn finalize_probe_report(
    target: ProbeTarget<'_>,
    space: CoordinateSpace,
    adapter: &ProbeAdapter,
    latency_ms: u64,
    sample_actions: usize,
) -> ProbeReport {
    let supports_ws = target.proto == "openai_responses" && adapter.last_response_used_ws();
    let supports_sse = match adapter.last_response_was_sse() {
        Some(true) => true,
        Some(false) if !supports_ws => false,
        _ => {
            probe_http_sse_support(
                target.proto,
                target.base_url,
                target.api_key,
                target.model_id,
            )
            .await
        }
    };
    let max_reliable_long_edge = probe_max_reliable_long_edge(adapter, space).await;

    ProbeReport {
        base_url: target.base_url.to_string(),
        model_id: target.model_id.to_string(),
        detected_protocol: target.proto.to_string(),
        detected_coordinate_space: space.as_str().to_string(),
        coordinate_space: space,
        supports_vision: true,
        supports_tools: true,
        supports_ws,
        supports_sse,
        max_reliable_long_edge,
        latency_ms,
        sample_actions,
    }
}

/// Probe auto-detection for the CLI. Coordinates come only from the generated picture.
/// Never forward any response from this path to a platform or tool executor.
pub async fn probe_provider(base_url: &str, api_key: &str, model_id: &str) -> Result<ProbeReport> {
    probe_protocol(base_url, api_key, model_id, "auto").await
}

/// Test the same wire protocol that the desktop will actually use, calibrate whether the
/// model reports exact screenshot pixels (`Pixel`) or 0..1000 coordinates (`Normalized1000`),
/// detect WebSocket / SSE streaming support, and determine the reliable lossless image upper bound.
pub async fn probe_protocol(
    base_url: &str,
    api_key: &str,
    model_id: &str,
    protocol: &str,
) -> Result<ProbeReport> {
    let challenge = Challenge::new()?;
    let pixel_request = build_probe_request(challenge.frame.clone(), CoordinateSpace::Pixel);
    let norm_request =
        build_probe_request(challenge.frame.clone(), CoordinateSpace::Normalized1000);
    let selected = match protocol.to_ascii_lowercase().as_str() {
        "auto" => None,
        "anthropic" => Some("anthropic"),
        "gemini" | "genai" | "google_genai" => Some("gemini"),
        "openai_responses" | "chatgpt_oauth" => Some("openai_responses"),
        _ => Some("openai_chat"),
    };
    let protocols = ["openai_chat", "openai_responses", "anthropic", "gemini"];

    let mut errors = Vec::new();
    for proto in protocols {
        if selected.is_some_and(|name| name != proto) {
            continue;
        }
        let pixel_adapter =
            build_probe_adapter(proto, base_url, api_key, model_id, CoordinateSpace::Pixel)?;
        let start = Instant::now();
        let should_try_norm = match pixel_adapter.plan(&pixel_request).await {
            Ok(resp) if challenge.passed(&resp.actions) => {
                let latency_ms = start.elapsed().as_millis() as u64;
                return Ok(finalize_probe_report(
                    ProbeTarget {
                        proto,
                        base_url,
                        api_key,
                        model_id,
                    },
                    CoordinateSpace::Pixel,
                    &pixel_adapter,
                    latency_ms,
                    resp.actions.len(),
                )
                .await);
            }
            Ok(_) => {
                // Model responded with valid tool calls on this protocol, but missed in pixel mode.
                // Re-probe under 0..1000 normalized coordinate mode before failing.
                true
            }
            Err(err) => {
                let msg = err.to_string();
                let coord_err = msg.contains("coordinates") || msg.contains("outside");
                if !coord_err {
                    errors.push(format!("{proto}: {msg}"));
                }
                coord_err
            }
        };

        if should_try_norm {
            let norm_adapter = build_probe_adapter(
                proto,
                base_url,
                api_key,
                model_id,
                CoordinateSpace::Normalized1000,
            )?;
            let start_norm = Instant::now();
            match norm_adapter.plan(&norm_request).await {
                Ok(resp) if challenge.passed(&resp.actions) => {
                    let latency_ms = start_norm.elapsed().as_millis() as u64;
                    return Ok(finalize_probe_report(
                        ProbeTarget {
                            proto,
                            base_url,
                            api_key,
                            model_id,
                        },
                        CoordinateSpace::Normalized1000,
                        &norm_adapter,
                        latency_ms,
                        resp.actions.len(),
                    )
                    .await);
                }
                Ok(_) => errors.push(format!(
                    "{proto}: 收到工具调用，但在 pixel 与 0..1000 坐标系下均未按顺序命中红、蓝目标，无法验证视觉定位。"
                )),
                Err(err) => errors.push(format!("{proto} (norm_1000): {err}")),
            }
        }
    }

    bail!(
        "No compatible vision+tool protocol responded at '{}':\n  - {}",
        base_url,
        errors.join("\n  - ")
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine as _;
    use futures_util::{SinkExt, StreamExt};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio_tungstenite::tungstenite::{Message, Utf8Bytes};

    async fn read_http(sock: &mut tokio::net::TcpStream) -> String {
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
        String::from_utf8_lossy(&req_bytes).to_string()
    }

    fn locate_red_blue_centers(png_bytes: &[u8]) -> (u32, u32, [(u32, u32); 2]) {
        let image = image::load_from_memory(png_bytes).unwrap().to_rgb8();
        let (iw, ih) = image.dimensions();
        let mut centers = [(0u32, 0u32); 2];
        for (idx, channel) in [0usize, 2usize].into_iter().enumerate() {
            let mut sum_x = 0u64;
            let mut sum_y = 0u64;
            let mut count = 0u64;
            for (x, y, p) in image.enumerate_pixels() {
                if p[channel] > 200 && p[1] < 100 {
                    sum_x += u64::from(x);
                    sum_y += u64::from(y);
                    count += 1;
                }
            }
            assert!(
                count > 0,
                "expected target square in synthetic challenge image"
            );
            centers[idx] = ((sum_x / count) as u32, (sum_y / count) as u32);
        }
        (iw, ih, centers)
    }

    #[tokio::test]
    async fn auto_probe_detects_anthropic_when_openai_endpoints_404() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let req = read_http(&mut sock).await;
                if req.starts_with("POST /v1/messages") {
                    let body: serde_json::Value =
                        serde_json::from_str(req.split_once("\r\n\r\n").unwrap().1).unwrap();
                    let Some(b64) = body["messages"][0]["content"][0]["source"]["data"].as_str()
                    else {
                        // Lightweight SSE capability probe (text-only ping) -> return SSE!
                        let sse = "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n";
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            sse.len(),
                            sse
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                        continue;
                    };
                    let data = base64::engine::general_purpose::STANDARD
                        .decode(b64)
                        .unwrap();
                    let (iw, _ih, centers) = locate_red_blue_centers(&data);
                    // Simulate Anthropic 1568px lossless cap: reject >1568px images.
                    if iw > LONG_EDGE_1568 {
                        let err = r#"{"error":"image exceeds 1568px limit"}"#;
                        let resp = format!(
                            "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            err.len(),
                            err
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                        continue;
                    }
                    let steps: Vec<_> = centers
                        .into_iter()
                        .map(|(cx, cy)| serde_json::json!({"action":"click","x":cx,"y":cy}))
                        .collect();
                    let body = serde_json::json!({
                        "content":[{"type":"tool_use","name":"act","id":"t1","input":{"steps":steps}}],
                        "stop_reason":"tool_use"
                    })
                    .to_string();
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                } else {
                    let body = r#"{"error":"not found"}"#;
                    let resp = format!(
                        "HTTP/1.1 404 Not Found\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                }
            }
        });

        let report = probe_provider(&format!("http://{addr}/v1"), "sk-test", "claude-test")
            .await
            .unwrap();
        assert_eq!(report.detected_protocol, "anthropic");
        assert_eq!(report.detected_coordinate_space, "pixel");
        assert_eq!(report.coordinate_space, CoordinateSpace::Pixel);
        assert!(report.supports_vision);
        assert!(report.supports_tools);
        assert!(!report.supports_ws);
        assert!(report.supports_sse);
        assert_eq!(report.max_reliable_long_edge, 1568);
    }

    #[tokio::test]
    async fn probe_calibrates_normalized_1000_coordinate_space() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let req = read_http(&mut sock).await;
                let body: serde_json::Value =
                    serde_json::from_str(req.split_once("\r\n\r\n").unwrap().1).unwrap();
                let data_url = body["messages"][1]["content"][1]["image_url"]["url"]
                    .as_str()
                    .unwrap();
                let b64 = data_url.split_once(',').unwrap().1;
                let data = base64::engine::general_purpose::STANDARD
                    .decode(b64)
                    .unwrap();
                let (iw, ih, centers) = locate_red_blue_centers(&data);
                // Simulate a model that ALWAYS emits 0..1000 normalized coordinates at up to 1920px.
                let steps: Vec<_> = centers
                    .into_iter()
                    .map(|(cx, cy)| {
                        let nx = (cx as f32 / iw as f32 * 1000.0).round() as u32;
                        let ny = (cy as f32 / ih as f32 * 1000.0).round() as u32;
                        serde_json::json!({"action":"click","x":nx,"y":ny})
                    })
                    .collect();
                let resp_body = serde_json::json!({
                    "choices": [{
                        "message": {
                            "tool_calls": [{
                                "id": "call_norm",
                                "type": "function",
                                "function": {
                                    "name": "act",
                                    "arguments": serde_json::json!({"steps": steps}).to_string()
                                }
                            }]
                        },
                        "finish_reason": "tool_calls"
                    }]
                })
                .to_string();
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    resp_body.len(),
                    resp_body
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });

        let report = probe_protocol(
            &format!("http://{addr}/v1"),
            "sk-test",
            "norm-model",
            "openai_chat",
        )
        .await
        .unwrap();
        assert_eq!(report.detected_protocol, "openai_chat");
        assert_eq!(report.detected_coordinate_space, "norm_1000");
        assert_eq!(report.coordinate_space, CoordinateSpace::Normalized1000);
        assert!(report.supports_vision);
        assert!(report.supports_tools);
        assert!(!report.supports_ws);
        assert!(!report.supports_sse);
        assert_eq!(report.max_reliable_long_edge, 1920);
    }

    #[tokio::test]
    async fn probe_distinguishes_max_reliable_long_edge_1280_1568_and_1920() {
        async fn spawn_capped_chat_server(max_edge: u32) -> String {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            tokio::spawn(async move {
                loop {
                    let Ok((mut sock, _)) = listener.accept().await else {
                        break;
                    };
                    let req = read_http(&mut sock).await;
                    let body: serde_json::Value =
                        serde_json::from_str(req.split_once("\r\n\r\n").unwrap().1).unwrap();
                    let data_url = body["messages"][1]["content"][1]["image_url"]["url"]
                        .as_str()
                        .unwrap();
                    let b64 = data_url.split_once(',').unwrap().1;
                    let data = base64::engine::general_purpose::STANDARD
                        .decode(b64)
                        .unwrap();
                    let (iw, ih, centers) = locate_red_blue_centers(&data);
                    // When image exceeds `max_edge`, simulate silent downscaling by returning
                    // coordinates scaled down into `max_edge` pixel space (causes target miss!).
                    let scale = if iw.max(ih) > max_edge {
                        max_edge as f32 / iw.max(ih) as f32
                    } else {
                        1.0
                    };
                    let steps: Vec<_> = centers
                        .into_iter()
                        .map(|(cx, cy)| {
                            serde_json::json!({
                                "action": "click",
                                "x": (cx as f32 * scale).round() as u32,
                                "y": (cy as f32 * scale).round() as u32
                            })
                        })
                        .collect();
                    let sse = format!(
                        "data: {}\n\ndata: [DONE]\n\n",
                        serde_json::json!({
                            "choices": [{
                                "delta": {
                                    "tool_calls": [{
                                        "index": 0,
                                        "id": "call_cap",
                                        "function": {
                                            "name": "act",
                                            "arguments": serde_json::json!({"steps": steps}).to_string()
                                        }
                                    }]
                                },
                                "finish_reason": "tool_calls"
                            }]
                        })
                    );
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        sse.len(),
                        sse
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                }
            });
            format!("http://{addr}/v1")
        }

        for expected in [1280u32, 1568u32, 1920u32] {
            let url = spawn_capped_chat_server(expected).await;
            let report = probe_protocol(&url, "sk-test", "cap-model", "openai_chat")
                .await
                .unwrap();
            assert_eq!(report.max_reliable_long_edge, expected);
            assert!(report.supports_sse);
            assert!(!report.supports_ws);
            assert_eq!(report.coordinate_space, CoordinateSpace::Pixel);
        }
    }

    #[tokio::test]
    async fn probe_detects_responses_ws_and_sse_capabilities() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        tokio::spawn(async move {
            loop {
                let Ok((sock, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let mut peek = [0u8; 256];
                    let n = sock.peek(&mut peek).await.unwrap_or(0);
                    let head = String::from_utf8_lossy(&peek[..n]);
                    if head.starts_with("GET ") {
                        let mut ws = tokio_tungstenite::accept_async(sock).await.unwrap();
                        while let Some(Ok(Message::Text(text))) = ws.next().await {
                            let req: serde_json::Value = serde_json::from_str(&text).unwrap();
                            let data_url =
                                req["input"][0]["content"][1]["image_url"].as_str().unwrap();
                            let b64 = data_url.split_once(',').unwrap().1;
                            let data = base64::engine::general_purpose::STANDARD
                                .decode(b64)
                                .unwrap();
                            let (_iw, _ih, centers) = locate_red_blue_centers(&data);
                            let steps: Vec<_> = centers
                                .into_iter()
                                .map(|(cx, cy)| serde_json::json!({"action":"click","x":cx,"y":cy}))
                                .collect();
                            let done = serde_json::json!({
                                "type": "response.completed",
                                "response": {
                                    "id": "resp_probe_ws",
                                    "status": "completed",
                                    "output": [{
                                        "type": "function_call",
                                        "status": "completed",
                                        "call_id": "call_ws",
                                        "name": "act",
                                        "arguments": serde_json::json!({"steps": steps}).to_string()
                                    }]
                                }
                            });
                            let _ = ws
                                .send(Message::Text(Utf8Bytes::from(done.to_string())))
                                .await;
                        }
                    } else {
                        let mut sock = sock;
                        let _ = read_http(&mut sock).await;
                        let sse = "event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"output\":[]}}\n\n";
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            sse.len(),
                            sse
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                    }
                });
            }
        });

        let report = probe_protocol(
            &format!("http://{addr}/v1"),
            "sk-ws",
            "gpt-5",
            "openai_responses",
        )
        .await
        .unwrap();
        assert_eq!(report.detected_protocol, "openai_responses");
        assert_eq!(report.coordinate_space, CoordinateSpace::Pixel);
        assert!(report.supports_ws);
        assert!(report.supports_sse);
        assert_eq!(report.max_reliable_long_edge, 1920);
    }

    #[tokio::test]
    async fn probe_rejects_plain_text_empty_and_incomplete_responses_with_zero_false_positives() {
        async fn spawn_fixed_chat_reply(body: String) -> String {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            tokio::spawn(async move {
                loop {
                    let Ok((mut sock, _)) = listener.accept().await else {
                        break;
                    };
                    let _ = read_http(&mut sock).await;
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                }
            });
            format!("http://{addr}/v1")
        }

        // 1. Plain text reply (no tool calls)
        let plain_url = spawn_fixed_chat_reply(
            serde_json::json!({
                "choices": [{
                    "message": { "content": "The red square is at (1100, 300) and blue at (200, 200)." },
                    "finish_reason": "stop"
                }]
            })
            .to_string(),
        )
        .await;
        assert!(
            probe_protocol(&plain_url, "sk-test", "text-only", "openai_chat")
                .await
                .is_err(),
            "plain text reply must never pass probe"
        );

        // 2. Empty reply
        let empty_url = spawn_fixed_chat_reply("{}".to_string()).await;
        assert!(
            probe_protocol(&empty_url, "sk-test", "empty-model", "openai_chat")
                .await
                .is_err(),
            "empty reply must never pass probe"
        );

        // 3. Incomplete response (finish_reason = "length") even with tool_calls present
        let incomplete_url = spawn_fixed_chat_reply(
            serde_json::json!({
                "choices": [{
                    "message": {
                        "tool_calls": [{
                            "id": "c1",
                            "type": "function",
                            "function": {
                                "name": "act",
                                "arguments": "{\"steps\":[{\"action\":\"click\",\"x\":1100,\"y\":300},{\"action\":\"click\",\"x\":200,\"y\":200}]}"
                            }
                        }]
                    },
                    "finish_reason": "length"
                }]
            })
            .to_string(),
        )
        .await;
        assert!(
            probe_protocol(&incomplete_url, "sk-test", "truncated", "openai_chat")
                .await
                .is_err(),
            "incomplete/truncated reply must never pass probe"
        );
    }

    #[test]
    fn probe_report_serde_defaults_preserve_backward_compatibility() {
        let legacy_json = serde_json::json!({
            "base_url": "https://api.example.com/v1",
            "model_id": "vision-v1",
            "detected_protocol": "openai_chat",
            "detected_coordinate_space": "pixel",
            "supports_vision": true,
            "supports_tools": true,
            "latency_ms": 420,
            "sample_actions": 2
        });
        let report: ProbeReport = serde_json::from_value(legacy_json).unwrap();
        assert_eq!(report.coordinate_space, CoordinateSpace::Pixel);
        assert!(!report.supports_ws);
        assert!(!report.supports_sse);
        assert_eq!(report.max_reliable_long_edge, 1280);
    }

    #[test]
    fn only_ordered_hits_count_as_vision_and_tools() {
        let c = Challenge::new().unwrap();
        let clicks = c.centers.map(|(x, y)| AgentAction::Click {
            point: c.frame.display.to_normalized(swoop_vision::PhysicalPoint {
                x: x as i32,
                y: y as i32,
            }),
            button: MouseButton::Left,
            double: false,
        });
        assert!(c.passed(&clicks));
        assert!(!c.passed(&[clicks[1].clone(), clicks[0].clone()]));
        assert!(!c.passed(&clicks[..1]));
        assert!(!c.passed(&[AgentAction::Finish {
            summary: "ok".into()
        }]));
        assert!(!c.passed(&[]));
    }
}
