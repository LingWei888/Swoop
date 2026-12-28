//! Live speech-to-text sessions for providers that accept incremental PCM over WebSocket.

use anyhow::{Context, Result, anyhow};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use futures_util::{SinkExt, StreamExt};
use reqwest::header::{AUTHORIZATION, HeaderValue};
use serde_json::{Value, json};
use std::time::Duration;
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::{Message, Utf8Bytes};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async};

pub(crate) const OPENAI_RATE: u32 = 24_000;
pub(crate) const ALIBABA_RATE: u32 = 16_000;
const FINAL_EVENT_TIMEOUT: Duration = Duration::from_secs(3);

pub(crate) fn protocol_sample_rate(protocol: RealtimeVoiceProtocol) -> u32 {
    match protocol {
        RealtimeVoiceProtocol::OpenAi => OPENAI_RATE,
        RealtimeVoiceProtocol::Alibaba => ALIBABA_RATE,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RealtimeVoiceProtocol {
    OpenAi,
    Alibaba,
}

impl RealtimeVoiceProtocol {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "realtime" | "openai_realtime" | "openai-realtime" => Some(Self::OpenAi),
            "aliyun_realtime" | "alibaba_realtime" | "aliyun-realtime" => Some(Self::Alibaba),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RealtimeVoiceEvent {
    Partial(String),
    Final(String),
    Error(String),
}

/// A single live ASR connection. PCM is sent as it is captured, and transcript events arrive
/// independently while the microphone remains active.
pub struct RealtimeVoiceSession {
    socket: WebSocketStream<MaybeTlsStream<TcpStream>>,
    rate: u32,
}

impl RealtimeVoiceSession {
    pub async fn connect(
        base_url: &str,
        api_key: &str,
        model: &str,
        language: Option<&str>,
        protocol: RealtimeVoiceProtocol,
    ) -> Result<Self> {
        let (socket, rate) =
            connect_realtime_socket(base_url, api_key, model, language, protocol).await?;
        Ok(Self { socket, rate })
    }

    /// Runs until the capture sender closes. Partial events are forwarded while speaking, then a
    /// final audio-buffer commit is sent and the last transcription event is collected.
    pub async fn run(
        mut self,
        mut audio: mpsc::UnboundedReceiver<Vec<i16>>,
        events: mpsc::UnboundedSender<RealtimeVoiceEvent>,
    ) -> Result<()> {
        let mut capture_ended = false;
        let mut transcript = String::new();
        loop {
            if capture_ended {
                let incoming = tokio::time::timeout(FINAL_EVENT_TIMEOUT, self.socket.next()).await;
                match incoming {
                    Ok(Some(Ok(message))) => {
                        if let Some(value) = message_json(message)
                            && let Some(event) = parse_transcription_event(&value, &mut transcript)
                        {
                            let is_final = matches!(event, RealtimeVoiceEvent::Final(_));
                            let _ = events.send(event);
                            if is_final {
                                break;
                            }
                        }
                    }
                    Ok(Some(Err(err))) => return Err(err).context("read realtime ASR event"),
                    Ok(None) | Err(_) => break,
                }
                continue;
            }

            tokio::select! {
                chunk = audio.recv() => {
                    if let Some(chunk) = chunk {
                        let chunk = if self.rate == crate::TARGET_SAMPLE_RATE {
                            chunk
                        } else {
                            resample_pcm16(&chunk, crate::TARGET_SAMPLE_RATE, self.rate)
                        };
                        let bytes: Vec<u8> = chunk.iter().flat_map(|sample| sample.to_le_bytes()).collect();
                        send_json(&mut self.socket, json!({
                            "type": "input_audio_buffer.append",
                            "audio": BASE64.encode(bytes)
                        })).await?;
                    } else {
                        send_json(&mut self.socket, json!({"type": "input_audio_buffer.commit"})).await?;
                        capture_ended = true;
                    }
                }
                incoming = self.socket.next() => {
                    let Some(message) = incoming else {
                        return Err(anyhow!("realtime ASR connection closed"));
                    };
                    let message = message.context("read realtime ASR event")?;
                    if let Some(value) = message_json(message)
                        && let Some(event) = parse_transcription_event(&value, &mut transcript)
                    {
                        let _ = events.send(event);
                    }
                }
            }
        }
        let _ = self.socket.close(None).await;
        Ok(())
    }
}

pub(crate) async fn connect_realtime_socket(
    base_url: &str,
    api_key: &str,
    model: &str,
    language: Option<&str>,
    protocol: RealtimeVoiceProtocol,
) -> Result<(WebSocketStream<MaybeTlsStream<TcpStream>>, u32)> {
    let url = realtime_url(base_url, model, protocol)?;
    let mut request = url
        .into_client_request()
        .context("build realtime ASR request")?;
    let bearer = HeaderValue::from_str(&format!("Bearer {}", api_key.trim()))
        .context("invalid realtime ASR API key")?;
    request.headers_mut().insert(AUTHORIZATION, bearer);
    if protocol == RealtimeVoiceProtocol::Alibaba {
        request
            .headers_mut()
            .insert("OpenAI-Beta", HeaderValue::from_static("realtime=v1"));
    }
    let (mut socket, _) = connect_async(request)
        .await
        .context("connect realtime ASR WebSocket")?;
    let session_update = match protocol {
        RealtimeVoiceProtocol::OpenAi => {
            let mut transcription = json!({"model": model});
            if let Some(language) = language.filter(|s| !s.trim().is_empty()) {
                transcription["language"] = json!(language);
            }
            json!({
                "type": "session.update",
                "session": {
                    "type": "transcription",
                    "audio": {"input": {
                        "format": {"type": "audio/pcm", "rate": OPENAI_RATE},
                        "transcription": transcription,
                        "turn_detection": null
                    }}
                }
            })
        }
        RealtimeVoiceProtocol::Alibaba => json!({
            "type": "session.update",
            "session": {
                "modalities": ["text"],
                "input_audio_format": "pcm",
                "sample_rate": ALIBABA_RATE,
                "turn_detection": null
            }
        }),
    };
    send_json(&mut socket, session_update).await?;
    Ok((socket, protocol_sample_rate(protocol)))
}

pub(crate) fn realtime_url(
    base_url: &str,
    model: &str,
    protocol: RealtimeVoiceProtocol,
) -> Result<String> {
    let base = base_url.trim().trim_end_matches('/');
    let model = model.trim().replace(' ', "%20");
    match protocol {
        RealtimeVoiceProtocol::OpenAi => {
            let ws_base = base
                .strip_prefix("https://")
                .map(|rest| format!("wss://{rest}"))
                .or_else(|| {
                    base.strip_prefix("http://")
                        .map(|rest| format!("ws://{rest}"))
                })
                .unwrap_or_else(|| base.to_string());
            let (path, query) = ws_base.split_once('?').unwrap_or((&ws_base, ""));
            let endpoint = if path.ends_with("/realtime") {
                path.to_string()
            } else {
                format!("{}/realtime", path.trim_end_matches('/'))
            };
            let query = if query.is_empty() {
                "intent=transcription".to_string()
            } else {
                query.to_string()
            };
            Ok(format!("{endpoint}?{query}"))
        }
        RealtimeVoiceProtocol::Alibaba => {
            let authority = base
                .split_once("://")
                .map(|(_, rest)| rest)
                .unwrap_or(base)
                .split('/')
                .next()
                .unwrap_or_default();
            if authority.is_empty() {
                return Err(anyhow!("realtime ASR address has no host"));
            }
            if (base.starts_with("wss://") || base.starts_with("ws://"))
                && base.contains("/api-ws/v1/realtime")
            {
                let (path, query) = base.split_once('?').unwrap_or((base, ""));
                let query = if query.is_empty() {
                    format!("model={model}")
                } else {
                    query.to_string()
                };
                Ok(format!("{path}?{query}"))
            } else if base.starts_with("ws://") || base.starts_with("http://") {
                Ok(format!("ws://{authority}/api-ws/v1/realtime?model={model}"))
            } else {
                Ok(format!(
                    "wss://{authority}/api-ws/v1/realtime?model={model}"
                ))
            }
        }
    }
}

pub(crate) async fn send_json(
    socket: &mut WebSocketStream<MaybeTlsStream<TcpStream>>,
    value: Value,
) -> Result<()> {
    socket
        .send(Message::Text(Utf8Bytes::from(value.to_string())))
        .await
        .context("send realtime ASR event")
}

pub(crate) fn message_json(message: Message) -> Option<Value> {
    match message {
        Message::Text(text) => serde_json::from_str(&text).ok(),
        Message::Binary(bytes) => serde_json::from_slice(&bytes).ok(),
        Message::Close(_) => None,
        _ => None,
    }
}

pub(crate) fn parse_transcription_event(
    event: &Value,
    transcript: &mut String,
) -> Option<RealtimeVoiceEvent> {
    match event["type"].as_str()? {
        "conversation.item.input_audio_transcription.delta" => {
            transcript.push_str(event["delta"].as_str().unwrap_or_default());
            Some(RealtimeVoiceEvent::Partial(
                transcript.trim_start().to_string(),
            ))
        }
        "conversation.item.input_audio_transcription.text" => {
            *transcript = format!(
                "{}{}",
                event["text"].as_str().unwrap_or_default(),
                event["stash"].as_str().unwrap_or_default()
            );
            Some(RealtimeVoiceEvent::Partial(
                transcript.trim_start().to_string(),
            ))
        }
        "conversation.item.input_audio_transcription.completed" => {
            let final_text = event["transcript"]
                .as_str()
                .unwrap_or_default()
                .trim()
                .to_string();
            *transcript = final_text.clone();
            Some(RealtimeVoiceEvent::Final(final_text))
        }
        "conversation.item.input_audio_transcription.failed" | "error" => {
            Some(RealtimeVoiceEvent::Error(
                event["error"]["message"]
                    .as_str()
                    .unwrap_or("realtime ASR failed")
                    .to_string(),
            ))
        }
        _ => None,
    }
}

pub(crate) fn resample_pcm16(input: &[i16], from_rate: u32, to_rate: u32) -> Vec<i16> {
    if input.is_empty() || from_rate == to_rate {
        return input.to_vec();
    }
    let ratio = f64::from(from_rate) / f64::from(to_rate);
    let output_len = ((input.len() as f64) / ratio).round().max(1.0) as usize;
    (0..output_len)
        .map(|index| {
            let position = index as f64 * ratio;
            let left = (position.floor() as usize).min(input.len() - 1);
            let right = (left + 1).min(input.len() - 1);
            let fraction = position - left as f64;
            (f64::from(input[left]) * (1.0 - fraction) + f64::from(input[right]) * fraction)
                .round()
                .clamp(-32768.0, 32767.0) as i16
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_provider_specific_realtime_addresses() {
        assert_eq!(
            realtime_url(
                "https://api.openai.com/v1",
                "gpt-4o-mini-transcribe",
                RealtimeVoiceProtocol::OpenAi
            )
            .unwrap(),
            "wss://api.openai.com/v1/realtime?intent=transcription"
        );
        assert_eq!(
            realtime_url(
                "https://dashscope.aliyuncs.com/compatible-mode/v1",
                "qwen3-asr-flash-realtime",
                RealtimeVoiceProtocol::Alibaba
            )
            .unwrap(),
            "wss://dashscope.aliyuncs.com/api-ws/v1/realtime?model=qwen3-asr-flash-realtime"
        );
    }

    #[test]
    fn assembles_partial_text_and_accepts_authoritative_final_text() {
        let mut text = String::new();
        assert_eq!(
            parse_transcription_event(
                &json!({"type":"conversation.item.input_audio_transcription.delta", "delta":"Open "}),
                &mut text
            ),
            Some(RealtimeVoiceEvent::Partial("Open ".into()))
        );
        assert_eq!(
            parse_transcription_event(
                &json!({"type":"conversation.item.input_audio_transcription.delta", "delta":"settings"}),
                &mut text
            ),
            Some(RealtimeVoiceEvent::Partial("Open settings".into()))
        );
        assert_eq!(
            parse_transcription_event(
                &json!({"type":"conversation.item.input_audio_transcription.completed", "transcript":"Open settings"}),
                &mut text
            ),
            Some(RealtimeVoiceEvent::Final("Open settings".into()))
        );
    }
}
