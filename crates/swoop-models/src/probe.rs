//! Automatic API protocol probing (`swoop probe`) for custom endpoints and relays.

use crate::{
    AnthropicOperatorModel, CoordinateSpace, GeminiOperatorModel, ModelProfile,
    OpenAiOperatorModel, OpenAiWireMode, OperatorModel, PlanRequest, ProviderKind, SpeedTier,
};
use anyhow::{Result, bail};
use image::RgbImage;
use serde::{Deserialize, Serialize};
use std::time::Instant;
use swoop_tools::{AgentAction, MouseButton};
use swoop_vision::{DisplayInfo, FrameFormat, ScreenFrame, ScreenRect};
use uuid::Uuid;

/// Diagnostic result produced by probing a custom model endpoint.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProbeReport {
    pub base_url: String,
    pub model_id: String,
    pub detected_protocol: String,
    /// Calibrated coordinate convention (`"pixel"` or `"norm_1000"`).
    pub detected_coordinate_space: String,
    pub supports_vision: bool,
    pub supports_tools: bool,
    pub latency_ms: u64,
    pub sample_actions: usize,
}

const WIDTH: u32 = 1280;
const HEIGHT: u32 = 720;
const HALF: u32 = 40;

struct Challenge {
    frame: ScreenFrame,
    centers: [(u32, u32); 2],
}

impl Challenge {
    fn new() -> Result<Self> {
        let seed = Uuid::new_v4();
        let r = seed.as_bytes();
        // Use a 4x3 grid on 1280x720 and place the RED square in the rightmost column (col=3, x>=1040)
        // so Pixel coordinates (>1000) and Normalized1000 coordinates (~850) can never alias.
        let first_row = u32::from(r[0] % 3);
        let first = first_row * 4 + 3;
        let second_raw = u32::from(r[1] % 11);
        let second = if second_raw >= first {
            second_raw + 1
        } else {
            second_raw
        };
        let mut img = RgbImage::from_pixel(WIDTH, HEIGHT, image::Rgb([245, 245, 245]));
        let mut centers = [(0, 0); 2];
        for (i, (slot, rgb)) in [(first, [230, 30, 30]), (second, [30, 65, 230])]
            .into_iter()
            .enumerate()
        {
            let col = slot % 4;
            let row = slot / 4;
            let x = col * 320 + 110 + u32::from(r[i + 2] % 100);
            let y = row * 240 + 80 + u32::from(r[i + 4] % 80);
            centers[i] = (x, y);
            for py in y - HALF..y + HALF {
                for px in x - HALF..x + HALF {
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
                    width: WIDTH,
                    height: HEIGHT,
                },
                scale_factor: 1.0,
                is_primary: true,
            },
            width: WIDTH,
            height: HEIGHT,
            bytes: png.into_inner(),
            format: FrameFormat::Png,
        };
        Ok(Self { frame, centers })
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
                (x - HALF..x + HALF).contains(&(p.x as u32))
                    && (y - HALF..y + HALF).contains(&(p.y as u32))
            })
    }
}

fn build_probe_request(frame: ScreenFrame, space: CoordinateSpace) -> PlanRequest {
    let instruction = match space {
        CoordinateSpace::Pixel => {
            "This is a synthetic image test. In ONE act call return exactly two single left clicks, at the center of the RED square first and the BLUE square second. Use exact pixel coordinates of the 1280x720 image. No other actions. These clicks will not be executed."
        }
        CoordinateSpace::Normalized1000 => {
            "This is a synthetic image test. In ONE act call return exactly two single left clicks, at the center of the RED square first and the BLUE square second. Use 0..1000 normalized coordinates (top-left 0,0 to bottom-right 1000,1000). No other actions. These clicks will not be executed."
        }
    };
    PlanRequest {
        instruction: instruction.into(),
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

fn build_probe_adapter(
    proto: &str,
    base_url: &str,
    api_key: &str,
    model_id: &str,
    space: CoordinateSpace,
) -> Result<Box<dyn OperatorModel>> {
    match proto {
        "openai_chat" => Ok(Box::new(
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
        "openai_responses" => Ok(Box::new(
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
        "anthropic" => Ok(Box::new(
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
        "gemini" | "genai" | "google_genai" => Ok(Box::new(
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

/// Probe auto-detection for the CLI. Coordinates come only from the generated picture.
/// Never forward any response from this path to a platform or tool executor.
pub async fn probe_provider(base_url: &str, api_key: &str, model_id: &str) -> Result<ProbeReport> {
    probe_protocol(base_url, api_key, model_id, "auto").await
}

/// Test the same wire protocol that the desktop will actually use and calibrate whether the
/// model reports exact screenshot pixels (`"pixel"`) or 0..1000 coordinates (`"norm_1000"`).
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
                return Ok(ProbeReport {
                    base_url: base_url.to_string(),
                    model_id: model_id.to_string(),
                    detected_protocol: proto.to_string(),
                    detected_coordinate_space: CoordinateSpace::Pixel.as_str().to_string(),
                    supports_vision: true,
                    supports_tools: true,
                    latency_ms,
                    sample_actions: resp.actions.len(),
                });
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
                    return Ok(ProbeReport {
                        base_url: base_url.to_string(),
                        model_id: model_id.to_string(),
                        detected_protocol: proto.to_string(),
                        detected_coordinate_space: CoordinateSpace::Normalized1000
                            .as_str()
                            .to_string(),
                        supports_vision: true,
                        supports_tools: true,
                        latency_ms,
                        sample_actions: resp.actions.len(),
                    });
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
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn auto_probe_detects_anthropic_when_openai_endpoints_404() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        tokio::spawn(async move {
            for _ in 0..3 {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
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
                let req = String::from_utf8_lossy(&req_bytes);
                if req.starts_with("POST /v1/messages") {
                    // Derive the coordinates from the actual transmitted image, like a vision backend.
                    use base64::Engine as _;
                    let body: serde_json::Value =
                        serde_json::from_str(req.split_once("\r\n\r\n").unwrap().1).unwrap();
                    let b64 = body["messages"][0]["content"][0]["source"]["data"]
                        .as_str()
                        .unwrap();
                    let data = base64::engine::general_purpose::STANDARD
                        .decode(b64)
                        .unwrap();
                    let image = image::load_from_memory(&data).unwrap().to_rgb8();
                    let steps: Vec<_> = [0, 2]
                        .into_iter()
                        .map(|channel| {
                            let (x, y, _) = image
                                .enumerate_pixels()
                                .find(|(_, _, p)| p[channel] > 200 && p[1] < 100)
                                .unwrap();
                            serde_json::json!({"action":"click","x":x+HALF,"y":y+HALF})
                        })
                        .collect();
                    let body=serde_json::json!({"content":[{"type":"tool_use","name":"act","id":"t1","input":{"steps":steps}}],"stop_reason":"tool_use"}).to_string();
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                    break;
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
        assert!(report.supports_vision);
        assert!(report.supports_tools);
    }

    #[tokio::test]
    async fn probe_calibrates_normalized_1000_coordinate_space() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        tokio::spawn(async move {
            for _ in 0..2 {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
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
                let req = String::from_utf8_lossy(&req_bytes);
                use base64::Engine as _;
                let body: serde_json::Value =
                    serde_json::from_str(req.split_once("\r\n\r\n").unwrap().1).unwrap();
                let data_url = body["messages"][1]["content"][1]["image_url"]["url"]
                    .as_str()
                    .unwrap();
                let b64 = data_url.split_once(',').unwrap().1;
                let data = base64::engine::general_purpose::STANDARD
                    .decode(b64)
                    .unwrap();
                let image = image::load_from_memory(&data).unwrap().to_rgb8();
                let (iw, ih) = image.dimensions();
                // Simulate a model that ALWAYS emits 0..1000 normalized coordinates.
                let steps: Vec<_> = [0, 2]
                    .into_iter()
                    .map(|channel| {
                        let (x, y, _) = image
                            .enumerate_pixels()
                            .find(|(_, _, p)| p[channel] > 200 && p[1] < 100)
                            .unwrap();
                        let nx = ((x + HALF) as f32 / iw as f32 * 1000.0).round() as u32;
                        let ny = ((y + HALF) as f32 / ih as f32 * 1000.0).round() as u32;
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
        assert!(report.supports_vision);
        assert!(report.supports_tools);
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
