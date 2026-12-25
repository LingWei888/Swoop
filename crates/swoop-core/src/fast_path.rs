//! Deterministic local fast-path router for unambiguous single-step desktop commands.
//!
//! Avoids multi-second vision-model round-trips when the user's intent is a clean,
//! self-contained local action (such as opening/focusing a single app or opening a URL).

use swoop_tools::AgentAction;

/// A local fast-path match that can execute directly via Policy + Platform/Tools without an LLM call.
#[derive(Debug, Clone, PartialEq)]
pub struct FastPathMatch {
    pub action: AgentAction,
    pub label: String,
}

/// Attempt to match an unambiguous single-step local command.
/// Returns `None` whenever the instruction contains multi-step connectors, typing/sending
/// requests, or anything requiring visual reasoning so complex tasks always go to the planner.
pub fn match_local_fast_path(instruction: &str) -> Option<FastPathMatch> {
    let trimmed = instruction.trim();
    if trimmed.is_empty() || trimmed.len() > 140 || trimmed.contains('\n') {
        return None;
    }

    // Reject multi-step or compound instructions conservatively.
    let lower = trimmed.to_lowercase();
    let compound_markers = [
        "，",
        ",",
        "。",
        ";",
        "；",
        "然后",
        "再",
        "并且",
        "并",
        "发送",
        "输入",
        "搜索",
        "点击",
        "保存",
        "删除",
        "写",
        "发一句",
        "查一下",
        " and ",
        " then ",
        " click ",
        " type ",
        " send ",
        " search ",
    ];
    if compound_markers.iter().any(|m| lower.contains(m)) {
        return None;
    }

    // 1. Direct URL open: "打开 https://example.com" / "open https://example.com" / bare URL
    if let Some(url) = extract_single_url(trimmed) {
        return Some(FastPathMatch {
            action: AgentAction::InvokeTool {
                server: "browser".into(),
                tool_name: "open_url".into(),
                arguments: serde_json::json!({ "url": url }),
            },
            label: format!("Opened URL {url}"),
        });
    }

    // 2. Direct single-app open or focus: e.g. "open notepad", "launch calculator"
    let app_prefixes = [
        "帮我打开",
        "请帮我打开",
        "请打开",
        "打开一下",
        "打开",
        "启动",
        "切换到",
        "切到",
        "open ",
        "launch ",
        "start ",
        "switch to ",
        "focus ",
    ];
    for prefix in app_prefixes {
        if let Some(rest) = strip_prefix_case_insensitive(trimmed, prefix) {
            let candidate = rest
                .trim()
                .trim_matches(|c: char| {
                    matches!(c, '「' | '」' | '"' | '\'' | '“' | '”' | '!' | '！')
                })
                .trim();
            if is_safe_single_app_name(candidate) {
                return Some(FastPathMatch {
                    action: AgentAction::OpenApp {
                        app_name: candidate.to_string(),
                    },
                    label: format!("Opened/focused application '{candidate}'"),
                });
            }
        }
    }

    None
}

fn strip_prefix_case_insensitive<'a>(text: &'a str, prefix: &str) -> Option<&'a str> {
    if prefix.is_ascii() {
        let plen = prefix.len();
        if text.len() >= plen
            && text.is_char_boundary(plen)
            && text[..plen].eq_ignore_ascii_case(prefix)
        {
            return Some(&text[plen..]);
        }
        None
    } else {
        text.strip_prefix(prefix)
    }
}

fn extract_single_url(text: &str) -> Option<String> {
    let stripped = [
        "帮我打开",
        "请打开",
        "打开",
        "访问",
        "open ",
        "visit ",
        "go to ",
    ]
    .iter()
    .find_map(|p| strip_prefix_case_insensitive(text, p))
    .unwrap_or(text)
    .trim();

    if (stripped.starts_with("https://") || stripped.starts_with("http://"))
        && !stripped.contains(char::is_whitespace)
        && stripped.len() >= 11
    {
        Some(stripped.to_string())
    } else {
        None
    }
}

fn is_safe_single_app_name(name: &str) -> bool {
    if name.is_empty() || name.chars().count() > 28 {
        return false;
    }
    // Avoid misclassifying file/folder/webpage requests as app launches.
    let lower = name.to_lowercase();
    let non_app_words = [
        "文件",
        "文件夹",
        "目录",
        "文档",
        "表格",
        "excel",
        ".csv",
        ".txt",
        ".md",
        ".pdf",
        ".xlsx",
        "网页",
        "网站",
        "链接",
        "设置里",
        "里面的",
        "的",
        "file ",
        "folder ",
        "http://",
        "https://",
        "\\",
        "/",
    ];
    if non_app_words.iter().any(|w| lower.contains(w)) {
        return false;
    }
    name.split_whitespace().count() <= 3
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_simple_open_app_and_rejects_compound_tasks() {
        let m = match_local_fast_path("帮我打开记事本").unwrap();
        assert_eq!(
            m.action,
            AgentAction::OpenApp {
                app_name: "记事本".into()
            }
        );

        let m2 = match_local_fast_path("open Calculator").unwrap();
        assert_eq!(
            m2.action,
            AgentAction::OpenApp {
                app_name: "Calculator".into()
            }
        );

        let m3 = match_local_fast_path("打开 https://example.com").unwrap();
        assert!(matches!(
            m3.action,
            AgentAction::InvokeTool {
                ref server,
                ref tool_name,
                ..
            } if server == "browser" && tool_name == "open_url"
        ));

        // Compound command must NOT use fast-path; must go to full planner.
        assert!(match_local_fast_path("帮我打开记事本，输入一句你好").is_none());
        assert!(match_local_fast_path("打开记事本并输入测试").is_none());
        assert!(match_local_fast_path("打开桌面上的报告.xlsx").is_none());
    }
}
