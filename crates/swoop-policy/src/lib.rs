//! Deterministic local safety policy engine: app allow/deny lists, MCP/CLI tool guards,
//! risk classification, and budget/step circuit breakers.

use serde::{Deserialize, Serialize};
use swoop_tools::AgentAction;
use thiserror::Error;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RiskLevel {
    Low,
    Medium,
    High,
    Critical,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum PolicyDecision {
    Allow,
    RequireConfirmation { risk: RiskLevel, reason: String },
    Deny { reason: String },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PolicyConfig {
    /// Process names (lowercase) that Swoop is strictly forbidden from interacting with.
    pub denied_processes: Vec<String>,
    /// Optional strict allowlist of process names; when non-empty, only listed processes are allowed.
    #[serde(default)]
    pub allowed_processes: Vec<String>,
    /// Keywords in window titles that force explicit human confirmation.
    pub confirm_title_keywords: Vec<String>,
    /// Blocked MCP/CLI tool names (lowercase) that may never execute.
    #[serde(default)]
    pub denied_tools: Vec<String>,
    /// Substrings inside tool arguments (e.g. shell commands) that force human confirmation.
    #[serde(default = "default_dangerous_tool_patterns")]
    pub confirm_tool_patterns: Vec<String>,
    /// Hard spending limit per session in USD (None = unlimited).
    pub max_session_cost_usd: Option<f64>,
    /// Maximum action steps per task to prevent runaway loops.
    pub max_steps_per_task: u32,
}

fn default_dangerous_tool_patterns() -> Vec<String> {
    vec![
        "rm -rf".into(),
        "remove-item".into(),
        "del /f".into(),
        "format ".into(),
        "shutdown".into(),
        "drop table".into(),
        "git push --force".into(),
    ]
}

impl Default for PolicyConfig {
    fn default() -> Self {
        Self {
            denied_processes: vec![
                "1password.exe".into(),
                "bitwarden.exe".into(),
                "keepass.exe".into(),
            ],
            allowed_processes: Vec::new(),
            confirm_title_keywords: vec![
                "checkout".into(),
                "payment".into(),
                "付款".into(),
                "转账".into(),
                "删除".into(),
            ],
            denied_tools: Vec::new(),
            confirm_tool_patterns: default_dangerous_tool_patterns(),
            max_session_cost_usd: Some(2.0),
            max_steps_per_task: 30,
        }
    }
}

/// Runtime context of the active foreground window when evaluating an action.
#[derive(Debug, Clone, Default)]
pub struct ActionContext {
    pub foreground_process: Option<String>,
    pub foreground_title: Option<String>,
    pub step_index: u32,
    pub session_cost_usd: f64,
}

#[derive(Debug, Error)]
pub enum PolicyError {
    #[error("session budget exceeded: spent ${spent:.4} >= limit ${limit:.4}")]
    BudgetExceeded { spent: f64, limit: f64 },
    #[error("maximum step count reached: {steps}/{max_steps}")]
    MaxStepsExceeded { steps: u32, max_steps: u32 },
}

#[derive(Debug, Clone)]
pub struct PolicyEngine {
    config: PolicyConfig,
}

impl PolicyEngine {
    pub fn new(config: PolicyConfig) -> Self {
        Self { config }
    }

    pub fn config(&self) -> &PolicyConfig {
        &self.config
    }

    /// Check hard runtime limits (cost and step count) before planning or acting.
    pub fn check_limits(&self, ctx: &ActionContext) -> Result<(), PolicyError> {
        if let Some(limit) = self.config.max_session_cost_usd
            && ctx.session_cost_usd >= limit
        {
            return Err(PolicyError::BudgetExceeded {
                spent: ctx.session_cost_usd,
                limit,
            });
        }
        if ctx.step_index >= self.config.max_steps_per_task {
            return Err(PolicyError::MaxStepsExceeded {
                steps: ctx.step_index,
                max_steps: self.config.max_steps_per_task,
            });
        }
        Ok(())
    }

    /// Evaluate whether a proposed action may execute immediately, needs confirmation, or is denied.
    pub fn evaluate(&self, action: &AgentAction, ctx: &ActionContext) -> PolicyDecision {
        // Check the live recipient even for actions mediated by a tool.
        if let Some(proc_name) = &ctx.foreground_process {
            let lower = proc_name.to_lowercase();
            if self
                .config
                .denied_processes
                .iter()
                .any(|d| d.eq_ignore_ascii_case(&lower))
            {
                return PolicyDecision::Deny {
                    reason: format!("Process '{proc_name}' is blocked by safety policy"),
                };
            }
            if !self.config.allowed_processes.is_empty()
                && !self
                    .config
                    .allowed_processes
                    .iter()
                    .any(|a| a.eq_ignore_ascii_case(&lower))
            {
                return PolicyDecision::Deny {
                    reason: format!("Process '{proc_name}' is outside allowed process list"),
                };
            }
        }

        if let Some(title) = &ctx.foreground_title {
            let lower = title.to_lowercase();
            for kw in &self.config.confirm_title_keywords {
                if lower.contains(&kw.to_lowercase()) {
                    return PolicyDecision::RequireConfirmation {
                        risk: RiskLevel::High,
                        reason: format!("Foreground window matches sensitive keyword '{kw}'"),
                    };
                }
            }
        }

        if let AgentAction::InvokeTool {
            server,
            tool_name,
            arguments,
        } = action
        {
            let qualified = format!("{server}:{tool_name}").to_lowercase();
            let short = tool_name.to_lowercase();
            if self
                .config
                .denied_tools
                .iter()
                .any(|d| d.eq_ignore_ascii_case(&qualified) || d.eq_ignore_ascii_case(&short))
            {
                return PolicyDecision::Deny {
                    reason: format!("Tool '{server}:{tool_name}' is blocked by policy"),
                };
            }

            if short.contains("delete") || short.contains("remove") || short.contains("send") {
                return PolicyDecision::RequireConfirmation {
                    risk: RiskLevel::High,
                    reason: format!(
                        "High-impact MCP tool '{server}:{tool_name}' requires confirmation"
                    ),
                };
            }

            let serialized_args = arguments.to_string().to_lowercase();
            for pat in &self.config.confirm_tool_patterns {
                if serialized_args.contains(&pat.to_lowercase()) {
                    return PolicyDecision::RequireConfirmation {
                        risk: RiskLevel::Critical,
                        reason: format!(
                            "Tool '{server}:{tool_name}' arguments match destructive pattern '{pat}'"
                        ),
                    };
                }
            }
            return PolicyDecision::Allow;
        }

        match action {
            AgentAction::PressHotkey { keys } => {
                let has_delete = keys
                    .iter()
                    .any(|k| k.eq_ignore_ascii_case("delete") || k.eq_ignore_ascii_case("del"));
                let has_shift = keys.iter().any(|k| k.eq_ignore_ascii_case("shift"));
                let in_file_manager = ctx
                    .foreground_process
                    .as_deref()
                    .is_some_and(|p| p.eq_ignore_ascii_case("explorer.exe"));
                if has_delete && (has_shift || in_file_manager) {
                    PolicyDecision::RequireConfirmation {
                        risk: RiskLevel::High,
                        reason: if has_shift {
                            "Permanent Shift+Delete hotkey requires confirmation".into()
                        } else {
                            "Deleting files in File Explorer requires confirmation".into()
                        },
                    }
                } else {
                    PolicyDecision::Allow
                }
            }
            _ => PolicyDecision::Allow,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use swoop_tools::MouseButton;
    use swoop_vision::NormalizedPoint;

    #[test]
    fn denies_actions_targeting_password_manager() {
        let engine = PolicyEngine::new(PolicyConfig::default());
        let ctx = ActionContext {
            foreground_process: Some("1Password.exe".into()),
            ..Default::default()
        };
        let action = AgentAction::Click {
            point: NormalizedPoint { x: 0.5, y: 0.5 },
            button: MouseButton::Left,
            double: false,
        };
        assert!(matches!(
            engine.evaluate(&action, &ctx),
            PolicyDecision::Deny { .. }
        ));
    }

    #[test]
    fn requires_confirmation_on_payment_window() {
        let engine = PolicyEngine::new(PolicyConfig::default());
        let ctx = ActionContext {
            foreground_process: Some("chrome.exe".into()),
            foreground_title: Some("订单付款确认 - 商城".into()),
            ..Default::default()
        };
        let action = AgentAction::Click {
            point: NormalizedPoint { x: 0.5, y: 0.5 },
            button: MouseButton::Left,
            double: false,
        };
        assert!(matches!(
            engine.evaluate(&action, &ctx),
            PolicyDecision::RequireConfirmation {
                risk: RiskLevel::High,
                ..
            }
        ));
    }

    #[test]
    fn guards_destructive_mcp_tool_calls() {
        let engine = PolicyEngine::new(PolicyConfig::default());
        let ctx = ActionContext::default();

        let safe = AgentAction::InvokeTool {
            server: "filesystem".into(),
            tool_name: "list_dir".into(),
            arguments: serde_json::json!({ "path": "C:/Users" }),
        };
        assert_eq!(engine.evaluate(&safe, &ctx), PolicyDecision::Allow);

        let danger = AgentAction::InvokeTool {
            server: "shell".into(),
            tool_name: "run_cmd".into(),
            arguments: serde_json::json!({ "command": "rm -rf /important" }),
        };
        assert!(matches!(
            engine.evaluate(&danger, &ctx),
            PolicyDecision::RequireConfirmation {
                risk: RiskLevel::Critical,
                ..
            }
        ));
    }

    #[test]
    fn allows_plain_delete_in_editors_but_guards_shift_delete_and_explorer() {
        let engine = PolicyEngine::new(PolicyConfig::default());
        let plain_del = AgentAction::PressHotkey {
            keys: vec!["delete".into()],
        };
        let shift_del = AgentAction::PressHotkey {
            keys: vec!["shift".into(), "delete".into()],
        };

        let editor_ctx = ActionContext {
            foreground_process: Some("notepad.exe".into()),
            ..Default::default()
        };
        assert_eq!(
            engine.evaluate(&plain_del, &editor_ctx),
            PolicyDecision::Allow
        );
        assert!(matches!(
            engine.evaluate(&shift_del, &editor_ctx),
            PolicyDecision::RequireConfirmation { .. }
        ));

        let explorer_ctx = ActionContext {
            foreground_process: Some("explorer.exe".into()),
            ..Default::default()
        };
        assert!(matches!(
            engine.evaluate(&plain_del, &explorer_ctx),
            PolicyDecision::RequireConfirmation { .. }
        ));
    }
}
