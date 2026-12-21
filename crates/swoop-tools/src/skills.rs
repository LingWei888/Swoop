//! Reusable declarative Skills / Workflows loaded from local TOML files or built-in templates.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::path::Path;

/// A reusable desktop workflow / Skill combining natural-language SOP steps with safety bounds.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SkillDefinition {
    pub id: String,
    pub name: String,
    pub description: String,
    /// Keywords or phrases that suggest this skill for a user request.
    #[serde(default)]
    pub triggers: Vec<String>,
    /// Ordered SOP guidance injected into the operator prompt when this skill activates.
    pub steps: Vec<String>,
    /// Optional MCP servers / tools preferred by this workflow.
    #[serde(default)]
    pub preferred_tools: Vec<String>,
    /// Whether this workflow should require confirmation before final submission steps.
    #[serde(default)]
    pub require_confirmation: bool,
}

impl SkillDefinition {
    /// Render this skill into concise prompt instructions appended to the user request.
    pub fn to_prompt_block(&self) -> String {
        let mut out = format!("Active Skill: {} ({})\nSteps:\n", self.name, self.id);
        for (idx, step) in self.steps.iter().enumerate() {
            out.push_str(&format!("  {}. {}\n", idx + 1, step));
        }
        if !self.preferred_tools.is_empty() {
            out.push_str(&format!(
                "Preferred MCP tools: {}\n",
                self.preferred_tools.join(", ")
            ));
        }
        out
    }
}

/// Built-in starter skills available out of the box.
pub fn builtin_skills() -> Vec<SkillDefinition> {
    vec![
        SkillDefinition {
            id: "meeting-notes".into(),
            name: "Meeting Notes Organizer".into(),
            description: "Draft and structure clean meeting notes in Notepad or an editor.".into(),
            triggers: vec!["会议".into(), "纪要".into(), "meeting notes".into()],
            steps: vec![
                "Focus the active editor or open Notepad.".into(),
                "Format sections: Date, Attendees, Decisions, Action Items.".into(),
                "Summarize clearly and save only when asked.".into(),
            ],
            preferred_tools: vec!["filesystem".into()],
            require_confirmation: false,
        },
        SkillDefinition {
            id: "downloads-tidy".into(),
            name: "Downloads Folder Organizer".into(),
            description: "Group downloaded files by type without deleting any files.".into(),
            triggers: vec!["整理下载".into(), "downloads".into(), "tidy files".into()],
            steps: vec![
                "Prefer filesystem MCP tool if connected; otherwise use File Explorer.".into(),
                "Group files into Documents, Images, Archives, and Installers.".into(),
                "Never delete files without explicit human confirmation.".into(),
            ],
            preferred_tools: vec!["filesystem".into()],
            require_confirmation: true,
        },
    ]
}

/// Load custom `.toml` skill definitions from `dir`, merged with built-in starter skills.
pub fn load_skills(dir: impl AsRef<Path>) -> Result<Vec<SkillDefinition>> {
    let mut skills = builtin_skills();
    let dir = dir.as_ref();
    if !dir.exists() {
        return Ok(skills);
    }
    for entry in
        std::fs::read_dir(dir).with_context(|| format!("read skills dir {}", dir.display()))?
    {
        let entry = entry?;
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) == Some("toml") {
            let raw = std::fs::read_to_string(&path)?;
            let skill: SkillDefinition = toml::from_str(&raw)
                .with_context(|| format!("parse skill file {}", path.display()))?;
            skills.retain(|s| s.id != skill.id);
            skills.push(skill);
        }
    }
    Ok(skills)
}

/// Find the best matching skill for a user instruction based on trigger keywords.
pub fn match_skill<'a>(
    skills: &'a [SkillDefinition],
    instruction: &str,
) -> Option<&'a SkillDefinition> {
    let lower = instruction.to_lowercase();
    skills.iter().find(|skill| {
        skill
            .triggers
            .iter()
            .any(|t| lower.contains(&t.to_lowercase()))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_builtin_skill_and_renders_prompt_block() {
        let skills = builtin_skills();
        let matched = match_skill(&skills, "帮我整理今天的会议纪要").expect("should match");
        assert_eq!(matched.id, "meeting-notes");
        let block = matched.to_prompt_block();
        assert!(block.contains("Meeting Notes Organizer"));
        assert!(block.contains("1. "));
    }
}
