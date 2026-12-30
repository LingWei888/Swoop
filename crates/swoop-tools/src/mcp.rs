//! Standard MCP (Model Context Protocol) JSON-RPC 2.0 client (Stdio & HTTP) and ToolRegistry.

use crate::{ToolDescriptor, ToolOutput, ToolProvider};
use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::fmt;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::Mutex;
use tracing::debug;

/// Default MCP protocol version advertised by Swoop during `initialize`.
pub const MCP_PROTOCOL_VERSION: &str = "2024-11-05";

const SUPPORTED_PROTOCOL_VERSIONS: &[&str] =
    &["2024-11-05", "2025-03-26", "2025-06-18", "2025-11-25"];
const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const DEFAULT_MAX_RESPONSE_BYTES: usize = 2 * 1024 * 1024;
const DEFAULT_MAX_TOOL_OUTPUT_BYTES: usize = 64 * 1024;
const MAX_ERROR_DATA_BYTES: usize = 2048;

/// Timeout and payload-protection settings for an MCP client.
#[derive(Debug, Clone)]
pub struct McpClientConfig {
    /// Per-call timeout applied to `initialize`, notifications, `tools/list`, and `tools/call`.
    pub request_timeout: Duration,
    /// Maximum wire payload bytes accepted for a single JSON-RPC response frame.
    pub max_response_bytes: usize,
    /// Maximum UTF-8 bytes preserved in a `tools/call` output message before truncation.
    pub max_tool_output_bytes: usize,
}

impl Default for McpClientConfig {
    fn default() -> Self {
        Self {
            request_timeout: DEFAULT_REQUEST_TIMEOUT,
            max_response_bytes: DEFAULT_MAX_RESPONSE_BYTES,
            max_tool_output_bytes: DEFAULT_MAX_TOOL_OUTPUT_BYTES,
        }
    }
}

/// Validated capabilities and identity negotiated during the MCP `initialize` handshake.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct McpServerInfo {
    pub protocol_version: String,
    pub server_name: Option<String>,
    pub server_version: Option<String>,
    pub supports_tools: bool,
    pub tools_list_changed: bool,
    pub capabilities: Value,
}

/// Structured JSON-RPC 2.0 error returned by an MCP server.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct McpRpcError {
    pub server: String,
    pub method: String,
    pub code: i64,
    pub message: String,
    #[serde(default)]
    pub data: Option<Value>,
}

impl McpRpcError {
    fn code_label(&self) -> &'static str {
        match self.code {
            -32700 => "Parse error",
            -32600 => "Invalid Request",
            -32601 => "Method not found",
            -32602 => "Invalid params",
            -32603 => "Internal error",
            -32099..=-32000 => "Server error",
            _ => "RPC error",
        }
    }
}

impl fmt::Display for McpRpcError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "MCP server '{}' method '{}' failed ({} {}): {}",
            self.server,
            self.method,
            self.code_label(),
            self.code,
            self.message
        )?;
        if let Some(data) = &self.data {
            let rendered = truncate_utf8(&data.to_string(), MAX_ERROR_DATA_BYTES);
            write!(f, " | data: {rendered}")?;
        }
        Ok(())
    }
}

impl std::error::Error for McpRpcError {}

fn initialize_params() -> Value {
    json!({
        "protocolVersion": MCP_PROTOCOL_VERSION,
        "capabilities": {},
        "clientInfo": {
            "name": "swoop",
            "version": env!("CARGO_PKG_VERSION")
        }
    })
}

fn validate_initialize_result(server_name: &str, result: &Value) -> Result<McpServerInfo> {
    let obj = result.as_object().with_context(|| {
        format!("MCP server '{server_name}' returned non-object initialize result")
    })?;

    let protocol_version = obj
        .get("protocolVersion")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .with_context(|| {
            format!("MCP server '{server_name}' initialize response missing 'protocolVersion'")
        })?;
    if !SUPPORTED_PROTOCOL_VERSIONS.contains(&protocol_version) {
        bail!(
            "MCP server '{server_name}' negotiated unsupported protocolVersion '{protocol_version}' (supported: {})",
            SUPPORTED_PROTOCOL_VERSIONS.join(", ")
        );
    }

    let capabilities = obj.get("capabilities").with_context(|| {
        format!("MCP server '{server_name}' initialize response missing 'capabilities'")
    })?;
    let cap_obj = capabilities.as_object().with_context(|| {
        format!("MCP server '{server_name}' returned non-object 'capabilities'")
    })?;

    let (supports_tools, tools_list_changed) = match cap_obj.get("tools") {
        None => (false, false),
        Some(Value::Object(tools_cap)) => (
            true,
            tools_cap
                .get("listChanged")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        ),
        Some(other) => {
            bail!(
                "MCP server '{server_name}' returned invalid capabilities.tools (expected object, got {other})"
            );
        }
    };

    let server_info_obj = obj.get("serverInfo").and_then(Value::as_object);
    let negotiated_name = server_info_obj
        .and_then(|s| s.get("name"))
        .and_then(Value::as_str)
        .map(ToString::to_string);
    let negotiated_version = server_info_obj
        .and_then(|s| s.get("version"))
        .and_then(Value::as_str)
        .map(ToString::to_string);

    Ok(McpServerInfo {
        protocol_version: protocol_version.to_string(),
        server_name: negotiated_name,
        server_version: negotiated_version,
        supports_tools,
        tools_list_changed,
        capabilities: capabilities.clone(),
    })
}

fn parse_rpc_error(server_name: &str, method: &str, err_val: &Value) -> McpRpcError {
    if let Some(obj) = err_val.as_object() {
        let code = obj.get("code").and_then(Value::as_i64).unwrap_or(-32000);
        let message = obj
            .get("message")
            .and_then(Value::as_str)
            .map(ToString::to_string)
            .unwrap_or_else(|| truncate_utf8(&err_val.to_string(), MAX_ERROR_DATA_BYTES));
        let data = obj.get("data").cloned().filter(|v| !v.is_null());
        McpRpcError {
            server: server_name.to_string(),
            method: method.to_string(),
            code,
            message,
            data,
        }
    } else {
        McpRpcError {
            server: server_name.to_string(),
            method: method.to_string(),
            code: -32000,
            message: truncate_utf8(&err_val.to_string(), MAX_ERROR_DATA_BYTES),
            data: None,
        }
    }
}

fn truncate_utf8(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    let mut end = max_bytes.min(s.len());
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    format!(
        "{}\n...[truncated: {} bytes exceeded {} byte limit]",
        &s[..end],
        s.len(),
        max_bytes
    )
}

/// Read one `\n`-delimited line from `reader` without allocating more than `max_bytes`.
/// Returns `Ok(None)` on EOF, or an error if the line exceeds `max_bytes` (after draining the
/// oversized line to keep stream framing aligned).
async fn read_bounded_line<R: AsyncRead + Unpin>(
    reader: &mut BufReader<R>,
    max_bytes: usize,
    server_name: &str,
) -> Result<Option<String>> {
    let cap = max_bytes.max(1);
    let mut buf = Vec::new();
    let mut oversized = false;

    loop {
        let available = reader
            .fill_buf()
            .await
            .context("read JSON-RPC response from MCP stdout")?;
        if available.is_empty() {
            if buf.is_empty() && !oversized {
                return Ok(None);
            }
            break;
        }
        let newline_pos = available.iter().position(|&b| b == b'\n');
        let take = newline_pos.map_or(available.len(), |idx| idx + 1);
        if !oversized {
            if buf.len().saturating_add(take) > cap {
                oversized = true;
                buf.clear();
            } else {
                buf.extend_from_slice(&available[..take]);
            }
        }
        reader.consume(take);
        if newline_pos.is_some() {
            break;
        }
    }

    if oversized {
        bail!("MCP server '{server_name}' response exceeded max_response_bytes ({cap} bytes)");
    }
    let line = String::from_utf8(buf)
        .with_context(|| format!("MCP server '{server_name}' returned non-UTF-8 stdout"))?;
    Ok(Some(line))
}

/// Build a Tokio stdio child command without flashing a console window on Windows.
fn build_stdio_command(program: &str, args: &[String]) -> Command {
    #[cfg(target_os = "windows")]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let prog_lower = program.trim().to_ascii_lowercase();
        let needs_cmd_shell = matches!(
            prog_lower.as_str(),
            "npx" | "npm" | "pnpm" | "yarn" | "bunx"
        ) || prog_lower.ends_with(".cmd")
            || prog_lower.ends_with(".bat");
        let mut cmd = if needs_cmd_shell {
            let mut c = Command::new("cmd.exe");
            c.arg("/C").arg(program).args(args);
            c
        } else {
            let mut c = Command::new(program);
            c.args(args);
            c
        };
        cmd.creation_flags(CREATE_NO_WINDOW);
        cmd
    }
    #[cfg(not(target_os = "windows"))]
    {
        let mut cmd = Command::new(program);
        cmd.args(args);
        cmd
    }
}

/// Transport-agnostic specification for connecting to an external MCP server.
#[derive(Debug, Clone)]
pub struct McpConnectionSpec {
    pub name: String,
    pub transport: String,
    pub command: String,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
    pub url: String,
    pub bearer_token: Option<String>,
    pub timeout_secs: u64,
}

/// Diagnostic summary returned by [`probe_mcp_server`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpProbeSummary {
    pub server_name: String,
    pub protocol_version: String,
    pub server_title: String,
    pub tool_names: Vec<String>,
    pub latency_ms: u64,
}

/// Connect to an external Stdio or HTTP MCP server and complete the standard initialization handshake.
pub async fn connect_mcp_server(spec: &McpConnectionSpec) -> Result<Arc<dyn ToolProvider>> {
    let cfg = McpClientConfig {
        request_timeout: Duration::from_secs(spec.timeout_secs.clamp(3, 120)),
        ..McpClientConfig::default()
    };
    match spec.transport.trim().to_ascii_lowercase().as_str() {
        "http" | "https" => {
            anyhow::ensure!(
                !spec.url.trim().is_empty(),
                "HTTP MCP server '{}' has an empty URL",
                spec.name
            );
            let client = HttpMcpClient::with_config(
                spec.name.clone(),
                spec.url.trim().to_string(),
                spec.bearer_token.clone(),
                cfg,
            )?;
            client.initialize().await?;
            Ok(Arc::new(client))
        }
        "stdio" | "" => {
            anyhow::ensure!(
                !spec.command.trim().is_empty(),
                "Stdio MCP server '{}' has an empty command",
                spec.name
            );
            let client = StdioMcpClient::spawn_with_env_and_config(
                spec.name.clone(),
                spec.command.trim(),
                &spec.args,
                &spec.env,
                cfg,
            )
            .await?;
            Ok(Arc::new(client))
        }
        other => bail!(
            "unsupported MCP transport '{other}' for server '{}'",
            spec.name
        ),
    }
}

/// Connect to an MCP server, execute `initialize` + `tools/list`, and return discovered tools & latency.
pub async fn probe_mcp_server(spec: &McpConnectionSpec) -> Result<McpProbeSummary> {
    let started = std::time::Instant::now();
    let cfg = McpClientConfig {
        request_timeout: Duration::from_secs(spec.timeout_secs.clamp(3, 120)),
        ..McpClientConfig::default()
    };
    let (info, tools) = match spec.transport.trim().to_ascii_lowercase().as_str() {
        "http" | "https" => {
            let client = HttpMcpClient::with_config(
                spec.name.clone(),
                spec.url.trim().to_string(),
                spec.bearer_token.clone(),
                cfg,
            )?;
            let info = client.initialize().await?;
            let tools = client.list_tools().await?;
            (info, tools)
        }
        "stdio" | "" => {
            let client = StdioMcpClient::spawn_with_env_and_config(
                spec.name.clone(),
                spec.command.trim(),
                &spec.args,
                &spec.env,
                cfg,
            )
            .await?;
            let info = client.server_info().clone();
            let tools = client.list_tools().await?;
            (info, tools)
        }
        other => bail!(
            "unsupported MCP transport '{other}' for server '{}'",
            spec.name
        ),
    };
    let server_title = match (&info.server_name, &info.server_version) {
        (Some(n), Some(v)) => format!("{n} {v}"),
        (Some(n), None) => n.clone(),
        _ => spec.name.clone(),
    };
    Ok(McpProbeSummary {
        server_name: spec.name.clone(),
        protocol_version: info.protocol_version,
        server_title,
        tool_names: tools.into_iter().map(|t| t.name).collect(),
        latency_ms: started.elapsed().as_millis() as u64,
    })
}

/// JSON-RPC 2.0 MCP client speaking over a spawned child process's stdin/stdout.
pub struct StdioMcpClient {
    server_name: String,
    config: McpClientConfig,
    server_info: McpServerInfo,
    next_id: AtomicU64,
    io: Mutex<StdioIo>,
}

struct StdioIo {
    _child: Option<Child>,
    stdin: Box<dyn AsyncWrite + Unpin + Send>,
    stdout: BufReader<Box<dyn AsyncRead + Unpin + Send>>,
}

impl StdioMcpClient {
    /// Spawn an MCP server process and perform the full MCP lifecycle handshake
    /// (`initialize` -> capability validation -> `notifications/initialized`).
    pub async fn spawn(
        server_name: impl Into<String>,
        program: &str,
        args: &[String],
    ) -> Result<Self> {
        Self::spawn_with_config(server_name, program, args, McpClientConfig::default()).await
    }

    /// Spawn an MCP server process with explicit timeout and response-size settings.
    pub async fn spawn_with_config(
        server_name: impl Into<String>,
        program: &str,
        args: &[String],
        config: McpClientConfig,
    ) -> Result<Self> {
        Self::spawn_with_env_and_config(server_name, program, args, &[], config).await
    }

    /// Spawn an MCP server process with custom environment variables, timeout/size limits,
    /// and zero console window flashing on Windows.
    pub async fn spawn_with_env_and_config(
        server_name: impl Into<String>,
        program: &str,
        args: &[String],
        env: &[(String, String)],
        config: McpClientConfig,
    ) -> Result<Self> {
        let server_name = server_name.into();
        let mut cmd = build_stdio_command(program, args);
        for (k, v) in env {
            cmd.env(k, v);
        }
        let mut child = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .with_context(|| format!("spawn MCP server '{server_name}' ({program})"))?;

        let stdin = child.stdin.take().context("MCP child missing stdin")?;
        let stdout = child.stdout.take().context("MCP child missing stdout")?;

        Self::connect_io(
            server_name,
            Some(child),
            Box::new(stdin),
            Box::new(stdout),
            config,
        )
        .await
    }

    /// Connect an MCP client over arbitrary async streams (useful for embedded transports and
    /// deterministic mock tests) and execute the full initialization handshake.
    pub async fn from_streams<W, R>(
        server_name: impl Into<String>,
        stdin: W,
        stdout: R,
        config: McpClientConfig,
    ) -> Result<Self>
    where
        W: AsyncWrite + Unpin + Send + 'static,
        R: AsyncRead + Unpin + Send + 'static,
    {
        Self::connect_io(
            server_name.into(),
            None,
            Box::new(stdin),
            Box::new(stdout),
            config,
        )
        .await
    }

    async fn connect_io(
        server_name: String,
        child: Option<Child>,
        stdin: Box<dyn AsyncWrite + Unpin + Send>,
        stdout: Box<dyn AsyncRead + Unpin + Send>,
        config: McpClientConfig,
    ) -> Result<Self> {
        let mut client = Self {
            server_name,
            config,
            server_info: McpServerInfo {
                protocol_version: String::new(),
                server_name: None,
                server_version: None,
                supports_tools: false,
                tools_list_changed: false,
                capabilities: Value::Null,
            },
            next_id: AtomicU64::new(1),
            io: Mutex::new(StdioIo {
                _child: child,
                stdin,
                stdout: BufReader::new(stdout),
            }),
        };

        let init_result = client.rpc("initialize", initialize_params()).await?;
        let validated = validate_initialize_result(&client.server_name, &init_result)?;
        client
            .notify("notifications/initialized", json!({}))
            .await?;
        client.server_info = validated;
        Ok(client)
    }

    /// Return the negotiated MCP server info and validated capabilities.
    pub fn server_info(&self) -> &McpServerInfo {
        &self.server_info
    }

    async fn notify(&self, method: &str, params: Value) -> Result<()> {
        let req = json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        });
        let mut line = serde_json::to_string(&req)?;
        line.push('\n');

        let server_name = self.server_name.clone();
        let timeout_dur = self.config.request_timeout;
        tokio::time::timeout(timeout_dur, async {
            let mut io = self.io.lock().await;
            io.stdin
                .write_all(line.as_bytes())
                .await
                .context("write JSON-RPC notification to MCP stdin")?;
            io.stdin.flush().await?;
            Ok::<(), anyhow::Error>(())
        })
        .await
        .map_err(|_| {
            anyhow::anyhow!(
                "MCP server '{server_name}' notification '{method}' timed out after {:?}",
                timeout_dur
            )
        })?
    }

    async fn rpc(&self, method: &str, params: Value) -> Result<Value> {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let req = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        let mut line = serde_json::to_string(&req)?;
        line.push('\n');

        let server_name = self.server_name.clone();
        let timeout_dur = self.config.request_timeout;
        let max_bytes = self.config.max_response_bytes;

        tokio::time::timeout(timeout_dur, async {
            let mut io = self.io.lock().await;
            io.stdin
                .write_all(line.as_bytes())
                .await
                .context("write JSON-RPC request to MCP stdin")?;
            io.stdin.flush().await?;

            loop {
                let Some(resp_line) =
                    read_bounded_line(&mut io.stdout, max_bytes, &server_name).await?
                else {
                    bail!("MCP server '{server_name}' closed stdout unexpectedly");
                };
                let trimmed = resp_line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let resp: Value = serde_json::from_str(trimmed).with_context(|| {
                    format!(
                        "invalid JSON-RPC from '{}': {}",
                        server_name,
                        truncate_utf8(trimmed, 256)
                    )
                })?;

                // Skip unsolicited server-to-client JSON-RPC notifications (no "id" field).
                if resp.get("id").is_none() && resp.get("method").is_some() {
                    debug!(
                        server = %server_name,
                        notification = ?resp.get("method"),
                        "ignoring asynchronous MCP server notification"
                    );
                    continue;
                }

                let expected_id = json!(id);
                if let Some(resp_id) = resp.get("id")
                    && resp_id != &expected_id
                    && !resp_id.is_null()
                {
                    bail!(
                        "MCP server '{server_name}' returned mismatched JSON-RPC id (expected {id}, got {resp_id})"
                    );
                }

                if let Some(err) = resp.get("error")
                    && !err.is_null()
                {
                    return Err(anyhow::Error::new(parse_rpc_error(
                        &server_name,
                        method,
                        err,
                    )));
                }
                return Ok(resp.get("result").cloned().unwrap_or(Value::Null));
            }
        })
        .await
        .map_err(|_| {
            anyhow::anyhow!(
                "MCP server '{server_name}' RPC '{method}' timed out after {:?}",
                timeout_dur
            )
        })?
    }
}

#[async_trait]
impl ToolProvider for StdioMcpClient {
    async fn list_tools(&self) -> Result<Vec<ToolDescriptor>> {
        if !self.server_info.supports_tools {
            return Ok(Vec::new());
        }
        let result = self.rpc("tools/list", json!({})).await?;
        Ok(parse_mcp_tool_list(&self.server_name, &result))
    }

    async fn call_tool(&self, tool_name: &str, arguments: Value) -> Result<ToolOutput> {
        if !self.server_info.supports_tools {
            bail!(
                "MCP server '{}' does not advertise 'tools' capability",
                self.server_name
            );
        }
        let result = self
            .rpc(
                "tools/call",
                json!({
                    "name": tool_name,
                    "arguments": arguments,
                }),
            )
            .await?;
        Ok(parse_mcp_tool_output_with_limit(
            &result,
            self.config.max_tool_output_bytes,
        ))
    }
}

struct HttpSessionState {
    server_info: Option<McpServerInfo>,
    session_id: Option<String>,
}

/// JSON-RPC 2.0 MCP client communicating with a remote or local HTTP MCP endpoint.
pub struct HttpMcpClient {
    server_name: String,
    endpoint: String,
    auth_bearer: Option<String>,
    config: McpClientConfig,
    next_id: AtomicU64,
    client: Client,
    session: Mutex<HttpSessionState>,
}

impl HttpMcpClient {
    pub fn new(
        server_name: impl Into<String>,
        endpoint: impl Into<String>,
        auth_bearer: Option<String>,
    ) -> Result<Self> {
        Self::with_config(
            server_name,
            endpoint,
            auth_bearer,
            McpClientConfig::default(),
        )
    }

    pub fn with_config(
        server_name: impl Into<String>,
        endpoint: impl Into<String>,
        auth_bearer: Option<String>,
        config: McpClientConfig,
    ) -> Result<Self> {
        let client = Client::builder()
            .timeout(config.request_timeout)
            .build()
            .context("build HTTP MCP client")?;
        Ok(Self {
            server_name: server_name.into(),
            endpoint: endpoint.into(),
            auth_bearer,
            config,
            next_id: AtomicU64::new(1),
            client,
            session: Mutex::new(HttpSessionState {
                server_info: None,
                session_id: None,
            }),
        })
    }

    /// Perform (or reuse) the standard MCP HTTP handshake:
    /// `initialize` -> validate server capabilities -> `notifications/initialized`.
    pub async fn initialize(&self) -> Result<McpServerInfo> {
        let mut state = self.session.lock().await;
        if let Some(info) = &state.server_info {
            return Ok(info.clone());
        }

        let (init_result, session_id) = self
            .rpc_raw("initialize", initialize_params(), None)
            .await?;
        let validated = validate_initialize_result(&self.server_name, &init_result)?;
        self.notify_raw(
            "notifications/initialized",
            json!({}),
            session_id.as_deref(),
        )
        .await?;

        state.session_id = session_id;
        state.server_info = Some(validated.clone());
        Ok(validated)
    }

    /// Return the negotiated MCP server info if the handshake has completed.
    pub async fn server_info(&self) -> Option<McpServerInfo> {
        self.session.lock().await.server_info.clone()
    }

    async fn current_session_id(&self) -> Option<String> {
        self.session.lock().await.session_id.clone()
    }

    async fn read_bounded_http_body(&self, mut resp: reqwest::Response) -> Result<Vec<u8>> {
        let cap = self.config.max_response_bytes.max(1);
        let mut bytes = Vec::new();
        while let Some(chunk) = resp.chunk().await.context("read MCP HTTP response body")? {
            if bytes.len().saturating_add(chunk.len()) > cap {
                bail!(
                    "MCP server '{}' HTTP response exceeded max_response_bytes ({cap} bytes)",
                    self.server_name
                );
            }
            bytes.extend_from_slice(&chunk);
        }
        Ok(bytes)
    }

    async fn notify_raw(
        &self,
        method: &str,
        params: Value,
        session_id: Option<&str>,
    ) -> Result<()> {
        let body = json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        });
        let timeout_dur = self.config.request_timeout;

        tokio::time::timeout(timeout_dur, async {
            let mut req = self
                .client
                .post(&self.endpoint)
                .header("Accept", "application/json, text/event-stream")
                .json(&body);
            if let Some(tok) = &self.auth_bearer {
                req = req.bearer_auth(tok);
            }
            if let Some(sid) = session_id {
                req = req.header("Mcp-Session-Id", sid);
            }
            let resp = req.send().await.with_context(|| {
                format!("POST MCP notification {} -> {}", method, self.endpoint)
            })?;
            let status = resp.status();
            let raw = self.read_bounded_http_body(resp).await?;
            if !status.is_success() {
                let text = String::from_utf8_lossy(&raw);
                if let Ok(val) = serde_json::from_str::<Value>(text.trim())
                    && let Some(err) = val.get("error")
                    && !err.is_null()
                {
                    return Err(anyhow::Error::new(parse_rpc_error(
                        &self.server_name,
                        method,
                        err,
                    )));
                }
                bail!(
                    "MCP HTTP notification '{method}' error ({status}) from '{}': {}",
                    self.server_name,
                    truncate_utf8(text.trim(), MAX_ERROR_DATA_BYTES)
                );
            }
            // Notifications commonly return 202/204 with empty body; if JSON is returned, check for error.
            let text = String::from_utf8_lossy(&raw);
            if !text.trim().is_empty()
                && let Ok(val) = serde_json::from_str::<Value>(text.trim())
                && let Some(err) = val.get("error")
                && !err.is_null()
            {
                return Err(anyhow::Error::new(parse_rpc_error(
                    &self.server_name,
                    method,
                    err,
                )));
            }
            Ok(())
        })
        .await
        .map_err(|_| {
            anyhow::anyhow!(
                "MCP server '{}' HTTP notification '{method}' timed out after {:?}",
                self.server_name,
                timeout_dur
            )
        })?
    }

    async fn rpc_raw(
        &self,
        method: &str,
        params: Value,
        session_id: Option<&str>,
    ) -> Result<(Value, Option<String>)> {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let body = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        let timeout_dur = self.config.request_timeout;

        tokio::time::timeout(timeout_dur, async {
            let mut req = self
                .client
                .post(&self.endpoint)
                .header("Accept", "application/json, text/event-stream")
                .json(&body);
            if let Some(tok) = &self.auth_bearer {
                req = req.bearer_auth(tok);
            }
            if let Some(sid) = session_id {
                req = req.header("Mcp-Session-Id", sid);
            }
            let resp = req
                .send()
                .await
                .with_context(|| format!("POST MCP {}", self.endpoint))?;
            let status = resp.status();
            let content_type = resp
                .headers()
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .to_lowercase();
            let resp_session_id = resp
                .headers()
                .get("mcp-session-id")
                .and_then(|v| v.to_str().ok())
                .map(ToString::to_string);
            let raw = self.read_bounded_http_body(resp).await?;
            let text = String::from_utf8_lossy(&raw);

            let payload: Value = if content_type.contains("text/event-stream") {
                parse_sse_json_rpc(&text, id).with_context(|| {
                    format!("decode MCP SSE JSON-RPC from '{}'", self.server_name)
                })?
            } else {
                match serde_json::from_str(text.trim()) {
                    Ok(v) => v,
                    Err(parse_err) => {
                        if !status.is_success() {
                            bail!(
                                "MCP HTTP error ({status}) from '{}': {}",
                                self.server_name,
                                truncate_utf8(text.trim(), MAX_ERROR_DATA_BYTES)
                            );
                        }
                        return Err(anyhow::Error::new(parse_err)).with_context(|| {
                            format!(
                                "decode MCP HTTP JSON from '{}': {}",
                                self.server_name,
                                truncate_utf8(text.trim(), 256)
                            )
                        });
                    }
                }
            };

            if let Some(err) = payload.get("error")
                && !err.is_null()
            {
                return Err(anyhow::Error::new(parse_rpc_error(
                    &self.server_name,
                    method,
                    err,
                )));
            }
            if !status.is_success() {
                bail!(
                    "MCP HTTP error ({status}) from '{}': {}",
                    self.server_name,
                    truncate_utf8(&payload.to_string(), MAX_ERROR_DATA_BYTES)
                );
            }
            Ok((
                payload.get("result").cloned().unwrap_or(Value::Null),
                resp_session_id,
            ))
        })
        .await
        .map_err(|_| {
            anyhow::anyhow!(
                "MCP server '{}' HTTP RPC '{method}' timed out after {:?}",
                self.server_name,
                timeout_dur
            )
        })?
    }
}

fn parse_sse_json_rpc(sse: &str, expected_id: u64) -> Result<Value> {
    let expected = json!(expected_id);
    let mut fallback: Option<Value> = None;
    for line in sse.lines() {
        let Some(data) = line.strip_prefix("data:") else {
            continue;
        };
        let trimmed = data.trim();
        if trimmed.is_empty() || trimmed == "[DONE]" {
            continue;
        }
        if let Ok(val) = serde_json::from_str::<Value>(trimmed) {
            if val.get("id") == Some(&expected) {
                return Ok(val);
            }
            if val.get("result").is_some() || val.get("error").is_some() {
                fallback = Some(val);
            }
        }
    }
    fallback.context("SSE response did not contain a JSON-RPC payload")
}

#[async_trait]
impl ToolProvider for HttpMcpClient {
    async fn list_tools(&self) -> Result<Vec<ToolDescriptor>> {
        let info = self.initialize().await?;
        if !info.supports_tools {
            return Ok(Vec::new());
        }
        let sid = self.current_session_id().await;
        let (result, _) = self
            .rpc_raw("tools/list", json!({}), sid.as_deref())
            .await?;
        Ok(parse_mcp_tool_list(&self.server_name, &result))
    }

    async fn call_tool(&self, tool_name: &str, arguments: Value) -> Result<ToolOutput> {
        let info = self.initialize().await?;
        if !info.supports_tools {
            bail!(
                "MCP server '{}' does not advertise 'tools' capability",
                self.server_name
            );
        }
        let sid = self.current_session_id().await;
        let (result, _) = self
            .rpc_raw(
                "tools/call",
                json!({
                    "name": tool_name,
                    "arguments": arguments,
                }),
                sid.as_deref(),
            )
            .await?;
        Ok(parse_mcp_tool_output_with_limit(
            &result,
            self.config.max_tool_output_bytes,
        ))
    }
}

fn parse_mcp_tool_list(server: &str, result: &Value) -> Vec<ToolDescriptor> {
    result
        .get("tools")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|item| {
                    let name = item.get("name").and_then(Value::as_str)?.to_string();
                    let description = item
                        .get("description")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    let input_schema = item
                        .get("inputSchema")
                        .cloned()
                        .unwrap_or_else(|| json!({ "type": "object" }));
                    Some(ToolDescriptor {
                        server: server.to_string(),
                        name,
                        description,
                        input_schema,
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

fn parse_mcp_tool_output_with_limit(result: &Value, max_output_bytes: usize) -> ToolOutput {
    let is_error = result
        .get("isError")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let raw_text = result
        .get("content")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|c| c.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_else(|| result.to_string());

    let truncated = raw_text.len() > max_output_bytes;
    let message = truncate_utf8(&raw_text, max_output_bytes);
    let payload = if truncated || result.to_string().len() > max_output_bytes {
        Some(json!({
            "truncated": true,
            "original_bytes": raw_text.len(),
            "max_bytes": max_output_bytes,
            "isError": is_error,
        }))
    } else {
        Some(result.clone())
    };

    ToolOutput {
        success: !is_error,
        message,
        payload,
    }
}

/// Central registry aggregating MCP servers and native local tool providers for hybrid execution.
#[derive(Default)]
pub struct ToolRegistry {
    providers: HashMap<String, Arc<dyn ToolProvider>>,
}

impl ToolRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register(&mut self, server: impl Into<String>, provider: Arc<dyn ToolProvider>) {
        self.providers.insert(server.into(), provider);
    }

    pub fn server_names(&self) -> Vec<String> {
        let mut names: Vec<String> = self.providers.keys().cloned().collect();
        names.sort();
        names
    }

    pub async fn list_all_tools(&self) -> Vec<ToolDescriptor> {
        let mut all = Vec::new();
        for provider in self.providers.values() {
            if let Ok(tools) = provider.list_tools().await {
                all.extend(tools);
            }
        }
        all
    }

    pub async fn invoke(
        &self,
        server: &str,
        tool_name: &str,
        arguments: Value,
    ) -> Result<ToolOutput> {
        let provider = self
            .providers
            .get(server)
            .with_context(|| format!("MCP/tool server '{server}' is not registered"))?;
        provider.call_tool(tool_name, arguments).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex as StdMutex;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    async fn read_http_request(sock: &mut tokio::net::TcpStream) -> (String, Value) {
        let mut buf = Vec::new();
        let mut tmp = [0u8; 4096];
        let header_end = loop {
            let n = sock.read(&mut tmp).await.unwrap_or(0);
            if n == 0 {
                break buf.len();
            }
            buf.extend_from_slice(&tmp[..n]);
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break pos + 4;
            }
        };
        let headers = String::from_utf8_lossy(&buf[..header_end]).to_string();
        let content_len = headers
            .lines()
            .find_map(|l| {
                let (k, v) = l.split_once(':')?;
                k.eq_ignore_ascii_case("content-length")
                    .then(|| v.trim().parse::<usize>().ok())
                    .flatten()
            })
            .unwrap_or(0);
        while buf.len() < header_end + content_len {
            let n = sock.read(&mut tmp).await.unwrap_or(0);
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&tmp[..n]);
        }
        let body_bytes = &buf[header_end..(header_end + content_len).min(buf.len())];
        let body = serde_json::from_slice(body_bytes).unwrap_or(Value::Null);
        (headers, body)
    }

    #[tokio::test]
    async fn http_mcp_client_performs_full_handshake_lists_and_calls_tools() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let seen_methods = Arc::new(StdMutex::new(Vec::<String>::new()));
        let seen_session_ids = Arc::new(StdMutex::new(Vec::<Option<String>>::new()));
        let methods_bg = seen_methods.clone();
        let sessions_bg = seen_session_ids.clone();

        tokio::spawn(async move {
            for _ in 0..4 {
                let (mut sock, _) = listener.accept().await.unwrap();
                let (headers, req) = read_http_request(&mut sock).await;
                let method = req
                    .get("method")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let id = req.get("id").cloned();
                let sid = headers.lines().find_map(|l| {
                    let (k, v) = l.split_once(':')?;
                    k.eq_ignore_ascii_case("mcp-session-id")
                        .then(|| v.trim().to_string())
                });
                methods_bg.lock().unwrap().push(method.clone());
                sessions_bg.lock().unwrap().push(sid);

                let resp = match method.as_str() {
                    "initialize" => {
                        assert_eq!(
                            req["params"]["protocolVersion"],
                            json!(MCP_PROTOCOL_VERSION)
                        );
                        assert_eq!(req["params"]["clientInfo"]["name"], json!("swoop"));
                        let body = json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "protocolVersion": MCP_PROTOCOL_VERSION,
                                "capabilities": { "tools": { "listChanged": false } },
                                "serverInfo": { "name": "mock-notes", "version": "1.0.0" }
                            }
                        })
                        .to_string();
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nMcp-Session-Id: sess-42\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        )
                    }
                    "notifications/initialized" => {
                        // Standard JSON-RPC notification must not carry an id.
                        assert!(id.is_none());
                        "HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                            .to_string()
                    }
                    "tools/list" => {
                        let body = json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "tools": [{
                                    "name": "read_notes",
                                    "description": "Read local notes",
                                    "inputSchema": { "type": "object" }
                                }]
                            }
                        })
                        .to_string();
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        )
                    }
                    "tools/call" => {
                        let body = json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "isError": false,
                                "content": [{ "type": "text", "text": "Meeting at 3pm" }]
                            }
                        })
                        .to_string();
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        )
                    }
                    other => panic!("unexpected MCP method: {other}"),
                };
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });

        let client =
            Arc::new(HttpMcpClient::new("notes", format!("http://{addr}/mcp"), None).unwrap());
        let mut registry = ToolRegistry::new();
        registry.register("notes", client.clone());

        let tools = registry.list_all_tools().await;
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].name, "read_notes");

        let out = registry
            .invoke("notes", "read_notes", json!({}))
            .await
            .unwrap();
        assert!(out.success);
        assert_eq!(out.message, "Meeting at 3pm");

        let info = client.server_info().await.expect("server_info populated");
        assert_eq!(info.protocol_version, MCP_PROTOCOL_VERSION);
        assert_eq!(info.server_name.as_deref(), Some("mock-notes"));
        assert!(info.supports_tools);

        // Verify strict MCP lifecycle sequence and Mcp-Session-Id propagation.
        assert_eq!(
            *seen_methods.lock().unwrap(),
            vec![
                "initialize",
                "notifications/initialized",
                "tools/list",
                "tools/call"
            ]
        );
        assert_eq!(
            *seen_session_ids.lock().unwrap(),
            vec![
                None,
                Some("sess-42".into()),
                Some("sess-42".into()),
                Some("sess-42".into())
            ]
        );
    }

    #[tokio::test]
    async fn stdio_mcp_client_performs_full_handshake_and_skips_server_notifications() {
        let (client_in, server_in) = tokio::io::duplex(8192);
        let (server_out, client_out) = tokio::io::duplex(8192);
        let seen_methods = Arc::new(StdMutex::new(Vec::<String>::new()));
        let seen_bg = seen_methods.clone();

        tokio::spawn(async move {
            let mut reader = BufReader::new(server_in);
            let mut writer = server_out;
            let mut line = String::new();

            loop {
                line.clear();
                let n = reader.read_line(&mut line).await.unwrap_or(0);
                if n == 0 {
                    break;
                }
                let req: Value = serde_json::from_str(line.trim()).unwrap();
                let method = req["method"].as_str().unwrap_or("").to_string();
                let id = req.get("id").cloned();
                seen_bg.lock().unwrap().push(method.clone());

                match method.as_str() {
                    "initialize" => {
                        let resp = json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "protocolVersion": MCP_PROTOCOL_VERSION,
                                "capabilities": { "tools": {} },
                                "serverInfo": { "name": "stdio-mock", "version": "0.2.0" }
                            }
                        });
                        let _ = writer.write_all(format!("{}\n", resp).as_bytes()).await;
                    }
                    "notifications/initialized" => {
                        assert!(id.is_none());
                    }
                    "tools/list" => {
                        // Emit an asynchronous server notification before the actual response.
                        let log_notif = json!({
                            "jsonrpc": "2.0",
                            "method": "notifications/message",
                            "params": { "level": "info", "data": "ready" }
                        });
                        let resp = json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "tools": [{
                                    "name": "ping",
                                    "description": "Ping tool",
                                    "inputSchema": { "type": "object" }
                                }]
                            }
                        });
                        let _ = writer
                            .write_all(format!("{}\n{}\n", log_notif, resp).as_bytes())
                            .await;
                    }
                    "tools/call" => {
                        let resp = json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "isError": false,
                                "content": [{ "type": "text", "text": "pong" }]
                            }
                        });
                        let _ = writer.write_all(format!("{}\n", resp).as_bytes()).await;
                    }
                    other => panic!("unexpected stdio method: {other}"),
                }
                let _ = writer.flush().await;
            }
        });

        let client = StdioMcpClient::from_streams(
            "stdio-test",
            client_in,
            client_out,
            McpClientConfig::default(),
        )
        .await
        .unwrap();

        assert!(client.server_info().supports_tools);
        let tools = client.list_tools().await.unwrap();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].name, "ping");

        let out = client.call_tool("ping", json!({})).await.unwrap();
        assert!(out.success);
        assert_eq!(out.message, "pong");

        assert_eq!(
            *seen_methods.lock().unwrap(),
            vec![
                "initialize",
                "notifications/initialized",
                "tools/list",
                "tools/call"
            ]
        );
    }

    #[tokio::test]
    async fn rejects_unsupported_protocol_version_and_handles_no_tools_capability() {
        // 1. Unsupported protocolVersion fails handshake.
        let (client_in, server_in) = tokio::io::duplex(4096);
        let (server_out, client_out) = tokio::io::duplex(4096);
        tokio::spawn(async move {
            let mut reader = BufReader::new(server_in);
            let mut writer = server_out;
            let mut line = String::new();
            let _ = reader.read_line(&mut line).await;
            let resp = json!({
                "jsonrpc": "2.0",
                "id": 1,
                "result": {
                    "protocolVersion": "1999-01-01",
                    "capabilities": { "tools": {} }
                }
            });
            let _ = writer.write_all(format!("{}\n", resp).as_bytes()).await;
            let _ = writer.flush().await;
        });

        let err = StdioMcpClient::from_streams(
            "bad-ver",
            client_in,
            client_out,
            McpClientConfig::default(),
        )
        .await
        .err()
        .expect("should reject unsupported protocolVersion");
        assert!(err.to_string().contains("unsupported protocolVersion"));

        // 2. Server without `capabilities.tools` completes handshake and returns empty tool list.
        let (client_in, server_in) = tokio::io::duplex(4096);
        let (server_out, client_out) = tokio::io::duplex(4096);
        tokio::spawn(async move {
            let mut reader = BufReader::new(server_in);
            let mut writer = server_out;
            let mut line = String::new();
            let _ = reader.read_line(&mut line).await;
            let resp = json!({
                "jsonrpc": "2.0",
                "id": 1,
                "result": {
                    "protocolVersion": MCP_PROTOCOL_VERSION,
                    "capabilities": { "resources": {} }
                }
            });
            let _ = writer.write_all(format!("{}\n", resp).as_bytes()).await;
            let _ = writer.flush().await;
            line.clear();
            let _ = reader.read_line(&mut line).await; // notifications/initialized
        });

        let client = StdioMcpClient::from_streams(
            "res-only",
            client_in,
            client_out,
            McpClientConfig::default(),
        )
        .await
        .unwrap();
        assert!(!client.server_info().supports_tools);
        assert!(client.list_tools().await.unwrap().is_empty());
        assert!(client.call_tool("any", json!({})).await.is_err());
    }

    #[tokio::test]
    async fn enforces_timeout_structured_rpc_errors_and_response_truncation() {
        // 1. Timeout protection against stalled MCP server.
        let (client_in, _server_in_stalled) = tokio::io::duplex(4096);
        let (_server_out_stalled, client_out) = tokio::io::duplex(4096);
        let fast_cfg = McpClientConfig {
            request_timeout: Duration::from_millis(60),
            max_response_bytes: 1024,
            max_tool_output_bytes: 32,
        };
        let timeout_err =
            StdioMcpClient::from_streams("stalled", client_in, client_out, fast_cfg.clone())
                .await
                .err()
                .expect("stalled server must time out");
        assert!(timeout_err.to_string().contains("timed out"));

        // 2. Structured JSON-RPC error parsing + tool output UTF-8 truncation + raw response limit.
        let (client_in, server_in) = tokio::io::duplex(16384);
        let (server_out, client_out) = tokio::io::duplex(16384);
        tokio::spawn(async move {
            let mut reader = BufReader::new(server_in);
            let mut writer = server_out;
            let mut line = String::new();
            while reader.read_line(&mut line).await.unwrap_or(0) > 0 {
                let req: Value = serde_json::from_str(line.trim()).unwrap();
                let method = req["method"].as_str().unwrap_or("");
                let id = req.get("id").cloned();
                match method {
                    "initialize" => {
                        let resp = json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "protocolVersion": MCP_PROTOCOL_VERSION,
                                "capabilities": { "tools": {} }
                            }
                        });
                        let _ = writer.write_all(format!("{}\n", resp).as_bytes()).await;
                    }
                    "notifications/initialized" => {}
                    "tools/call" => {
                        let tool = req["params"]["name"].as_str().unwrap_or("");
                        let resp = match tool {
                            "bad_params" => json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "error": {
                                    "code": -32602,
                                    "message": "missing required field",
                                    "data": { "field": "query" }
                                }
                            }),
                            "huge_text" => json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": {
                                    "isError": false,
                                    "content": [{ "type": "text", "text": "你好世界".repeat(20) }]
                                }
                            }),
                            "oversized_wire" => json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": {
                                    "isError": false,
                                    "content": [{ "type": "text", "text": "X".repeat(2048) }]
                                }
                            }),
                            _ => unreachable!(),
                        };
                        let _ = writer.write_all(format!("{}\n", resp).as_bytes()).await;
                    }
                    _ => {}
                }
                let _ = writer.flush().await;
                line.clear();
            }
        });

        let client = StdioMcpClient::from_streams("guard-test", client_in, client_out, fast_cfg)
            .await
            .unwrap();

        // Structured JSON-RPC error check.
        let rpc_err = client.call_tool("bad_params", json!({})).await.unwrap_err();
        let parsed = rpc_err
            .downcast_ref::<McpRpcError>()
            .expect("error should downcast to McpRpcError");
        assert_eq!(parsed.code, -32602);
        assert_eq!(parsed.message, "missing required field");
        assert_eq!(parsed.data, Some(json!({ "field": "query" })));

        // Tool output UTF-8 truncation protection check.
        let truncated = client.call_tool("huge_text", json!({})).await.unwrap();
        assert!(truncated.success);
        assert!(truncated.message.contains("...[truncated:"));
        assert_eq!(
            truncated.payload.as_ref().and_then(|p| p.get("truncated")),
            Some(&json!(true))
        );

        // Wire-level max_response_bytes protection check.
        let wire_err = client
            .call_tool("oversized_wire", json!({}))
            .await
            .unwrap_err();
        assert!(wire_err.to_string().contains("max_response_bytes"));
    }

    #[tokio::test]
    async fn http_mcp_client_enforces_timeout_and_max_response_bytes() {
        let timeout_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let timeout_addr = timeout_listener.local_addr().unwrap();
        tokio::spawn(async move {
            if let Ok((_sock, _)) = timeout_listener.accept().await {
                tokio::time::sleep(Duration::from_millis(300)).await;
            }
        });

        let size_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let size_addr = size_listener.local_addr().unwrap();
        tokio::spawn(async move {
            if let Ok((mut sock, _)) = size_listener.accept().await {
                let _ = read_http_request(&mut sock).await;
                let huge = "A".repeat(4096);
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    huge.len(),
                    huge
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });

        let cfg = McpClientConfig {
            request_timeout: Duration::from_millis(80),
            max_response_bytes: 512,
            max_tool_output_bytes: 128,
        };
        let timeout_client = HttpMcpClient::with_config(
            "http-timeout",
            format!("http://{timeout_addr}/mcp"),
            None,
            cfg.clone(),
        )
        .unwrap();
        let timeout_err = timeout_client.initialize().await.unwrap_err();
        let msg = timeout_err.to_string();
        assert!(
            msg.contains("timed out") || msg.contains("POST MCP"),
            "unexpected timeout error: {msg}"
        );

        let size_client = HttpMcpClient::with_config(
            "http-oversized",
            format!("http://{size_addr}/mcp"),
            None,
            cfg,
        )
        .unwrap();
        let size_err = size_client.initialize().await.unwrap_err();
        assert!(
            size_err.to_string().contains("max_response_bytes"),
            "unexpected size error: {size_err}"
        );
    }
}
