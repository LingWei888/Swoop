//! Multi-language instant stop, mid-turn correction, and confirmation phrase recognition.

/// Detect immediate stop or cancel phrases across Chinese, English, Japanese, Korean, German,
/// Russian, and Turkish.
pub fn is_stop_phrase(text: &str) -> bool {
    let normalized = text
        .trim()
        .trim_matches(|c: char| matches!(c, '!' | '！' | '.' | '。' | ',' | '，' | '?' | '？'))
        .to_lowercase();
    matches!(
        normalized.as_str(),
        "停" | "停止"
            | "停下"
            | "别动"
            | "算了"
            | "取消"
            | "不对"
            | "stop"
            | "cancel"
            | "abort"
            | "halt"
            | "never mind"
            | "nevermind"
            | "やめて"
            | "止めて"
            | "ストップ"
            | "キャンセル"
            | "멈춰"
            | "중지"
            | "취소"
            | "stopp"
            | "abbrechen"
            | "стоп"
            | "отмена"
            | "dur"
            | "iptal"
    )
}

/// Detect mid-turn correction / steering lead-in phrases indicating the user wants to redirect
/// the active task immediately without waiting for remaining queued steps.
pub fn is_correction_phrase(text: &str) -> bool {
    let lower = text.trim().to_lowercase();
    let prefixes = [
        "不对",
        "等一下",
        "等等",
        "不是这个",
        "换成",
        "改一下",
        "先别",
        "wait",
        "actually",
        "no,",
        "no ",
        "instead",
        "hold on",
        "ちがう",
        "待って",
        "아니",
        "잠깐",
    ];
    prefixes.iter().any(|p| lower.starts_with(p))
}

/// Parse explicit voice/text confirmation answers (`Some(true)` = approve, `Some(false)` = reject).
pub fn parse_confirmation(text: &str) -> Option<bool> {
    let norm = text
        .trim()
        .trim_matches(|c: char| matches!(c, '!' | '！' | '.' | '。' | ',' | '，'))
        .to_lowercase();
    if matches!(
        norm.as_str(),
        "确认"
            | "确定"
            | "好"
            | "好的"
            | "可以"
            | "继续"
            | "是"
            | "yes"
            | "confirm"
            | "ok"
            | "okay"
            | "approve"
            | "go ahead"
            | "はい"
            | "네"
    ) {
        return Some(true);
    }
    if matches!(
        norm.as_str(),
        "不要"
            | "不行"
            | "拒绝"
            | "取消"
            | "算了"
            | "不"
            | "no"
            | "reject"
            | "deny"
            | "cancel"
            | "stop"
            | "いいえ"
            | "아니요"
    ) {
        return Some(false);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognizes_multilingual_stop_correction_and_confirm_phrases() {
        assert!(is_stop_phrase("停"));
        assert!(is_stop_phrase("算了！"));
        assert!(is_stop_phrase(" Stop "));
        assert!(is_stop_phrase("やめて"));
        assert!(is_stop_phrase("멈춰"));
        assert!(!is_stop_phrase("帮我打开浏览器"));

        assert!(is_correction_phrase("不对，点旁边那个按钮"));
        assert!(is_correction_phrase("Actually, open Edge instead"));
        assert!(!is_correction_phrase("打开设置页面"));

        assert_eq!(parse_confirmation("确认"), Some(true));
        assert_eq!(parse_confirmation("go ahead"), Some(true));
        assert_eq!(parse_confirmation("不要"), Some(false));
        assert_eq!(parse_confirmation("cancel"), Some(false));
        assert_eq!(parse_confirmation("随便看看"), None);
    }
}
