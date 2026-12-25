//! Built-in deterministic local tools (sandboxed filesystem, structured CSV/table processor,
//! and safe browser URL launcher) registered into [`ToolRegistry`] so Swoop can solve common
//! office and lookup tasks in 1 reliable step instead of multi-turn GUI clicking.

use crate::{ToolDescriptor, ToolOutput, ToolProvider, ToolRegistry};
use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use serde_json::{Value, json};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

/// Register all cross-platform built-in safe local tool providers (`filesystem`, `table`, `browser`).
pub fn register_core_builtin_tools(registry: &mut ToolRegistry) {
    let root = default_user_root();
    registry.register(
        "filesystem",
        Arc::new(RestrictedFilesystemProvider::new(root.clone())),
    );
    registry.register("table", Arc::new(StructuredTableProvider::new(root)));
    registry.register("browser", Arc::new(BrowserHelperProvider));
}

fn default_user_root() -> PathBuf {
    std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")))
}

/// Resolve and validate a user-supplied path inside `allowed_root`, blocking traversal outside
/// the sandbox and blocking access to sensitive credential folders.
fn resolve_sandboxed_path(allowed_root: &Path, raw: Option<&str>) -> Result<PathBuf> {
    let base = std::fs::canonicalize(allowed_root).unwrap_or_else(|_| allowed_root.to_path_buf());
    let candidate = match raw.map(str::trim).filter(|s| !s.is_empty()) {
        None => base.clone(),
        Some(p) => {
            let expanded =
                if let Some(rest) = p.strip_prefix("~/").or_else(|| p.strip_prefix("~\\")) {
                    base.join(rest)
                } else if p == "~" {
                    base.clone()
                } else {
                    let pb = PathBuf::from(p);
                    if pb.is_absolute() { pb } else { base.join(pb) }
                };
            normalize_lexical(&expanded)
        }
    };

    let check_path = if candidate.exists() {
        std::fs::canonicalize(&candidate).unwrap_or(candidate)
    } else if let Some(parent) = candidate.parent() {
        let canon_parent = std::fs::canonicalize(parent).unwrap_or_else(|_| parent.to_path_buf());
        match candidate.file_name() {
            Some(name) => canon_parent.join(name),
            None => canon_parent,
        }
    } else {
        candidate
    };

    if !check_path.starts_with(&base) {
        bail!(
            "Path '{}' is outside allowed user workspace '{}'",
            check_path.display(),
            base.display()
        );
    }

    let lower = check_path.to_string_lossy().to_lowercase();
    for blocked in [
        "\\.ssh",
        "/.ssh",
        "\\.aws",
        "/.aws",
        "\\.swoop\\vault",
        "/.swoop/vault",
        "\\appdata\\roaming\\microsoft\\protect",
        "\\appdata\\local\\google\\chrome\\user data",
    ] {
        if lower.contains(blocked) {
            bail!(
                "Access to sensitive directory '{}' is blocked by safety sandbox",
                check_path.display()
            );
        }
    }

    Ok(check_path)
}

fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Sandboxed read-only local filesystem query provider (`filesystem:*`).
pub struct RestrictedFilesystemProvider {
    allowed_root: PathBuf,
}

impl RestrictedFilesystemProvider {
    pub fn new(allowed_root: PathBuf) -> Self {
        Self { allowed_root }
    }
}

#[async_trait]
impl ToolProvider for RestrictedFilesystemProvider {
    async fn list_tools(&self) -> Result<Vec<ToolDescriptor>> {
        Ok(vec![
            ToolDescriptor {
                server: "filesystem".into(),
                name: "list_dir".into(),
                description: "List files and subdirectories in a user folder (e.g. Desktop, Downloads, Documents)".into(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "path": { "type": "string", "description": "Directory path (relative to user home or absolute within home)" },
                        "max_entries": { "type": "integer", "default": 50 }
                    }
                }),
            },
            ToolDescriptor {
                server: "filesystem".into(),
                name: "search_files".into(),
                description: "Search files by filename substring or extension within a user directory".into(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "root": { "type": "string" },
                        "query": { "type": "string" },
                        "extension": { "type": "string" },
                        "max_results": { "type": "integer", "default": 30 }
                    },
                    "required": ["query"]
                }),
            },
            ToolDescriptor {
                server: "filesystem".into(),
                name: "read_text".into(),
                description: "Read a UTF-8 text/markdown/json/log file safely (up to 12KB)".into(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "path": { "type": "string" },
                        "max_chars": { "type": "integer", "default": 8000 }
                    },
                    "required": ["path"]
                }),
            },
        ])
    }

    async fn call_tool(&self, tool_name: &str, arguments: Value) -> Result<ToolOutput> {
        match tool_name {
            "list_dir" => {
                let raw_path = arguments.get("path").and_then(Value::as_str);
                let max_entries = arguments
                    .get("max_entries")
                    .and_then(Value::as_u64)
                    .unwrap_or(50)
                    .clamp(1, 200) as usize;
                let dir = resolve_sandboxed_path(&self.allowed_root, raw_path)?;
                let mut entries = Vec::new();
                for item in std::fs::read_dir(&dir)
                    .with_context(|| format!("read_dir {}", dir.display()))?
                {
                    let Ok(entry) = item else { continue };
                    let meta = entry.metadata().ok();
                    let is_dir = meta.as_ref().is_some_and(|m| m.is_dir());
                    let size = meta.as_ref().map(|m| m.len()).unwrap_or(0);
                    let name = entry.file_name().to_string_lossy().to_string();
                    entries.push(json!({
                        "name": name,
                        "kind": if is_dir { "dir" } else { "file" },
                        "bytes": size
                    }));
                    if entries.len() >= max_entries {
                        break;
                    }
                }
                entries.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
                let summary = format!(
                    "Listed {} item(s) in {}: {}",
                    entries.len(),
                    dir.display(),
                    entries
                        .iter()
                        .take(20)
                        .filter_map(|e| {
                            let n = e["name"].as_str()?;
                            let k = e["kind"].as_str()?;
                            Some(if k == "dir" {
                                format!("{n}/")
                            } else {
                                n.to_string()
                            })
                        })
                        .collect::<Vec<_>>()
                        .join(", ")
                );
                Ok(ToolOutput {
                    success: true,
                    message: summary,
                    payload: Some(json!({ "dir": dir.display().to_string(), "entries": entries })),
                })
            }
            "search_files" => {
                let root = resolve_sandboxed_path(
                    &self.allowed_root,
                    arguments.get("root").and_then(Value::as_str),
                )?;
                let query = arguments
                    .get("query")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_lowercase();
                let ext_filter = arguments
                    .get("extension")
                    .and_then(Value::as_str)
                    .map(|e| e.trim().trim_start_matches('.').to_lowercase())
                    .filter(|e| !e.is_empty());
                let max_results = arguments
                    .get("max_results")
                    .and_then(Value::as_u64)
                    .unwrap_or(30)
                    .clamp(1, 100) as usize;

                let mut matches = Vec::new();
                walk_search(
                    &root,
                    0,
                    5,
                    &query,
                    ext_filter.as_deref(),
                    max_results,
                    &mut matches,
                );
                let message = if matches.is_empty() {
                    format!(
                        "No files matching '{}' found under {}",
                        query,
                        root.display()
                    )
                } else {
                    format!(
                        "Found {} matching file(s) under {}:\n{}",
                        matches.len(),
                        root.display(),
                        matches.join("\n")
                    )
                };
                Ok(ToolOutput {
                    success: true,
                    message,
                    payload: Some(json!({ "matches": matches })),
                })
            }
            "read_text" => {
                let path = resolve_sandboxed_path(
                    &self.allowed_root,
                    Some(
                        arguments
                            .get("path")
                            .and_then(Value::as_str)
                            .context("read_text missing 'path'")?,
                    ),
                )?;
                let max_chars = arguments
                    .get("max_chars")
                    .and_then(Value::as_u64)
                    .unwrap_or(8000)
                    .clamp(256, 16_000) as usize;
                let raw = std::fs::read_to_string(&path)
                    .with_context(|| format!("read UTF-8 text from {}", path.display()))?;
                let truncated: String = raw.chars().take(max_chars).collect();
                let was_cut = raw.chars().count() > max_chars;
                Ok(ToolOutput {
                    success: true,
                    message: if was_cut {
                        format!("{truncated}\n...[truncated]")
                    } else {
                        truncated
                    },
                    payload: Some(json!({
                        "path": path.display().to_string(),
                        "truncated": was_cut
                    })),
                })
            }
            other => bail!("unknown filesystem tool '{other}'"),
        }
    }
}

fn walk_search(
    dir: &Path,
    depth: usize,
    max_depth: usize,
    query: &str,
    ext: Option<&str>,
    limit: usize,
    out: &mut Vec<String>,
) {
    if depth > max_depth || out.len() >= limit {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        if out.len() >= limit {
            break;
        }
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().to_string();
        let lower = name.to_lowercase();
        if path.is_dir() {
            if matches!(
                lower.as_str(),
                ".git" | "node_modules" | "target" | "appdata" | "$recycle.bin" | ".cache"
            ) {
                continue;
            }
            walk_search(&path, depth + 1, max_depth, query, ext, limit, out);
        } else {
            let name_ok = query.is_empty() || lower.contains(query);
            let ext_ok = ext.is_none_or(|wanted| {
                path.extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|actual| actual.eq_ignore_ascii_case(wanted))
            });
            if name_ok && ext_ok {
                out.push(path.display().to_string());
            }
        }
    }
}

/// Structured CSV/TSV inspection, filtering, and sorting provider (`table:*`).
pub struct StructuredTableProvider {
    allowed_root: PathBuf,
}

impl StructuredTableProvider {
    pub fn new(allowed_root: PathBuf) -> Self {
        Self { allowed_root }
    }
}

#[async_trait]
impl ToolProvider for StructuredTableProvider {
    async fn list_tools(&self) -> Result<Vec<ToolDescriptor>> {
        Ok(vec![
            ToolDescriptor {
                server: "table".into(),
                name: "inspect_csv".into(),
                description:
                    "Inspect headers, row count, and preview rows of a CSV/TSV spreadsheet file"
                        .into(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "path": { "type": "string" },
                        "max_rows": { "type": "integer", "default": 15 }
                    },
                    "required": ["path"]
                }),
            },
            ToolDescriptor {
                server: "table".into(),
                name: "filter_sort_csv".into(),
                description:
                    "Filter and/or sort a CSV file by column name and save to a new output CSV path"
                        .into(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "path": { "type": "string" },
                        "output_path": { "type": "string" },
                        "filter_column": { "type": "string" },
                        "filter_contains": { "type": "string" },
                        "sort_column": { "type": "string" },
                        "descending": { "type": "boolean", "default": false }
                    },
                    "required": ["path", "output_path"]
                }),
            },
        ])
    }

    async fn call_tool(&self, tool_name: &str, arguments: Value) -> Result<ToolOutput> {
        match tool_name {
            "inspect_csv" => {
                let path = resolve_sandboxed_path(
                    &self.allowed_root,
                    Some(
                        arguments
                            .get("path")
                            .and_then(Value::as_str)
                            .context("inspect_csv missing 'path'")?,
                    ),
                )?;
                let max_rows = arguments
                    .get("max_rows")
                    .and_then(Value::as_u64)
                    .unwrap_or(15)
                    .clamp(1, 50) as usize;
                let raw = std::fs::read_to_string(&path)
                    .with_context(|| format!("read CSV {}", path.display()))?;
                let delim = detect_delimiter(&raw);
                let rows = parse_delimited_rows(&raw, delim);
                let headers = rows.first().cloned().unwrap_or_default();
                let data_rows = rows.len().saturating_sub(1);
                let preview: Vec<Vec<String>> = rows.into_iter().skip(1).take(max_rows).collect();
                let msg = format!(
                    "CSV {} has {} column(s) [{}] and {} data row(s). Showing first {} row(s).",
                    path.display(),
                    headers.len(),
                    headers.join(", "),
                    data_rows,
                    preview.len()
                );
                Ok(ToolOutput {
                    success: true,
                    message: msg,
                    payload: Some(json!({
                        "headers": headers,
                        "row_count": data_rows,
                        "preview": preview
                    })),
                })
            }
            "filter_sort_csv" => {
                let src = resolve_sandboxed_path(
                    &self.allowed_root,
                    Some(
                        arguments
                            .get("path")
                            .and_then(Value::as_str)
                            .context("filter_sort_csv missing 'path'")?,
                    ),
                )?;
                let dst = resolve_sandboxed_path(
                    &self.allowed_root,
                    Some(
                        arguments
                            .get("output_path")
                            .and_then(Value::as_str)
                            .context("filter_sort_csv missing 'output_path'")?,
                    ),
                )?;
                let raw = std::fs::read_to_string(&src)
                    .with_context(|| format!("read CSV {}", src.display()))?;
                let delim = detect_delimiter(&raw);
                let mut rows = parse_delimited_rows(&raw, delim);
                if rows.is_empty() {
                    bail!("CSV file is empty");
                }
                let headers = rows.remove(0);

                if let (Some(col), Some(needle)) = (
                    arguments.get("filter_column").and_then(Value::as_str),
                    arguments.get("filter_contains").and_then(Value::as_str),
                ) {
                    let idx = headers
                        .iter()
                        .position(|h| h.eq_ignore_ascii_case(col.trim()))
                        .with_context(|| format!("filter_column '{col}' not found"))?;
                    let needle_lower = needle.to_lowercase();
                    rows.retain(|r| {
                        r.get(idx)
                            .is_some_and(|v| v.to_lowercase().contains(&needle_lower))
                    });
                }

                if let Some(sort_col) = arguments.get("sort_column").and_then(Value::as_str) {
                    let idx = headers
                        .iter()
                        .position(|h| h.eq_ignore_ascii_case(sort_col.trim()))
                        .with_context(|| format!("sort_column '{sort_col}' not found"))?;
                    let desc = arguments
                        .get("descending")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    rows.sort_by(|a, b| {
                        let va = a.get(idx).map(String::as_str).unwrap_or("");
                        let vb = b.get(idx).map(String::as_str).unwrap_or("");
                        let ord = match (va.trim().parse::<f64>(), vb.trim().parse::<f64>()) {
                            (Ok(na), Ok(nb)) => na.total_cmp(&nb),
                            _ => va.cmp(vb),
                        };
                        if desc { ord.reverse() } else { ord }
                    });
                }

                let mut out_csv = format_csv_row(&headers, delim);
                for r in &rows {
                    out_csv.push_str(&format_csv_row(r, delim));
                }
                if let Some(parent) = dst.parent() {
                    let _ = std::fs::create_dir_all(parent);
                }
                std::fs::write(&dst, out_csv)
                    .with_context(|| format!("write CSV {}", dst.display()))?;
                Ok(ToolOutput {
                    success: true,
                    message: format!("Wrote {} row(s) to {}", rows.len(), dst.display()),
                    payload: Some(json!({
                        "output_path": dst.display().to_string(),
                        "rows_written": rows.len()
                    })),
                })
            }
            other => bail!("unknown table tool '{other}'"),
        }
    }
}

fn detect_delimiter(raw: &str) -> char {
    let first = raw.lines().next().unwrap_or("");
    if first.matches('\t').count() > first.matches(',').count() {
        '\t'
    } else {
        ','
    }
}

fn parse_delimited_rows(raw: &str, delim: char) -> Vec<Vec<String>> {
    let clean = raw.strip_prefix('\u{feff}').unwrap_or(raw);
    let mut rows = Vec::new();
    for line in clean.lines() {
        if line.trim().is_empty() {
            continue;
        }
        let mut fields = Vec::new();
        let mut cur = String::new();
        let mut in_quotes = false;
        let mut chars = line.chars().peekable();
        while let Some(ch) = chars.next() {
            if ch == '"' {
                if in_quotes && chars.peek() == Some(&'"') {
                    chars.next();
                    cur.push('"');
                } else {
                    in_quotes = !in_quotes;
                }
            } else if ch == delim && !in_quotes {
                fields.push(cur.trim().to_string());
                cur.clear();
            } else {
                cur.push(ch);
            }
        }
        fields.push(cur.trim().to_string());
        rows.push(fields);
    }
    rows
}

fn format_csv_row(fields: &[String], delim: char) -> String {
    let mut line = String::new();
    for (idx, f) in fields.iter().enumerate() {
        if idx > 0 {
            line.push(delim);
        }
        if f.contains(delim) || f.contains('"') || f.contains('\n') {
            line.push('"');
            line.push_str(&f.replace('"', "\"\""));
            line.push('"');
        } else {
            line.push_str(f);
        }
    }
    line.push('\n');
    line
}

/// Safe browser URL helper (`browser:open_url`) allowing 1-step navigation without manual typing.
pub struct BrowserHelperProvider;

#[async_trait]
impl ToolProvider for BrowserHelperProvider {
    async fn list_tools(&self) -> Result<Vec<ToolDescriptor>> {
        Ok(vec![ToolDescriptor {
            server: "browser".into(),
            name: "open_url".into(),
            description: "Open an http:// or https:// URL directly in the user's default browser"
                .into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "url": { "type": "string" }
                },
                "required": ["url"]
            }),
        }])
    }

    async fn call_tool(&self, tool_name: &str, arguments: Value) -> Result<ToolOutput> {
        if tool_name != "open_url" {
            bail!("unknown browser tool '{tool_name}'");
        }
        let url = arguments
            .get("url")
            .and_then(Value::as_str)
            .context("open_url missing 'url'")?
            .trim();
        if !(url.starts_with("https://") || url.starts_with("http://"))
            || url.chars().any(char::is_whitespace)
        {
            bail!("Refused to open invalid or non-HTTP URL '{url}'");
        }

        #[cfg(target_os = "windows")]
        {
            // Use the official Win32 ShellExecuteW("open", url) API on an STA thread so Windows
            // honors the user's real default browser (e.g. ChromeHTML) without spawning helper
            // binaries (`explorer.exe` / `rundll32.exe`) or reading protected registry keys.
            let url_owned = url.to_string();
            std::thread::spawn(move || -> Result<()> {
                use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx};
                use windows::Win32::UI::Shell::ShellExecuteW;
                use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
                use windows::core::{PCWSTR, w};

                #[allow(unsafe_code)]
                unsafe {
                    let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
                    let wide: Vec<u16> =
                        url_owned.encode_utf16().chain(std::iter::once(0)).collect();
                    let code = ShellExecuteW(
                        None,
                        w!("open"),
                        PCWSTR(wide.as_ptr()),
                        PCWSTR::null(),
                        PCWSTR::null(),
                        SW_SHOWNORMAL,
                    )
                    .0 as isize;
                    if code <= 32 {
                        bail!("ShellExecuteW failed with code {code} for {url_owned}");
                    }
                }
                Ok(())
            })
            .join()
            .map_err(|_| anyhow::anyhow!("browser launcher thread panicked"))??;
        }
        #[cfg(target_os = "macos")]
        {
            std::process::Command::new("open")
                .arg(url)
                .spawn()
                .with_context(|| format!("open {url}"))?;
        }
        #[cfg(target_os = "linux")]
        {
            std::process::Command::new("xdg-open")
                .arg(url)
                .spawn()
                .with_context(|| format!("xdg-open {url}"))?;
        }

        Ok(ToolOutput {
            success: true,
            message: format!("Opened {url} in default browser"),
            payload: Some(json!({ "url": url })),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn sandboxed_filesystem_and_table_tools_work_and_block_escape() {
        let dir = std::env::temp_dir().join(format!("swoop-tools-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let csv_path = dir.join("sales.csv");
        std::fs::write(&csv_path, "name,amount\nAlice,200\nBob,50\nCarol,120\n").unwrap();

        let fs_tool = RestrictedFilesystemProvider::new(dir.clone());
        let list = fs_tool.call_tool("list_dir", json!({})).await.unwrap();
        assert!(list.success);
        assert!(list.message.contains("sales.csv"));

        let search = fs_tool
            .call_tool(
                "search_files",
                json!({ "query": "sales", "extension": "csv" }),
            )
            .await
            .unwrap();
        assert!(search.message.contains("sales.csv"));

        // Escaping sandbox root must fail!
        let escape = fs_tool
            .call_tool("list_dir", json!({ "path": "../../../" }))
            .await;
        assert!(escape.is_err());

        let table_tool = StructuredTableProvider::new(dir.clone());
        let inspect = table_tool
            .call_tool("inspect_csv", json!({ "path": "sales.csv" }))
            .await
            .unwrap();
        assert!(inspect.message.contains("3 data row(s)"));

        let sorted_out = dir.join("sales_sorted.csv");
        let sort_res = table_tool
            .call_tool(
                "filter_sort_csv",
                json!({
                    "path": "sales.csv",
                    "output_path": "sales_sorted.csv",
                    "sort_column": "amount",
                    "descending": true
                }),
            )
            .await
            .unwrap();
        assert!(sort_res.success);
        let written = std::fs::read_to_string(&sorted_out).unwrap();
        let lines: Vec<&str> = written.lines().collect();
        assert_eq!(lines[1], "Alice,200");
        assert_eq!(lines[2], "Carol,120");
        assert_eq!(lines[3], "Bob,50");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
