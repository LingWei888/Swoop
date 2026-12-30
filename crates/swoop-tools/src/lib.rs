//! GUI atomic actions, on-screen teaching annotations, MCP client runtime, and reusable Skills.

pub mod builtin;
pub mod mcp;
pub mod skills;

pub use builtin::{
    BrowserHelperProvider, RestrictedFilesystemProvider, StructuredTableProvider,
    register_core_builtin_tools,
};
pub use mcp::{
    HttpMcpClient, McpClientConfig, McpConnectionSpec, McpProbeSummary, McpRpcError, McpServerInfo,
    StdioMcpClient, ToolRegistry, connect_mcp_server, probe_mcp_server,
};
pub use skills::{
    SkillDefinition, builtin_skills, custom_skill_ids, delete_custom_skill, load_skills,
    match_skill, sanitize_skill_id, save_custom_skill,
};

use anyhow::Result;
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use swoop_vision::NormalizedPoint;

/// Mouse button kinds supported by the execution layer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MouseButton {
    Left,
    Right,
    Middle,
}

/// Unified action union emitted by models (GUI actions, visual annotations, and MCP tool calls).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AgentAction {
    Click {
        point: NormalizedPoint,
        button: MouseButton,
        #[serde(default)]
        double: bool,
    },
    /// Precision click on a small/dense control: Swoop extracts a 2× zoomed crop around `point`
    /// and confirms the exact center of `target` before sending the click.
    ZoomClick {
        point: NormalizedPoint,
        button: MouseButton,
        #[serde(default)]
        double: bool,
        target: String,
    },
    /// Move the pointer to hover over a coordinate without clicking (reveals hover-only menus/buttons).
    Move {
        point: NormalizedPoint,
    },
    Drag {
        from: NormalizedPoint,
        to: NormalizedPoint,
    },
    Scroll {
        point: NormalizedPoint,
        delta_x: i32,
        delta_y: i32,
    },
    TypeText {
        text: String,
    },
    PressHotkey {
        keys: Vec<String>,
    },
    /// Open or switch directly to a desktop application by name (e.g. "Notepad", "Calculator").
    OpenApp {
        app_name: String,
    },
    /// Request a high-resolution (full-detail) screenshot on the next planning turn when small text is unclear.
    LookCloser,
    Wait {
        millis: u64,
    },
    /// Highlight a UI target and show a teaching callout on the transparent overlay (no click).
    Annotate {
        point: NormalizedPoint,
        label: String,
        #[serde(default = "default_annotate_ms")]
        duration_ms: u64,
    },
    InvokeTool {
        server: String,
        tool_name: String,
        arguments: serde_json::Value,
    },
    /// Record a short working note for long multi-step tasks (preserved across history trimming).
    TakeNote {
        note: String,
    },
    /// Persist a lasting user preference across future sessions (never stores passwords/keys).
    Remember {
        preference: String,
    },
    Blocked {
        summary: String,
    },
    Finish {
        summary: String,
    },
}

fn default_annotate_ms() -> u64 {
    4000
}

/// Result returned after executing a tool or GUI action.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolOutput {
    pub success: bool,
    pub message: String,
    pub payload: Option<serde_json::Value>,
}

/// Metadata descriptor for an external (e.g. MCP) tool.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolDescriptor {
    pub server: String,
    pub name: String,
    pub description: String,
    pub input_schema: serde_json::Value,
}

/// Trait implemented by MCP clients or native tool bridges.
#[async_trait]
pub trait ToolProvider: Send + Sync {
    async fn list_tools(&self) -> Result<Vec<ToolDescriptor>>;
    async fn call_tool(&self, tool_name: &str, arguments: serde_json::Value) -> Result<ToolOutput>;
}
