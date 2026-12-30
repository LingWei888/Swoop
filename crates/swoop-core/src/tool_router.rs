//! Intent-aware dynamic tool router.
//!
//! Solves the trade-off between keeping pure-GUI prompts lean and exposing structured
//! local tools (`filesystem`, `table`, `browser`, `uia`, `desktop`) on demand whenever
//! user intent, foreground application context, or stalled click execution calls for them.

use std::collections::HashSet;
use swoop_tools::ToolDescriptor;

/// Built-in local tool servers managed dynamically by the router.
/// External / user-configured MCP servers outside this set are always preserved.
const DYNAMIC_LOCAL_SERVERS: [&str; 5] = ["filesystem", "table", "browser", "uia", "desktop"];

/// Per-turn routing signals derived from the live user instruction, active foreground window,
/// and recent visual execution outcomes.
#[derive(Debug, Clone, Default)]
pub struct ToolRoutingContext<'a> {
    pub instruction: &'a str,
    pub foreground_process: Option<&'a str>,
    pub foreground_title: Option<&'a str>,
    /// Number of consecutive turns with no visible screen or focus progress.
    pub unchanged_streak: u32,
    /// True if the immediately preceding turn had an ineffective click.
    pub had_missed_click: bool,
    /// Number of consecutive ineffective clicks without intervening progress.
    pub consecutive_missed_clicks: u32,
    /// Current zero-based execution step index.
    pub step_index: u32,
}

/// Filtered tool descriptors selected for a single planning turn.
#[derive(Debug, Clone, Default)]
pub struct RoutedTools {
    pub descriptors: Vec<ToolDescriptor>,
    pub mounted_servers: Vec<String>,
}

/// Select the subset of `all_tools` to expose to the model on the current turn.
pub fn route_tools(all_tools: &[ToolDescriptor], ctx: &ToolRoutingContext<'_>) -> RoutedTools {
    if all_tools.is_empty() {
        return RoutedTools::default();
    }

    let mut enabled_local: HashSet<&'static str> = HashSet::new();
    let lower_inst = ctx.instruction.to_lowercase();
    let lower_proc = ctx
        .foreground_process
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    let lower_title = ctx
        .foreground_title
        .map(str::to_lowercase)
        .unwrap_or_default();

    if matches_filesystem_intent(&lower_inst, &lower_proc, &lower_title) {
        enabled_local.insert("filesystem");
    }
    if matches_table_intent(&lower_inst, &lower_proc) {
        enabled_local.insert("table");
    }
    if matches_browser_intent(&lower_inst, &lower_proc) {
        enabled_local.insert("browser");
    }
    if should_mount_uia(&lower_inst, ctx) {
        enabled_local.insert("uia");
    }
    if matches_desktop_window_intent(&lower_inst) {
        enabled_local.insert("desktop");
    }

    let mut descriptors = Vec::new();
    let mut mounted_servers = Vec::new();
    for td in all_tools {
        let server_lower = td.server.to_ascii_lowercase();
        let is_dynamic_local = DYNAMIC_LOCAL_SERVERS.contains(&server_lower.as_str());
        let allow = if is_dynamic_local {
            enabled_local.contains(server_lower.as_str())
        } else {
            // Preserve custom/external MCP servers explicitly configured by the user.
            true
        };
        if allow {
            if !mounted_servers.iter().any(|s| s == &td.server) {
                mounted_servers.push(td.server.clone());
            }
            descriptors.push(td.clone());
        }
    }

    RoutedTools {
        descriptors,
        mounted_servers,
    }
}

fn contains_any(haystack: &str, needles: &[&str]) -> bool {
    needles.iter().any(|n| haystack.contains(n))
}

fn matches_filesystem_intent(inst: &str, proc_name: &str, title: &str) -> bool {
    const FS_KEYWORDS: &[&str] = &[
        "文件",
        "文件夹",
        "目录",
        "下载",
        "我的文档",
        "文档目录",
        "文档文件夹",
        "桌面文件",
        "桌面上的",
        "查找文件",
        "找文件",
        "搜文件",
        "搜索文件",
        "读取",
        "路径",
        "本地",
        "日志",
        "file",
        "files",
        "folder",
        "directory",
        "download",
        "downloads",
        "documents",
        "search file",
        "find file",
        "list dir",
        "read text",
        "read file",
        ".txt",
        ".md",
        ".json",
        ".log",
        ".pdf",
        ".docx",
        ".toml",
        ".yaml",
        ".yml",
        "~/",
        "~\\",
        ":\\",
    ];
    if contains_any(inst, FS_KEYWORDS) {
        return true;
    }

    // Active file manager window (excluding bare desktop shell) combined with lookup verbs.
    let in_file_manager = matches!(proc_name, "totalcmd.exe" | "totalcmd64.exe" | "files.exe")
        || (proc_name == "explorer.exe"
            && !title.is_empty()
            && title != "desktop"
            && title != "桌面"
            && title != "program manager");
    if in_file_manager
        && contains_any(
            inst,
            &["找", "搜", "查", "列", "打开", "find", "search", "list"],
        )
    {
        return true;
    }

    false
}

fn matches_table_intent(inst: &str, proc_name: &str) -> bool {
    const TABLE_KEYWORDS: &[&str] = &[
        "表格",
        "数据表",
        "csv",
        "tsv",
        "excel",
        "xlsx",
        "统计",
        "汇总",
        "求和",
        "平均",
        "筛选",
        "过滤",
        "排序",
        "去重",
        "导出表",
        "table",
        "spreadsheet",
        "filter",
        "sort",
        "aggregate",
        "statistics",
        "stats",
        "column",
        "columns",
    ];
    if contains_any(inst, TABLE_KEYWORDS) {
        return true;
    }

    let in_spreadsheet_app = matches!(proc_name, "excel.exe" | "et.exe" | "scalc.exe");
    in_spreadsheet_app && contains_any(inst, &["按", "行", "列", "数", "row", "sum", "count"])
}

fn matches_browser_intent(inst: &str, proc_name: &str) -> bool {
    const BROWSER_KEYWORDS: &[&str] = &[
        "http://",
        "https://",
        "www.",
        ".com",
        ".cn",
        ".org",
        ".net",
        ".io",
        ".ai",
        ".dev",
        ".edu",
        ".gov",
        "网址",
        "网页",
        "网站",
        "链接",
        "浏览器",
        "百度",
        "谷歌",
        "必应",
        "知乎",
        "b站",
        "bilibili",
        "github",
        "youtube",
        "查一下",
        "搜一下",
        "网上搜",
        "在线查",
        "url",
        "website",
        "webpage",
        "web page",
        "browser",
        "open link",
        "search online",
        "google",
        "bing",
        "chrome",
        "edge",
        "firefox",
    ];
    if contains_any(inst, BROWSER_KEYWORDS) {
        return true;
    }

    let in_browser = matches!(
        proc_name,
        "chrome.exe" | "msedge.exe" | "firefox.exe" | "brave.exe" | "arc.exe" | "opera.exe"
    );
    in_browser
        && contains_any(
            inst,
            &[
                "访问",
                "搜索",
                "查",
                "跳到",
                "新标签",
                "visit",
                "navigate",
                "search",
                "open ",
            ],
        )
}

fn matches_dense_list_intent(inst: &str) -> bool {
    const DENSE_LIST_KEYWORDS: &[&str] = &[
        "列表中",
        "列表里",
        "密集列表",
        "下拉列表",
        "下拉菜单",
        "菜单项",
        "树形",
        "目录树",
        "选项里",
        "勾选框",
        "复选框",
        "找不到按钮",
        "点不到",
        "点不中",
        "精准点击",
        "dense list",
        "list item",
        "dropdown",
        "menu item",
        "tree item",
        "checkbox",
        "tab item",
        "control",
    ];
    contains_any(inst, DENSE_LIST_KEYWORDS)
}

fn should_mount_uia(inst: &str, ctx: &ToolRoutingContext<'_>) -> bool {
    // 1. Consecutive ineffective clicks or multi-turn stall: temporarily mount UIA for exact control discovery.
    if ctx.consecutive_missed_clicks >= 2 || ctx.unchanged_streak >= 2 {
        return true;
    }
    // 2. Dense list / obstructed control lookup that already missed once or progressed past initial turn.
    if matches_dense_list_intent(inst)
        && (ctx.had_missed_click || ctx.unchanged_streak >= 1 || ctx.step_index >= 1)
    {
        return true;
    }
    false
}

fn matches_desktop_window_intent(inst: &str) -> bool {
    const WINDOW_KEYWORDS: &[&str] = &[
        "所有窗口",
        "哪些窗口",
        "后台窗口",
        "刚才弹窗",
        "刚才的通知",
        "弹窗通知",
        "副屏",
        "主屏",
        "多屏",
        "切屏",
        "切换屏幕",
        "第二屏",
        "第二块屏",
        "另一个屏幕",
        "显示器",
        "list windows",
        "open windows",
        "recent popup",
        "recent toast",
        "notification",
        "switch display",
        "list displays",
        "second screen",
        "other monitor",
        "monitor",
    ];
    contains_any(inst, WINDOW_KEYWORDS)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn sample_local_catalog() -> Vec<ToolDescriptor> {
        vec![
            ToolDescriptor {
                server: "filesystem".into(),
                name: "list_dir".into(),
                description: "List directory".into(),
                input_schema: json!({ "type": "object" }),
            },
            ToolDescriptor {
                server: "filesystem".into(),
                name: "search_files".into(),
                description: "Search files".into(),
                input_schema: json!({ "type": "object" }),
            },
            ToolDescriptor {
                server: "table".into(),
                name: "inspect_csv".into(),
                description: "Inspect CSV".into(),
                input_schema: json!({ "type": "object" }),
            },
            ToolDescriptor {
                server: "browser".into(),
                name: "open_url".into(),
                description: "Open URL".into(),
                input_schema: json!({ "type": "object" }),
            },
            ToolDescriptor {
                server: "uia".into(),
                name: "list_controls".into(),
                description: "List controls".into(),
                input_schema: json!({ "type": "object" }),
            },
            ToolDescriptor {
                server: "desktop".into(),
                name: "list_windows".into(),
                description: "List windows".into(),
                input_schema: json!({ "type": "object" }),
            },
        ]
    }

    #[test]
    fn pure_visual_task_keeps_lean_toolset() {
        let catalog = sample_local_catalog();
        let routed = route_tools(
            &catalog,
            &ToolRoutingContext {
                instruction: "点击右下角保存按钮",
                foreground_process: Some("notepad.exe"),
                foreground_title: Some("Untitled - Notepad"),
                ..Default::default()
            },
        );
        assert!(routed.descriptors.is_empty());
        assert!(routed.mounted_servers.is_empty());
    }

    #[test]
    fn routes_filesystem_table_and_browser_by_intent() {
        let catalog = sample_local_catalog();

        let fs_routed = route_tools(
            &catalog,
            &ToolRoutingContext {
                instruction: "帮我在下载目录里找一下季度报告",
                ..Default::default()
            },
        );
        assert_eq!(fs_routed.mounted_servers, vec!["filesystem"]);

        let table_routed = route_tools(
            &catalog,
            &ToolRoutingContext {
                instruction: "按金额对 sales.csv 排序并统计",
                ..Default::default()
            },
        );
        assert_eq!(table_routed.mounted_servers, vec!["table"]);

        let browser_routed = route_tools(
            &catalog,
            &ToolRoutingContext {
                instruction: "打开 https://example.com 查一下文档",
                ..Default::default()
            },
        );
        assert_eq!(browser_routed.mounted_servers, vec!["browser"]);
    }

    #[test]
    fn mounts_uia_temporarily_when_clicks_stall_or_dense_list_obstructed() {
        let catalog = sample_local_catalog();

        // Single normal click miss on turn 1 does not immediately mount UIA for a simple button.
        let single_miss = route_tools(
            &catalog,
            &ToolRoutingContext {
                instruction: "点击发送按钮",
                unchanged_streak: 1,
                had_missed_click: true,
                consecutive_missed_clicks: 1,
                step_index: 1,
                ..Default::default()
            },
        );
        assert!(single_miss.mounted_servers.is_empty());

        // Consecutive ineffective clicks mount UIA automatically.
        let repeated_miss = route_tools(
            &catalog,
            &ToolRoutingContext {
                instruction: "点击发送按钮",
                unchanged_streak: 2,
                had_missed_click: true,
                consecutive_missed_clicks: 2,
                step_index: 2,
                ..Default::default()
            },
        );
        assert_eq!(repeated_miss.mounted_servers, vec!["uia"]);

        // Obstructed dense list lookup mounts UIA after first miss.
        let dense_list = route_tools(
            &catalog,
            &ToolRoutingContext {
                instruction: "在密集列表里找到高级网络选项",
                unchanged_streak: 1,
                had_missed_click: true,
                consecutive_missed_clicks: 1,
                step_index: 1,
                ..Default::default()
            },
        );
        assert_eq!(dense_list.mounted_servers, vec!["uia"]);

        // Once progress resumes, streaks reset and UIA unmounts cleanly.
        let recovered = route_tools(
            &catalog,
            &ToolRoutingContext {
                instruction: "点击发送按钮",
                unchanged_streak: 0,
                had_missed_click: false,
                consecutive_missed_clicks: 0,
                step_index: 3,
                ..Default::default()
            },
        );
        assert!(recovered.mounted_servers.is_empty());
    }

    #[test]
    fn preserves_external_mcp_servers_alongside_routed_local_tools() {
        let mut catalog = sample_local_catalog();
        catalog.push(ToolDescriptor {
            server: "custom_mcp".into(),
            name: "ping".into(),
            description: "External MCP ping".into(),
            input_schema: json!({ "type": "object" }),
        });

        let routed = route_tools(
            &catalog,
            &ToolRoutingContext {
                instruction: "点一下确认按钮",
                ..Default::default()
            },
        );
        assert_eq!(routed.mounted_servers, vec!["custom_mcp"]);
    }
}
