//! Standard MCP (Model Context Protocol) JSON-RPC 2.0 client (Stdio & HTTP) and ToolRegistry.

use crate::{ToolDescriptor, ToolOutput, ToolProvider};
use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use reqwest::Client;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::Mutex;

/// JSON-RPC 2.0 MCP client speaking over a spawned child process's stdin/stdout.
pub struct StdioMcpClient {
    server_name: String,
    next_id: AtomicU64,
    io: Mutex<StdioIo>,
}

struct StdioIo {
    _child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
}

impl StdioMcpClient {
    /// Spawn an MCP server process and perform the MCP `initialize` handshake.
    pub async fn spawn(
        server_name: impl Into<String>,
        program: &str,
        args: &[String],
    ) -> Result<Self> {
        let server_name = server_name.into();
        let mut child = Command::new(program)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .with_context(|| format!("spawn MCP server '{server_name}' ({program})"))?;

        let stdin = child.stdin.take().context("MCP child missing stdin")?;
        let stdout = child.stdout.take().context("MCP child missing stdout")?;

        let client = Self {
            server_name,
            next_id: AtomicU64::new(1),
            io: Mutex::new(StdioIo {
                _child: child,
                stdin,
                stdout: BufReader::new(stdout),
            }),
        };

        // Perform standard MCP JSON-RPC initialize handshake.
        let _ = client
            .rpc(
                "initialize",
                json!({
                    "protocolVersion": "2024-11-05",
                    "capabilities": {},
                    "clientInfo": { "name": "swoop", "version": env!("CARGO_PKG_VERSION") }
                }),
            )
            .await?;

        Ok(client)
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

        let mut io = self.io.lock().await;
        io.stdin
            .write_all(line.as_bytes())
            .await
            .context("write JSON-RPC request to MCP stdin")?;
        io.stdin.flush().await?;

        let mut resp_line = String::new();
        let n = io
            .stdout
            .read_line(&mut resp_line)
            .await
            .context("read JSON-RPC response from MCP stdout")?;
        if n == 0 {
            bail!(
                "MCP server '{}' closed stdout unexpectedly",
                self.server_name
            );
        }
        let resp: Value = serde_json::from_str(resp_line.trim()).with_context(|| {
            format!("invalid JSON-RPC from '{}': {resp_line}", self.server_name)
        })?;
        if let Some(err) = resp.get("error") {
            bail!("MCP server '{}' error: {err}", self.server_name);
        }
        Ok(resp.get("result").cloned().unwrap_or(Value::Null))
    }
}

#[async_trait]
impl ToolProvider for StdioMcpClient {
    async fn list_tools(&self) -> Result<Vec<ToolDescriptor>> {
        let result = self.rpc("tools/list", json!({})).await?;
        Ok(parse_mcp_tool_list(&self.server_name, &result))
    }

    async fn call_tool(&self, tool_name: &str, arguments: Value) -> Result<ToolOutput> {
        let result = self
            .rpc(
                "tools/call",
                json!({
                    "name": tool_name,
                    "arguments": arguments,
                }),
            )
            .await?;
        Ok(parse_mcp_tool_output(&result))
    }
}

/// JSON-RPC 2.0 MCP client communicating with a remote or local HTTP MCP endpoint.
pub struct HttpMcpClient {
    server_name: String,
    endpoint: String,
    auth_bearer: Option<String>,
    next_id: AtomicU64,
    client: Client,
}

impl HttpMcpClient {
    pub fn new(
        server_name: impl Into<String>,
        endpoint: impl Into<String>,
        auth_bearer: Option<String>,
    ) -> Result<Self> {
        let client = Client::builder()
            .timeout(Duration::from_secs(30))
            .build()
            .context("build HTTP MCP client")?;
        Ok(Self {
            server_name: server_name.into(),
            endpoint: endpoint.into(),
            auth_bearer,
            next_id: AtomicU64::new(1),
            client,
        })
    }

    async fn rpc(&self, method: &str, params: Value) -> Result<Value> {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let body = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        let mut req = self.client.post(&self.endpoint).json(&body);
        if let Some(tok) = &self.auth_bearer {
            req = req.bearer_auth(tok);
        }
        let resp = req
            .send()
            .await
            .with_context(|| format!("POST MCP {}", self.endpoint))?;
        let status = resp.status();
        let payload: Value = resp.json().await.context("decode MCP HTTP JSON")?;
        if !status.is_success() {
            bail!("MCP HTTP error ({status}): {payload}");
        }
        if let Some(err) = payload.get("error") {
            bail!("MCP server '{}' error: {err}", self.server_name);
        }
        Ok(payload.get("result").cloned().unwrap_or(Value::Null))
    }
}

#[async_trait]
impl ToolProvider for HttpMcpClient {
    async fn list_tools(&self) -> Result<Vec<ToolDescriptor>> {
        let result = self.rpc("tools/list", json!({})).await?;
        Ok(parse_mcp_tool_list(&self.server_name, &result))
    }

    async fn call_tool(&self, tool_name: &str, arguments: Value) -> Result<ToolOutput> {
        let result = self
            .rpc(
                "tools/call",
                json!({
                    "name": tool_name,
                    "arguments": arguments,
                }),
            )
            .await?;
        Ok(parse_mcp_tool_output(&result))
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

fn parse_mcp_tool_output(result: &Value) -> ToolOutput {
    let is_error = result
        .get("isError")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let text = result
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

    ToolOutput {
        success: !is_error,
        message: text,
        payload: Some(result.clone()),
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
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn http_mcp_client_lists_and_calls_tools_via_registry() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        tokio::spawn(async move {
            for _ in 0..2 {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = [0u8; 4096];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let body = if req.contains("tools/list") {
                    json!({
                        "jsonrpc": "2.0",
                        "id": 1,
                        "result": {
                            "tools": [{
                                "name": "read_notes",
                                "description": "Read local notes",
                                "inputSchema": { "type": "object" }
                            }]
                        }
                    })
                    .to_string()
                } else {
                    json!({
                        "jsonrpc": "2.0",
                        "id": 2,
                        "result": {
                            "isError": false,
                            "content": [{ "type": "text", "text": "Meeting at 3pm" }]
                        }
                    })
                    .to_string()
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });

        let client =
            Arc::new(HttpMcpClient::new("notes", format!("http://{addr}/mcp"), None).unwrap());
        let mut registry = ToolRegistry::new();
        registry.register("notes", client);

        let tools = registry.list_all_tools().await;
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].name, "read_notes");

        let out = registry
            .invoke("notes", "read_notes", json!({}))
            .await
            .unwrap();
        assert!(out.success);
        assert_eq!(out.message, "Meeting at 3pm");
    }
}
