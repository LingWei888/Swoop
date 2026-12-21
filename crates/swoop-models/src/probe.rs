//! Automatic API protocol probing (`swoop probe`) for custom endpoints and relays.

use crate::{
    AnthropicOperatorModel, ModelProfile, OpenAiOperatorModel, OpenAiWireMode, OperatorModel,
    PlanRequest, ProviderKind, SpeedTier,
};
use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use std::time::Instant;
use swoop_vision::{
    DisplayInfo, FrameFormat, ImageBudget, ScreenFrame, ScreenRect, encode_bgra_to_jpeg,
};

/// Diagnostic result produced by probing a custom model endpoint.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProbeReport {
    pub base_url: String,
    pub model_id: String,
    pub detected_protocol: String,
    pub supports_vision: bool,
    pub supports_tools: bool,
    pub latency_ms: u64,
    pub sample_actions: usize,
}

/// Automatically detect whether `base_url` speaks OpenAI Responses, OpenAI Chat Completions,
/// or Anthropic Messages and verify vision + tool calling support with a tiny test image.
pub async fn probe_provider(base_url: &str, api_key: &str, model_id: &str) -> Result<ProbeReport> {
    let tiny_frame = build_tiny_probe_frame()?;
    let request = PlanRequest {
        instruction: "Probe test: call the `finish` tool immediately with summary 'ok'.".into(),
        step_index: 0,
        frame: tiny_frame,
        foreground_process: Some("probe".into()),
        foreground_title: Some("Connectivity Probe".into()),
        foreground_elevated: false,
        is_admin: false,
        high_res: false,
        history: Vec::new(),
    };

    let candidates: Vec<(&str, Box<dyn OperatorModel>)> = vec![
        (
            "openai_chat",
            Box::new(OpenAiOperatorModel::new(
                ModelProfile {
                    name: "probe".into(),
                    provider: ProviderKind::OpenAiCompatible,
                    base_url: base_url.to_string(),
                    model_id: model_id.to_string(),
                    tier: SpeedTier::Economy,
                },
                api_key,
                OpenAiWireMode::ChatCompletions,
                70,
            )?),
        ),
        (
            "openai_responses",
            Box::new(OpenAiOperatorModel::new(
                ModelProfile {
                    name: "probe".into(),
                    provider: ProviderKind::OpenAi,
                    base_url: base_url.to_string(),
                    model_id: model_id.to_string(),
                    tier: SpeedTier::Economy,
                },
                api_key,
                OpenAiWireMode::Responses,
                70,
            )?),
        ),
        (
            "anthropic",
            Box::new(AnthropicOperatorModel::new(
                ModelProfile {
                    name: "probe".into(),
                    provider: ProviderKind::Anthropic,
                    base_url: base_url.to_string(),
                    model_id: model_id.to_string(),
                    tier: SpeedTier::Economy,
                },
                api_key,
                70,
            )?),
        ),
    ];

    let mut errors = Vec::new();
    for (proto, adapter) in candidates {
        let start = Instant::now();
        match adapter.plan(&request).await {
            Ok(resp) => {
                let latency_ms = start.elapsed().as_millis() as u64;
                return Ok(ProbeReport {
                    base_url: base_url.to_string(),
                    model_id: model_id.to_string(),
                    detected_protocol: proto.to_string(),
                    supports_vision: true,
                    supports_tools: !resp.actions.is_empty(),
                    latency_ms,
                    sample_actions: resp.actions.len(),
                });
            }
            Err(err) => {
                errors.push(format!("{proto}: {err}"));
            }
        }
    }

    bail!(
        "No compatible vision+tool protocol responded at '{}':\n  - {}",
        base_url,
        errors.join("\n  - ")
    )
}

fn build_tiny_probe_frame() -> Result<ScreenFrame> {
    let (w, h) = (32, 32);
    let bgra = vec![180u8; (w * h * 4) as usize];
    let encoded = encode_bgra_to_jpeg(&bgra, w, h, ImageBudget::Economy, 70)?;
    Ok(ScreenFrame {
        display: DisplayInfo {
            id: "probe".into(),
            name: "Probe 32x32".into(),
            bounds: ScreenRect {
                x: 0,
                y: 0,
                width: w,
                height: h,
            },
            scale_factor: 1.0,
            is_primary: true,
        },
        width: w,
        height: h,
        bytes: encoded.jpeg_bytes,
        format: FrameFormat::Jpeg,
    })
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
                    let body = r#"{"content":[{"type":"tool_use","id":"t1","name":"finish","input":{"summary":"ok"}}],"usage":{"input_tokens":10,"output_tokens":5}}"#;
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
        assert!(report.supports_vision);
        assert!(report.supports_tools);
    }
}
