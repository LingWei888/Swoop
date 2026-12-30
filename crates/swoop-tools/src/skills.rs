//! Reusable declarative Skills / Workflows loaded from local TOML files or built-in templates.

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::path::{Path, PathBuf};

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
                "Prefer filesystem:list_dir and filesystem:search_files before clicking File Explorer.".into(),
                "Group files into Documents, Images, Archives, and Installers.".into(),
                "Never delete files without explicit human confirmation.".into(),
            ],
            preferred_tools: vec!["filesystem:list_dir".into(), "filesystem:search_files".into()],
            require_confirmation: true,
        },
        SkillDefinition {
            id: "file-lookup".into(),
            name: "Fast Local File Lookup".into(),
            description: "Locate and inspect user documents via sandboxed filesystem tools in 1 step.".into(),
            triggers: vec!["查找文件".into(), "找文件".into(), "查文件".into(), "find file".into(), "search file".into()],
            steps: vec![
                "Call invoke_tool filesystem:search_files or filesystem:list_dir directly instead of opening File Explorer.".into(),
                "Read relevant UTF-8 text files with filesystem:read_text when asked for file contents.".into(),
            ],
            preferred_tools: vec![
                "filesystem:search_files".into(),
                "filesystem:list_dir".into(),
                "filesystem:read_text".into(),
            ],
            require_confirmation: false,
        },
        SkillDefinition {
            id: "table-organizer".into(),
            name: "Structured Spreadsheet & CSV Organizer".into(),
            description: "Inspect, filter, and sort CSV/TSV tables deterministically without brittle cell clicking.".into(),
            triggers: vec!["整理表格".into(), "整理excel".into(), "整理 csv".into(), "csv".into(), "筛选表格".into(), "排序表格".into()],
            steps: vec![
                "Locate the CSV/TSV file using filesystem:search_files if the exact path is unknown.".into(),
                "Inspect columns and preview rows with table:inspect_csv.".into(),
                "Apply filtering or sorting cleanly into a new output file via table:filter_sort_csv.".into(),
            ],
            preferred_tools: vec!["table:inspect_csv".into(), "table:filter_sort_csv".into()],
            require_confirmation: false,
        },
        SkillDefinition {
            id: "browser-assist".into(),
            name: "Hybrid Browser + Vision Assistant".into(),
            description: "Open target URLs directly in the default browser and continue with vision or UIA.".into(),
            triggers: vec!["打开网页".into(), "打开网站".into(), "访问网站".into(), "open url".into()],
            steps: vec![
                "Call invoke_tool browser:open_url with the exact http/https URL instead of manually clicking the address bar.".into(),
                "Verify the loaded page visually before interacting further.".into(),
            ],
            preferred_tools: vec!["browser:open_url".into()],
            require_confirmation: false,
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
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) => {
            tracing::warn!(path = %dir.display(), %error, "could not read custom skills directory");
            return Ok(skills);
        }
    };
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                tracing::warn!(path = %dir.display(), %error, "could not read custom skill entry");
                continue;
            }
        };
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) == Some("toml") {
            let skill = std::fs::read_to_string(&path).and_then(|raw| {
                toml::from_str::<SkillDefinition>(&raw).map_err(std::io::Error::other)
            });
            let skill = match skill {
                Ok(skill) => skill,
                Err(error) => {
                    tracing::warn!(path = %path.display(), %error, "skipping invalid custom skill");
                    continue;
                }
            };
            skills.retain(|s| s.id != skill.id);
            skills.push(skill);
        }
    }
    Ok(skills)
}

/// Normalize a user-provided skill identifier into a safe ASCII filename slug (`[a-z0-9_-]`).
pub fn sanitize_skill_id(raw: &str) -> String {
    let mut out = String::new();
    let mut prev_sep = false;
    for ch in raw.trim().chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_sep = false;
        } else if (ch == '-' || ch == '_' || ch.is_whitespace()) && !out.is_empty() && !prev_sep {
            out.push('-');
            prev_sep = true;
        }
    }
    out.trim_matches('-').to_string()
}

/// Return the set of skill IDs currently defined by `.toml` files in `dir`.
pub fn custom_skill_ids(dir: impl AsRef<Path>) -> HashSet<String> {
    let mut ids = HashSet::new();
    let dir = dir.as_ref();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return ids;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) == Some("toml")
            && let Ok(raw) = std::fs::read_to_string(&path)
            && let Ok(skill) = toml::from_str::<SkillDefinition>(&raw)
        {
            ids.insert(skill.id);
        }
    }
    ids
}

/// Persist a custom (or built-in override) skill as `<id>.toml` inside `dir`.
pub fn save_custom_skill(dir: impl AsRef<Path>, skill: &SkillDefinition) -> Result<PathBuf> {
    let clean_id = sanitize_skill_id(&skill.id);
    if clean_id.is_empty() {
        bail!("skill id must contain ASCII letters or digits");
    }
    if skill.name.trim().is_empty() {
        bail!("skill name is required");
    }
    if skill.steps.is_empty() {
        bail!("at least one step is required");
    }

    let dir = dir.as_ref();
    std::fs::create_dir_all(dir)
        .with_context(|| format!("could not create skills directory {}", dir.display()))?;

    let mut normalized = skill.clone();
    normalized.id = clean_id.clone();
    normalized.name = normalized.name.trim().to_string();
    normalized.description = normalized.description.trim().to_string();
    normalized.triggers = normalized
        .triggers
        .into_iter()
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty())
        .collect();
    normalized.steps = normalized
        .steps
        .into_iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    normalized.preferred_tools = normalized
        .preferred_tools
        .into_iter()
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty())
        .collect();

    if normalized.steps.is_empty() {
        bail!("at least one non-empty step is required");
    }

    let target_path = dir.join(format!("{clean_id}.toml"));

    // Clean up any stale custom file under a different filename that holds the same skill ID.
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path != target_path
                && path.extension().and_then(|e| e.to_str()) == Some("toml")
                && let Ok(raw) = std::fs::read_to_string(&path)
                && let Ok(existing) = toml::from_str::<SkillDefinition>(&raw)
                && existing.id.eq_ignore_ascii_case(&clean_id)
            {
                let _ = std::fs::remove_file(&path);
            }
        }
    }

    let serialized =
        toml::to_string_pretty(&normalized).context("failed to serialize skill definition")?;
    std::fs::write(&target_path, serialized)
        .with_context(|| format!("failed to write skill file {}", target_path.display()))?;
    Ok(target_path)
}

/// Delete a custom `.toml` skill matching `id` from `dir`. Returns `true` if a file was removed.
pub fn delete_custom_skill(dir: impl AsRef<Path>, id: &str) -> Result<bool> {
    let dir = dir.as_ref();
    if !dir.exists() {
        return Ok(false);
    }
    let clean_id = sanitize_skill_id(id);
    let mut removed = false;

    if !clean_id.is_empty() {
        let direct = dir.join(format!("{clean_id}.toml"));
        if direct.exists() {
            std::fs::remove_file(&direct)
                .with_context(|| format!("failed to remove skill file {}", direct.display()))?;
            removed = true;
        }
    }

    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) == Some("toml")
                && let Ok(raw) = std::fs::read_to_string(&path)
                && let Ok(existing) = toml::from_str::<SkillDefinition>(&raw)
                && (existing.id.eq_ignore_ascii_case(id.trim())
                    || (!clean_id.is_empty() && existing.id.eq_ignore_ascii_case(&clean_id)))
            {
                std::fs::remove_file(&path)
                    .with_context(|| format!("failed to remove skill file {}", path.display()))?;
                removed = true;
            }
        }
    }

    Ok(removed)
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

    #[test]
    fn invalid_custom_skill_does_not_hide_builtin_skills() {
        let dir = std::env::temp_dir().join(format!(
            "swoop-skills-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("system clock should be available")
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("test skills directory should be created");
        std::fs::write(dir.join("broken.toml"), "this = [not valid toml")
            .expect("test skill file should be written");

        let skills = load_skills(&dir).expect("invalid custom skills should be skipped");

        assert_eq!(skills.len(), builtin_skills().len());
        assert!(skills.iter().any(|skill| skill.id == "meeting-notes"));
        std::fs::remove_dir_all(dir).expect("test skills directory should be removed");
    }

    #[test]
    fn saves_reloads_and_deletes_custom_skill() {
        let dir = std::env::temp_dir().join(format!(
            "swoop-skills-crud-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("system clock should be available")
                .as_nanos()
        ));
        let skill = SkillDefinition {
            id: "Daily Report!".into(),
            name: "Daily Report Helper".into(),
            description: "Compile daily standup notes.".into(),
            triggers: vec!["日报".into(), "daily report".into()],
            steps: vec![
                "Review completed tasks.".into(),
                "Summarize blockers.".into(),
            ],
            preferred_tools: vec!["filesystem:read_text".into()],
            require_confirmation: true,
        };
        let path = save_custom_skill(&dir, &skill).expect("custom skill should save");
        assert!(path.ends_with("daily-report.toml"));

        let custom_ids = custom_skill_ids(&dir);
        assert!(custom_ids.contains("daily-report"));

        let loaded = load_skills(&dir).expect("skills should reload");
        let saved = loaded
            .iter()
            .find(|s| s.id == "daily-report")
            .expect("saved custom skill should be present");
        assert_eq!(saved.name, "Daily Report Helper");
        assert!(saved.require_confirmation);
        assert_eq!(saved.preferred_tools, vec!["filesystem:read_text"]);

        let removed = delete_custom_skill(&dir, "daily-report").expect("delete should succeed");
        assert!(removed);
        assert!(!custom_skill_ids(&dir).contains("daily-report"));
        std::fs::remove_dir_all(dir).expect("test skills directory should be removed");
    }
}
