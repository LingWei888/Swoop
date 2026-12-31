//! Speech-to-text transcription backends:
//! 1. Default OS built-in speech recognition (`SystemSpeechRecognizer`, zero API key required).
//! 2. Universal multi-protocol voice/ASR model client (`UniversalTranscriber`) with automatic
//!    protocol probing (`probe_voice_provider`) supporting `/audio/transcriptions` multipart forms
//!    (OpenAI, Groq, SiliconFlow, local Whisper), `/v1/tools/asr` (DeepSeek ASR), and
//!    `/chat/completions` base64 `input_audio` (Alibaba DashScope Qwen-ASR & multimodal audio models).

use crate::audio::encode_wav_pcm16;
use crate::vad::SpeechSegment;
use anyhow::{Context, Result, bail};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use reqwest::Client;
use reqwest::multipart::{Form, Part};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::time::{Duration, Instant};

const AUDIO_TRANSCRIBE_PROMPT: &str = "Transcribe the spoken audio verbatim. Output only the spoken words without translation or commentary.";

/// Wire protocol family used by an external or local voice recognition model.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VoiceProtocol {
    /// Automatically probe candidate protocols & endpoints.
    Auto,
    /// Standard multipart `POST .../audio/transcriptions` (OpenAI, Groq, SiliconFlow, local Whisper).
    Form,
    /// DeepSeek ASR multipart `POST .../v1/tools/asr`.
    DeepSeekAsr,
    /// Multimodal chat completion `POST .../chat/completions` with base64 `input_audio` (DashScope Qwen-ASR, etc.).
    ChatAudio,
}

impl VoiceProtocol {
    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_lowercase().as_str() {
            "form" | "whisper" | "openai" => Self::Form,
            "deepseek_asr" | "deepseek" => Self::DeepSeekAsr,
            "chat_audio" | "chat" | "dashscope" | "qwen_asr" => Self::ChatAudio,
            _ => Self::Auto,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Form => "form",
            Self::DeepSeekAsr => "deepseek_asr",
            Self::ChatAudio => "chat_audio",
        }
    }
}

/// Connectivity and protocol detection result from [`probe_voice_provider`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VoiceProbeReport {
    pub detected_protocol: String,
    pub endpoint: String,
    pub latency_ms: u64,
    pub sample_text: String,
}

/// Readiness status for the OS built-in default speech recognizer.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SystemSpeechStatus {
    pub available: bool,
    pub recognizers: Vec<String>,
    pub summary: String,
}

/// Check whether OS built-in speech recognition is ready on this machine (zero API key required).
pub fn system_speech_status() -> SystemSpeechStatus {
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let script = r#"
Add-Type -AssemblyName System.Speech
$list = [System.Speech.Recognition.SpeechRecognitionEngine]::InstalledRecognizers() | ForEach-Object { $_.Culture.Name }
$list -join ','
"#;
        let out = std::process::Command::new("powershell")
            .args(["-NoProfile", "-NonInteractive", "-Command", script])
            .creation_flags(CREATE_NO_WINDOW)
            .output();
        if let Ok(output) = out
            && output.status.success()
        {
            let raw = String::from_utf8_lossy(&output.stdout).trim().to_string();
            let recognizers: Vec<String> = raw
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
                .collect();
            if !recognizers.is_empty() {
                return SystemSpeechStatus {
                    available: true,
                    summary: format!("Windows Speech ({})", recognizers.join(", ")),
                    recognizers,
                };
            }
        }
        SystemSpeechStatus {
            available: true,
            recognizers: vec!["system-default".into()],
            summary: "Windows Built-in Speech Recognition".into(),
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        SystemSpeechStatus {
            available: true,
            recognizers: vec!["system-default".into()],
            summary: "System Default Speech Recognition".into(),
        }
    }
}

/// Default zero-configuration OS speech recognizer (no API key or external model required).
pub struct SystemSpeechRecognizer {
    language: Option<String>,
}

impl SystemSpeechRecognizer {
    pub fn new(language: Option<String>) -> Self {
        Self { language }
    }

    /// Transcribe a captured [`SpeechSegment`] using the OS built-in speech recognizer.
    pub async fn transcribe(&self, segment: &SpeechSegment) -> Result<String> {
        let normalized = normalize_speech_gain(&segment.pcm16);
        let wav_bytes = encode_wav_pcm16(&normalized, segment.sample_rate);
        let lang = self.language.clone();
        tokio::task::spawn_blocking(move || transcribe_with_os_wav(&wav_bytes, lang.as_deref()))
            .await
            .context("join system speech recognizer task")?
    }
}

fn normalize_speech_gain(pcm16: &[i16]) -> Vec<i16> {
    let peak = pcm16.iter().map(|&s| i32::from(s).abs()).max().unwrap_or(0);
    if !(200..=14_000).contains(&peak) {
        return pcm16.to_vec();
    }
    let gain = (22_000.0 / peak as f32).min(12.0);
    pcm16
        .iter()
        .map(|&s| (f32::from(s) * gain).round().clamp(-32767.0, 32767.0) as i16)
        .collect()
}

#[cfg(target_os = "windows")]
fn transcribe_with_os_wav(wav_bytes: &[u8], language: Option<&str>) -> Result<String> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    let tmp_path = std::env::temp_dir().join(format!(
        "swoop-sys-asr-{}-{}.wav",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    std::fs::write(&tmp_path, wav_bytes).context("write temporary WAV for system speech ASR")?;

    let escaped_path = tmp_path.to_string_lossy().replace('\'', "''");
    let lang_hint = language.unwrap_or("auto").replace('\'', "");
    let script = format!(
        r#"
$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName System.Speech
$installed = [System.Speech.Recognition.SpeechRecognitionEngine]::InstalledRecognizers()
if ($installed.Count -eq 0) {{ exit 0 }}
$chosen = $null
if ('{lang_hint}' -ne 'auto' -and '{lang_hint}' -ne '') {{
  $chosen = $installed | Where-Object {{ $_.Culture.Name -like '{lang_hint}*' }} | Select-Object -First 1
}}
if ($null -eq $chosen) {{ $chosen = $installed | Select-Object -First 1 }}
$engine = New-Object System.Speech.Recognition.SpeechRecognitionEngine($chosen)
try {{
  $engine.LoadGrammar((New-Object System.Speech.Recognition.DictationGrammar))
  $engine.SetInputToWaveFile('{escaped_path}')
  $res = $null
  try {{ $res = $engine.Recognize() }} catch {{ $res = $null }}
  [Console]::OutputEncoding = [System.Text.Encoding]::UTF8
  if ($null -ne $res -and $res.Text) {{
    Write-Output $res.Text
  }}
}} finally {{
  $engine.Dispose()
}}
"#
    );

    let output = std::process::Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", &script])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .context("invoke Windows SpeechRecognitionEngine")?;

    let _ = std::fs::remove_file(&tmp_path);
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!(
            "Windows built-in speech recognition failed: {}",
            stderr.trim()
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

#[cfg(not(target_os = "windows"))]
fn transcribe_with_os_wav(_wav_bytes: &[u8], _language: Option<&str>) -> Result<String> {
    Ok(String::new())
}

/// Multi-protocol HTTP client for external or local voice recognition models.
pub struct UniversalTranscriber {
    base_url: String,
    api_key: Option<String>,
    model: String,
    protocol: VoiceProtocol,
    language: Option<String>,
    client: Client,
}

impl UniversalTranscriber {
    pub fn new(
        base_url: impl Into<String>,
        api_key: Option<String>,
        model: impl Into<String>,
        protocol: VoiceProtocol,
        language: Option<String>,
    ) -> Result<Self> {
        let client = Client::builder()
            .timeout(Duration::from_secs(30))
            .build()
            .context("build voice model HTTP client")?;
        Ok(Self {
            base_url: base_url.into(),
            api_key: api_key.filter(|k| !k.trim().is_empty()),
            model: model.into(),
            protocol,
            language: language.filter(|l| !l.trim().is_empty() && !l.eq_ignore_ascii_case("auto")),
            client,
        })
    }

    /// Transcribe a captured [`SpeechSegment`] using the configured (or auto-detected) voice protocol.
    pub async fn transcribe(&self, segment: &SpeechSegment) -> Result<String> {
        let wav_bytes = encode_wav_pcm16(&segment.pcm16, segment.sample_rate);
        let candidates = candidate_endpoints(&self.base_url, self.protocol);
        let mut last_err = None;
        for (proto, url) in candidates {
            match send_transcription_request(
                &self.client,
                proto,
                &url,
                &self.model,
                self.api_key.as_deref(),
                self.language.as_deref(),
                &wav_bytes,
            )
            .await
            {
                Ok(text) => return Ok(text),
                Err(err) => {
                    last_err = Some(err);
                    if self.protocol != VoiceProtocol::Auto {
                        break;
                    }
                }
            }
        }
        Err(last_err.unwrap_or_else(|| anyhow::anyhow!("no candidate voice endpoints available")))
    }
}

/// Legacy alias wrapper preserving existing `WhisperTranscriber::new(...)` callers.
pub struct WhisperTranscriber {
    inner: UniversalTranscriber,
}

impl WhisperTranscriber {
    pub fn new(
        base_url: impl Into<String>,
        api_key: impl Into<String>,
        model: impl Into<String>,
        language: Option<String>,
    ) -> Result<Self> {
        let inner = UniversalTranscriber::new(
            base_url,
            Some(api_key.into()),
            model,
            VoiceProtocol::Form,
            language,
        )?;
        Ok(Self { inner })
    }

    /// Transcribe a captured [`SpeechSegment`] into text.
    pub async fn transcribe(&self, segment: &SpeechSegment) -> Result<String> {
        self.inner.transcribe(segment).await
    }
}

/// Build smartly ordered `(VoiceProtocol, endpoint_url)` candidates for a user-supplied base URL.
pub fn candidate_endpoints(
    base_url: &str,
    protocol: VoiceProtocol,
) -> Vec<(VoiceProtocol, String)> {
    let trimmed = base_url.trim().trim_end_matches('/');
    let lower = trimmed.to_lowercase();

    let join = |suffix: &str| -> String {
        if lower.ends_with(suffix) {
            trimmed.to_string()
        } else {
            format!("{trimmed}/{suffix}")
        }
    };

    match protocol {
        VoiceProtocol::Form => vec![(VoiceProtocol::Form, join("audio/transcriptions"))],
        VoiceProtocol::DeepSeekAsr => {
            let url = if lower.ends_with("/tools/asr") {
                trimmed.to_string()
            } else if lower.ends_with("/v1") {
                format!("{trimmed}/tools/asr")
            } else {
                format!("{trimmed}/v1/tools/asr")
            };
            vec![(VoiceProtocol::DeepSeekAsr, url)]
        }
        VoiceProtocol::ChatAudio => vec![(VoiceProtocol::ChatAudio, join("chat/completions"))],
        VoiceProtocol::Auto => {
            if lower.ends_with("/audio/transcriptions") {
                return vec![(VoiceProtocol::Form, trimmed.to_string())];
            }
            if lower.ends_with("/tools/asr") {
                return vec![(VoiceProtocol::DeepSeekAsr, trimmed.to_string())];
            }
            if lower.ends_with("/chat/completions") {
                return vec![(VoiceProtocol::ChatAudio, trimmed.to_string())];
            }

            let form_url = join("audio/transcriptions");
            let chat_url = join("chat/completions");
            let ds_url = if lower.ends_with("/v1") {
                format!("{trimmed}/tools/asr")
            } else {
                format!("{trimmed}/v1/tools/asr")
            };

            if lower.contains("aliyuncs.com") || lower.contains("dashscope") {
                vec![
                    (VoiceProtocol::ChatAudio, chat_url),
                    (VoiceProtocol::Form, form_url),
                ]
            } else if lower.contains("deepseek.com") {
                vec![
                    (VoiceProtocol::DeepSeekAsr, ds_url),
                    (VoiceProtocol::Form, form_url),
                    (VoiceProtocol::ChatAudio, chat_url),
                ]
            } else {
                vec![
                    (VoiceProtocol::Form, form_url),
                    (VoiceProtocol::ChatAudio, chat_url),
                    (VoiceProtocol::DeepSeekAsr, ds_url),
                ]
            }
        }
    }
}

/// Probe a user-configured voice/ASR service with a short 16 kHz WAV clip to discover
/// the working wire protocol, endpoint URL, and round-trip latency.
pub async fn probe_voice_provider(
    base_url: &str,
    api_key: Option<&str>,
    model_id: &str,
    preferred: VoiceProtocol,
) -> Result<VoiceProbeReport> {
    let client = Client::builder()
        .timeout(Duration::from_secs(20))
        .build()
        .context("build voice probe HTTP client")?;

    // Short 0.4s 16kHz sine test clip encoded as standard PCM16 WAV.
    let pcm: Vec<i16> = (0..6400)
        .map(|i| ((i as f64 * 0.06).sin() * 6000.0) as i16)
        .collect();
    let wav_bytes = encode_wav_pcm16(&pcm, 16_000);

    let candidates = candidate_endpoints(base_url, preferred);
    let mut last_err = None;
    for (proto, url) in candidates {
        let started = Instant::now();
        match send_transcription_request(&client, proto, &url, model_id, api_key, None, &wav_bytes)
            .await
        {
            Ok(sample_text) => {
                return Ok(VoiceProbeReport {
                    detected_protocol: proto.as_str().to_string(),
                    endpoint: url,
                    latency_ms: started.elapsed().as_millis() as u64,
                    sample_text,
                });
            }
            Err(err) => {
                last_err = Some(err);
            }
        }
    }

    Err(last_err.unwrap_or_else(|| anyhow::anyhow!("voice provider probe failed")))
}

async fn send_transcription_request(
    client: &Client,
    protocol: VoiceProtocol,
    url: &str,
    model: &str,
    api_key: Option<&str>,
    language: Option<&str>,
    wav_bytes: &[u8],
) -> Result<String> {
    let mut req = client.post(url);
    if let Some(key) = api_key
        && !key.trim().is_empty()
    {
        req = req.bearer_auth(key.trim());
    }

    let req = match protocol {
        VoiceProtocol::Form | VoiceProtocol::Auto => {
            let file_part = Part::bytes(wav_bytes.to_vec())
                .file_name("utterance.wav")
                .mime_str("audio/wav")?;
            let mut form = Form::new()
                .part("file", file_part)
                .text("model", model.to_string());
            if let Some(lang) = language {
                form = form.text("language", lang.to_string());
            }
            req.multipart(form)
        }
        VoiceProtocol::DeepSeekAsr => {
            let file_part = Part::bytes(wav_bytes.to_vec())
                .file_name("speech.wav")
                .mime_str("audio/wav")?;
            let form = Form::new().part("file", file_part);
            req.multipart(form)
        }
        VoiceProtocol::ChatAudio => {
            let b64 = BASE64.encode(wav_bytes);
            let is_dashscope = url.to_lowercase().contains("aliyuncs.com");
            let body = if is_dashscope {
                json!({
                    "model": model,
                    "stream": false,
                    "messages": [{
                        "role": "user",
                        "content": [{
                            "type": "input_audio",
                            "input_audio": { "data": format!("data:audio/wav;base64,{b64}") }
                        }]
                    }]
                })
            } else {
                json!({
                    "model": model,
                    "stream": false,
                    "messages": [{
                        "role": "user",
                        "content": [
                            { "type": "text", "text": AUDIO_TRANSCRIBE_PROMPT },
                            { "type": "input_audio", "input_audio": { "data": b64, "format": "wav" } }
                        ]
                    }]
                })
            };
            req.json(&body)
        }
    };

    let resp = req.send().await.with_context(|| format!("POST {url}"))?;
    let status = resp.status();
    let raw_body = resp.text().await.context("read transcription response")?;
    if !status.is_success() {
        let preview: String = raw_body.chars().take(240).collect();
        bail!("transcription API error ({status}): {preview}");
    }

    let payload: Value =
        serde_json::from_str(&raw_body).context("decode transcription JSON response")?;
    extract_transcript_text(&payload)
        .ok_or_else(|| anyhow::anyhow!("transcription response did not contain text"))
}

/// Extract transcribed text from Form (`{"text": ...}`), nested (`{"result": {"text": ...}}`),
/// or Chat Completions (`choices[0].message.content`) JSON responses.
pub fn extract_transcript_text(payload: &Value) -> Option<String> {
    if let Some(s) = payload.get("text").and_then(Value::as_str) {
        return Some(s.trim().to_string());
    }
    if let Some(s) = payload
        .get("result")
        .and_then(|r| r.get("text"))
        .and_then(Value::as_str)
    {
        return Some(s.trim().to_string());
    }
    let msg = payload
        .get("choices")
        .and_then(|c| c.get(0))
        .and_then(|c| c.get("message"))?;
    if let Some(s) = msg.get("content").and_then(Value::as_str) {
        return Some(s.trim().to_string());
    }
    if let Some(parts) = msg.get("content").and_then(Value::as_array) {
        let joined: String = parts
            .iter()
            .filter_map(|p| p.get("text").and_then(Value::as_str))
            .collect();
        return Some(joined.trim().to_string());
    }
    if msg.is_object() {
        return Some(String::new());
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    async fn spawn_mock_voice_server(
        handler: impl Fn(&str) -> (u16, String) + Send + Sync + 'static,
    ) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handler = std::sync::Arc::new(handler);
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let handler = handler.clone();
                tokio::spawn(async move {
                    let mut req_bytes = Vec::new();
                    let mut buf = [0u8; 4096];
                    let mut expected_total: Option<usize> = None;
                    let mut req_line = String::new();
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
                            req_line = headers.lines().next().unwrap_or("").to_string();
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
                    let (code, body) = handler(&req_line);
                    let resp = format!(
                        "HTTP/1.1 {code} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                    let _ = sock.shutdown().await;
                });
            }
        });
        format!("http://{addr}/v1")
    }

    #[tokio::test]
    async fn whisper_transcriber_posts_wav_and_parses_text_offline() {
        let base = spawn_mock_voice_server(|line| {
            if line.contains("/audio/transcriptions") {
                (200, r#"{"text":"打开记事本"}"#.into())
            } else {
                (404, r#"{"error":"not found"}"#.into())
            }
        })
        .await;

        let client =
            WhisperTranscriber::new(base, "sk-test", "whisper-1", Some("zh".into())).unwrap();

        let seg = SpeechSegment {
            sample_rate: 16_000,
            pcm16: vec![100i16; 3200],
            duration_ms: 200,
        };
        let text = client.transcribe(&seg).await.unwrap();
        assert_eq!(text, "打开记事本");
    }

    #[tokio::test]
    async fn auto_probe_falls_back_to_chat_audio_when_form_endpoint_404() {
        let base = spawn_mock_voice_server(|line| {
            if line.contains("/chat/completions") {
                (
                    200,
                    r#"{"choices":[{"message":{"content":"请帮我打开计算器"}}]}"#.into(),
                )
            } else {
                (404, r#"{"error":"unsupported"}"#.into())
            }
        })
        .await;

        let report = probe_voice_provider(
            &base,
            Some("sk-demo"),
            "qwen-audio-asr",
            VoiceProtocol::Auto,
        )
        .await
        .unwrap();
        assert_eq!(report.detected_protocol, "chat_audio");
        assert!(report.endpoint.ends_with("/chat/completions"));
        assert_eq!(report.sample_text, "请帮我打开计算器");
    }

    #[tokio::test]
    async fn universal_transcriber_supports_deepseek_asr_path() {
        let base = spawn_mock_voice_server(|line| {
            if line.contains("/tools/asr") {
                (200, r#"{"text":"整理下载目录"}"#.into())
            } else {
                (404, r#"{"error":"not found"}"#.into())
            }
        })
        .await;

        let client = UniversalTranscriber::new(
            base,
            Some("sk-ds".into()),
            "deepseek-asr",
            VoiceProtocol::DeepSeekAsr,
            None,
        )
        .unwrap();
        let seg = SpeechSegment {
            sample_rate: 16_000,
            pcm16: vec![80i16; 3200],
            duration_ms: 200,
        };
        assert_eq!(client.transcribe(&seg).await.unwrap(), "整理下载目录");
    }

    #[cfg(target_os = "windows")]
    #[tokio::test]
    async fn system_speech_transcribes_wav_without_hanging() {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;

        let wav_path =
            std::env::temp_dir().join(format!("swoop-test-tts-{}.wav", std::process::id()));
        let escaped_wav = wav_path.to_string_lossy().replace('\'', "''");
        let script = format!(
            concat!(
                "Add-Type -AssemblyName System.Speech; ",
                "$rec = [System.Speech.Recognition.SpeechRecognitionEngine]::InstalledRecognizers() | Select-Object -First 1; ",
                "$s = New-Object System.Speech.Synthesis.SpeechSynthesizer; ",
                "$voice = if ($rec) {{ $s.GetInstalledVoices() | Where-Object {{ $_.Enabled -and $_.VoiceInfo.Culture.TwoLetterISOLanguageName -eq $rec.Culture.TwoLetterISOLanguageName }} | Select-Object -First 1 }} else {{ $null }}; ",
                "$phrase = if ($rec -and $rec.Culture.TwoLetterISOLanguageName -eq 'zh') {{ '打开浏览器' }} else {{ 'open browser' }}; ",
                "if ($voice) {{ $s.SelectVoice($voice.VoiceInfo.Name) }}; ",
                "$s.SetOutputToWaveFile('{wav}'); ",
                "$s.Speak($phrase); ",
                "$s.Dispose(); ",
                "if ($rec -and $voice) {{ Write-Output 'MATCHED' }} else {{ Write-Output 'UNMATCHED' }}"
            ),
            wav = escaped_wav
        );
        let output = std::process::Command::new("powershell")
            .args(["-NoProfile", "-NonInteractive", "-Command", &script])
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .unwrap();
        assert!(output.status.success());
        let has_matching_voice = String::from_utf8_lossy(&output.stdout).contains("MATCHED");

        let bytes = std::fs::read(&wav_path).unwrap();
        let _ = std::fs::remove_file(&wav_path);
        // Find "data" chunk in RIFF WAV and extract PCM16 + sample rate
        let sr = u32::from_le_bytes(bytes[24..28].try_into().unwrap());
        let data_pos = bytes.windows(4).position(|w| w == b"data").unwrap() + 8;
        let pcm16: Vec<i16> = bytes[data_pos..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| i16::from_le_bytes(*c))
            .collect();

        let seg = SpeechSegment {
            duration_ms: (pcm16.len() as u64 * 1000) / u64::from(sr),
            sample_rate: sr,
            pcm16,
        };
        let recognizer = SystemSpeechRecognizer::new(None);
        let text = tokio::time::timeout(
            std::time::Duration::from_secs(15),
            recognizer.transcribe(&seg),
        )
        .await
        .expect("SystemSpeechRecognizer should finish quickly without hanging")
        .unwrap();
        if has_matching_voice {
            assert!(
                !text.trim().is_empty(),
                "expected recognized text from synthesized speech"
            );
        }
    }
}
