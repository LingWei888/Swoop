//! Provider-agnostic live multimodal transport abstractions and guaranteed pre-encode
//! privacy masking for continuous video & audio streams.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::sync::Arc;
use swoop_vision::{
    FrameFormat, MaskReport, PrivacyMaskConfig, ScreenFrame, WindowRegion, apply_privacy_masks,
};

/// Underlying transport mechanism carrying live multimodal screen and audio streams.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LiveTransportKind {
    /// WebSocket transport sending periodic masked JPEG snapshots alongside PCM audio.
    WebSocketSnapshot,
    /// WebRTC transport streaming continuous H.264 video + Opus audio + JSON DataChannel.
    WebRtcMedia,
}

/// Capabilities exposed by a live multimodal transport.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct LiveTransportCapabilities {
    pub kind: LiveTransportKind,
    pub audio_input: bool,
    pub video_track_h264: bool,
    pub image_snapshots: bool,
    pub server_transcription: bool,
    pub active_watch_decisions: bool,
}

/// Execution strategy hint emitted by a live decision / delegation engine.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LiveStrategy {
    /// Act immediately with minimal reasoning latency.
    Direct,
    /// Plan carefully before emitting desktop actions.
    Think,
    /// No strategy preference specified.
    None,
}

/// Structured live decision parsed from a DataChannel trigger or delegation event.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LiveDecision {
    /// Probability `[0.0, 1.0]` that the spoken utterance is addressed to the assistant.
    pub addressed: Option<f32>,
    /// Probability `[0.0, 1.0]` that the utterance is ready for immediate desktop action.
    pub actionable: Option<f32>,
    /// Suggested planning strategy (`Direct` vs `Think`).
    pub strategy: LiveStrategy,
    /// Optional app name suggested for speculative early launch.
    pub open_app: Option<String>,
    /// Confidence `[0.0, 1.0]` for `open_app`.
    pub open_app_confidence: Option<f32>,
}

/// Provider-agnostic event stream emitted by either WebSocket or WebRTC live transports.
#[derive(Debug, Clone, PartialEq)]
pub enum LiveTransportEvent {
    /// Media / control channel became ready.
    Ready {
        kind: LiveTransportKind,
        negotiated_video: Option<String>,
    },
    /// Incremental spoken transcript while the user is still talking.
    TranscriptDelta {
        item_id: Option<String>,
        text: String,
    },
    /// Authoritative completed spoken transcript.
    TranscriptFinal {
        item_id: Option<String>,
        text: String,
    },
    /// Real-time decision / delegation hint (bystander gating, strategy, or app pre-launch).
    Decision(LiveDecision),
    /// Proactive visual trigger fired when the live video model noticed a meaningful screen change
    /// (e.g. page finished loading, error dialog appeared) without the user speaking.
    WatchedScreenEvent {
        summary: Option<String>,
        strategy: LiveStrategy,
    },
    /// Textual observation of a screen snapshot (WebSocket snapshot path).
    ScreenObservation(Option<String>),
    /// Non-fatal transport warning.
    Warning(String),
    /// Transport closed or errored.
    Disconnected(String),
}

/// Type-level privacy guard: a [`MaskedVideoFrame`] can ONLY be constructed by running
/// [`apply_privacy_masks`] over a `RawBgra` [`ScreenFrame`].
///
/// The WebRTC H.264 video pipeline accepts exclusively [`MaskedVideoFrame`], guaranteeing at the
/// API boundary that password managers, private browsing sessions, and banking windows are
/// blacked out before YUV conversion or H.264 encoding ever runs.
#[derive(Debug, Clone)]
pub struct MaskedVideoFrame {
    frame: Arc<ScreenFrame>,
    mask_report: MaskReport,
}

impl MaskedVideoFrame {
    /// Convert `raw` to `RawBgra`, apply `mask_config` across `visible_windows`, and wrap it as
    /// an encoder-safe [`MaskedVideoFrame`].
    pub fn from_raw(
        raw: ScreenFrame,
        visible_windows: &[WindowRegion],
        mask_config: &PrivacyMaskConfig,
    ) -> Result<Self> {
        let mut bgra = raw
            .into_comparable()
            .context("convert captured frame to RawBgra for privacy masking")?;
        anyhow::ensure!(
            bgra.format == FrameFormat::RawBgra && !bgra.bytes.is_empty(),
            "cannot create MaskedVideoFrame from empty or non-BGRA frame"
        );
        let mask_report = apply_privacy_masks(&mut bgra, visible_windows, mask_config);
        Ok(Self {
            frame: Arc::new(bgra),
            mask_report,
        })
    }

    /// Borrow the guaranteed-masked `RawBgra` frame.
    pub fn frame(&self) -> &Arc<ScreenFrame> {
        &self.frame
    }

    /// Summary of windows and pixels masked prior to video encoding.
    pub fn mask_report(&self) -> &MaskReport {
        &self.mask_report
    }

    pub fn width(&self) -> u32 {
        self.frame.width
    }

    pub fn height(&self) -> u32 {
        self.frame.height
    }

    pub fn bgra_bytes(&self) -> &[u8] {
        &self.frame.bytes
    }
}

/// Parse an OpenAI Realtime / Live DataChannel JSON event into zero or more provider-agnostic
/// [`LiveTransportEvent`] items.
pub fn parse_live_datachannel_event(event: &Value) -> Vec<LiveTransportEvent> {
    let mut out = Vec::new();
    let Some(kind) = event.get("type").and_then(Value::as_str) else {
        return out;
    };

    match kind {
        "session.started" | "session.updated" => {
            out.push(LiveTransportEvent::Ready {
                kind: LiveTransportKind::WebRtcMedia,
                negotiated_video: None,
            });
        }
        "session.input_transcript.delta" | "conversation.item.input_audio_transcription.delta" => {
            let text = event
                .get("delta")
                .or_else(|| event.get("transcript"))
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or_default();
            if !text.is_empty() {
                out.push(LiveTransportEvent::TranscriptDelta {
                    item_id: event
                        .get("item_id")
                        .and_then(Value::as_str)
                        .map(str::to_string),
                    text: text.to_string(),
                });
            }
        }
        "session.input_transcript.completed"
        | "conversation.item.input_audio_transcription.completed" => {
            let text = event
                .get("transcript")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or_default();
            if !text.is_empty() {
                out.push(LiveTransportEvent::TranscriptFinal {
                    item_id: event
                        .get("item_id")
                        .and_then(Value::as_str)
                        .map(str::to_string),
                    text: text.to_string(),
                });
            }
        }
        "session.decisions" | "decisions.completed" | "trigger.decisions" => {
            if let Some(decision) = parse_decisions_payload(event) {
                out.push(LiveTransportEvent::Decision(decision));
            }
        }
        "delegation.requested" | "session.delegation" | "session.handoff" => {
            let strategy = parse_strategy_from_value(event);
            let summary = event
                .get("summary")
                .or_else(|| event.get("reason"))
                .or_else(|| event.get("instructions"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            out.push(LiveTransportEvent::WatchedScreenEvent { summary, strategy });
        }
        "response.done" => {
            let is_screen = event
                .pointer("/response/metadata/purpose")
                .and_then(Value::as_str)
                == Some("screen_observation");
            if is_screen {
                let text = if event.pointer("/response/status").and_then(Value::as_str)
                    == Some("completed")
                {
                    extract_response_output_text(event)
                } else {
                    None
                };
                out.push(LiveTransportEvent::ScreenObservation(text));
            } else if let Some(summary) = extract_response_output_text(event) {
                out.push(LiveTransportEvent::WatchedScreenEvent {
                    summary: Some(summary),
                    strategy: LiveStrategy::None,
                });
            }
        }
        "error" => {
            let detail = event
                .pointer("/error/message")
                .or_else(|| event.get("message"))
                .and_then(Value::as_str)
                .unwrap_or("live transport reported an error");
            out.push(LiveTransportEvent::Warning(detail.to_string()));
        }
        _ => {}
    }

    out
}

fn parse_decisions_payload(event: &Value) -> Option<LiveDecision> {
    let items = event
        .get("decisions")
        .or_else(|| event.get("answers"))
        .or_else(|| event.get("results"))?;

    let mut addressed = None;
    let mut actionable = None;
    let mut strategy = LiveStrategy::None;
    let mut open_app = None;
    let mut open_app_confidence = None;

    if let Some(arr) = items.as_array() {
        for item in arr {
            let name = item
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_ascii_lowercase();
            match name.as_str() {
                "addressed" => {
                    addressed = extract_predicate_prob(item);
                }
                "actionable" => {
                    actionable = extract_predicate_prob(item);
                }
                "how" | "strategy" => {
                    if let Some(choice) = item.get("choice").and_then(Value::as_str) {
                        strategy = parse_strategy_str(choice);
                    }
                }
                "open_app" => {
                    if let Some(choice) = item
                        .get("choice")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|c| !c.is_empty() && !c.eq_ignore_ascii_case("none"))
                    {
                        open_app = Some(choice.to_string());
                        open_app_confidence = extract_choice_prob(item, choice);
                    }
                }
                _ => {}
            }
        }
    } else if let Some(obj) = items.as_object() {
        addressed = obj
            .get("addressed")
            .and_then(Value::as_f64)
            .map(|v| v as f32);
        actionable = obj
            .get("actionable")
            .and_then(Value::as_f64)
            .map(|v| v as f32);
        if let Some(how) = obj.get("how").and_then(Value::as_str) {
            strategy = parse_strategy_str(how);
        }
        if let Some(app) = obj
            .get("open_app")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|c| !c.is_empty() && !c.eq_ignore_ascii_case("none"))
        {
            open_app = Some(app.to_string());
        }
    }

    if addressed.is_some()
        || actionable.is_some()
        || strategy != LiveStrategy::None
        || open_app.is_some()
    {
        Some(LiveDecision {
            addressed,
            actionable,
            strategy,
            open_app,
            open_app_confidence,
        })
    } else {
        None
    }
}

fn extract_predicate_prob(item: &Value) -> Option<f32> {
    item.get("probability")
        .or_else(|| item.get("score"))
        .and_then(Value::as_f64)
        .map(|v| (v as f32).clamp(0.0, 1.0))
        .or_else(|| {
            item.get("value")
                .and_then(Value::as_bool)
                .map(|b| if b { 1.0 } else { 0.0 })
        })
}

fn extract_choice_prob(item: &Value, choice: &str) -> Option<f32> {
    item.get("probabilities")
        .and_then(Value::as_array)
        .and_then(|probs| {
            probs.iter().find_map(|p| {
                (p.get("value").and_then(Value::as_str) == Some(choice))
                    .then(|| p.get("probability").and_then(Value::as_f64))
                    .flatten()
                    .map(|v| (v as f32).clamp(0.0, 1.0))
            })
        })
        .or_else(|| {
            item.get("probability")
                .and_then(Value::as_f64)
                .map(|v| (v as f32).clamp(0.0, 1.0))
        })
}

fn parse_strategy_from_value(event: &Value) -> LiveStrategy {
    if let Some(s) = event
        .get("strategy")
        .or_else(|| event.get("how"))
        .and_then(Value::as_str)
    {
        return parse_strategy_str(s);
    }
    if let Some(decision) = parse_decisions_payload(event) {
        return decision.strategy;
    }
    LiveStrategy::None
}

fn parse_strategy_str(raw: &str) -> LiveStrategy {
    match raw.trim().to_ascii_lowercase().as_str() {
        "direct" | "fast" => LiveStrategy::Direct,
        "think" | "plan" => LiveStrategy::Think,
        _ => LiveStrategy::None,
    }
}

fn extract_response_output_text(event: &Value) -> Option<String> {
    let text = event
        .pointer("/response/output")
        .and_then(Value::as_array)?
        .iter()
        .filter_map(|item| item.get("content").and_then(Value::as_array))
        .flatten()
        .filter_map(|part| {
            part.get("text")
                .or_else(|| part.get("transcript"))
                .and_then(Value::as_str)
        })
        .collect::<Vec<_>>()
        .join(" ");
    let trimmed = text.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use swoop_vision::{DisplayInfo, ScreenRect};

    #[test]
    fn masked_video_frame_blacks_out_sensitive_window_before_encoding() {
        let raw = ScreenFrame {
            display: DisplayInfo {
                id: "disp-1".into(),
                name: "Primary".into(),
                bounds: ScreenRect {
                    x: 0,
                    y: 0,
                    width: 32,
                    height: 32,
                },
                scale_factor: 1.0,
                is_primary: true,
            },
            width: 32,
            height: 32,
            bytes: vec![240u8; 32 * 32 * 4],
            format: FrameFormat::RawBgra,
        };
        let windows = vec![WindowRegion {
            process_name: "1password.exe".into(),
            title: "Vault".into(),
            bounds: ScreenRect {
                x: 0,
                y: 0,
                width: 16,
                height: 32,
            },
        }];

        let masked = MaskedVideoFrame::from_raw(raw, &windows, &PrivacyMaskConfig::default())
            .expect("create masked video frame");
        assert_eq!(masked.mask_report().masked_windows.len(), 1);
        assert_eq!(masked.mask_report().masked_pixels, 16 * 32);

        // Left half (sensitive window) must be blacked out; right half stays bright.
        assert!(masked.bgra_bytes()[..3].iter().all(|&c| c < 32));
        let safe_offset = 24 * 4;
        assert_eq!(
            &masked.bgra_bytes()[safe_offset..safe_offset + 3],
            &[240, 240, 240]
        );
    }

    #[test]
    fn parses_datachannel_decisions_transcripts_and_watched_events() {
        let decision_ev = json!({
            "type": "session.decisions",
            "decisions": [
                { "name": "addressed", "probability": 0.94 },
                { "name": "actionable", "probability": 0.88 },
                { "name": "how", "choice": "direct" },
                {
                    "name": "open_app",
                    "choice": "Notepad",
                    "probabilities": [
                        { "value": "Notepad", "probability": 0.91 },
                        { "value": "none", "probability": 0.09 }
                    ]
                }
            ]
        });
        let events = parse_live_datachannel_event(&decision_ev);
        assert_eq!(events.len(), 1);
        match &events[0] {
            LiveTransportEvent::Decision(d) => {
                assert!((d.addressed.unwrap() - 0.94).abs() < 0.001);
                assert!((d.actionable.unwrap() - 0.88).abs() < 0.001);
                assert_eq!(d.strategy, LiveStrategy::Direct);
                assert_eq!(d.open_app.as_deref(), Some("Notepad"));
                assert!((d.open_app_confidence.unwrap() - 0.91).abs() < 0.001);
            }
            other => panic!("expected Decision, got {other:?}"),
        }

        let watched_ev = json!({
            "type": "delegation.requested",
            "strategy": "think",
            "summary": "Download dialog appeared on screen"
        });
        let watched = parse_live_datachannel_event(&watched_ev);
        assert_eq!(
            watched,
            vec![LiveTransportEvent::WatchedScreenEvent {
                summary: Some("Download dialog appeared on screen".into()),
                strategy: LiveStrategy::Think,
            }]
        );

        let delta_ev = json!({
            "type": "session.input_transcript.delta",
            "item_id": "item_1",
            "delta": "打开记事本"
        });
        assert_eq!(
            parse_live_datachannel_event(&delta_ev),
            vec![LiveTransportEvent::TranscriptDelta {
                item_id: Some("item_1".into()),
                text: "打开记事本".into(),
            }]
        );
    }
}
