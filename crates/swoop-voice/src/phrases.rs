//! Multi-language instant stop, mid-turn correction, retraction, and confirmation phrase recognition.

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
        // Chinese
        "不对",
        "等一下",
        "等等",
        "不是这个",
        "不是那个",
        "换成",
        "改一下",
        "改成",
        "先别",
        "别点",
        // English
        "wait",
        "actually",
        "no,",
        "no ",
        "instead",
        "hold on",
        "scratch that",
        // Japanese
        "ちがう",
        "違う",
        "待って",
        "まって",
        "ちょっと待って",
        // Korean
        "아니",
        "잠깐",
        "기다려",
        // German
        "warte",
        "moment",
        "nein",
        "falsch",
        // Russian
        "подожди",
        "стой",
        "нет",
        // Turkish
        "bekle",
        "dur",
        "hayır",
        "yanlış",
    ];
    prefixes.iter().any(|p| {
        if !lower.starts_with(p) {
            return false;
        }
        if contains_cjk(p) || p.ends_with(|c: char| !c.is_alphanumeric()) {
            true
        } else {
            lower[p.len()..]
                .chars()
                .next()
                .is_none_or(|c| !c.is_alphanumeric())
        }
    })
}

/// Seven-language (zh/en/ja/ko/de/ru/tr) self-correction and retraction phrases that immediately
/// invalidate speculative early-launch plans when spoken mid-utterance.
const RETRACTION_PHRASES: &[&str] = &[
    // Chinese (zh)
    "不对",
    "算了",
    "等等",
    "等一下",
    "等会儿",
    "别点",
    "先别",
    "别发",
    "不要点",
    "不是这个",
    "不是那个",
    "搞错了",
    "说错了",
    "重新来",
    "换成",
    "改一下",
    "改成",
    "取消",
    "停下",
    "停一下",
    // English (en)
    "scratch that",
    "never mind",
    "nevermind",
    "don't click",
    "dont click",
    "do not click",
    "hold on",
    "cancel that",
    "stop that",
    "forget it",
    "my bad",
    "i mean",
    "wait",
    "actually",
    "instead",
    "no,",
    "no ",
    // Japanese (ja)
    "ちょっと待って",
    "クリックしないで",
    "押さないで",
    "じゃなくて",
    "キャンセル",
    "ちがう",
    "違う",
    "待って",
    "まって",
    "やめて",
    "止めて",
    "やっぱり",
    // Korean (ko)
    "누르지 마",
    "잠깐만",
    "아니야",
    "기다려",
    "잠깐",
    "아니",
    "취소",
    "그만",
    "말고",
    "바꿔",
    // German (de)
    "nicht klicken",
    "vergiss es",
    "doch nicht",
    "abbrechen",
    "moment",
    "falsch",
    "warte",
    "stopp",
    "lieber",
    "nein",
    // Russian (ru)
    "не нажимай",
    "не кликай",
    "передумал",
    "подожди",
    "отмена",
    "отмени",
    "забудь",
    "не то",
    "стой",
    "стоп",
    "нет",
    // Turkish (tr)
    "boş ver",
    "tıklama",
    "vazgeç",
    "yanlış",
    "hayır",
    "değil",
    "bekle",
    "iptal",
    "dur",
];

/// Return `true` if `text` contains any 7-language retraction or mid-utterance correction phrase.
pub fn is_retraction_phrase(text: &str) -> bool {
    detect_retraction_phrase(text).is_some()
}

/// Detect the first 7-language retraction/correction phrase in `text`, returning the matched
/// canonical phrase and its ending byte offset in the lowercased text.
pub fn detect_retraction_phrase(text: &str) -> Option<(&'static str, usize)> {
    find_retraction_after(text, 0)
}

/// Detect a 7-language retraction/correction phrase starting at or after `after_byte` in the
/// lowercased representation of `text`. Returns the latest match's `(phrase, end_byte)` so
/// cumulative streaming partials do not re-trigger on an already-handled retraction.
pub(crate) fn find_retraction_after(
    text: &str,
    after_byte: usize,
) -> Option<(&'static str, usize)> {
    let lower = text.to_lowercase();
    if after_byte >= lower.len() {
        return None;
    }
    // Snap `after_byte` to a valid UTF-8 char boundary in `lower`.
    let mut start_floor = after_byte;
    while start_floor < lower.len() && !lower.is_char_boundary(start_floor) {
        start_floor += 1;
    }
    let slice = &lower[start_floor..];

    let mut best: Option<(&'static str, usize)> = None;
    for &phrase in RETRACTION_PHRASES {
        let cjk = contains_cjk(phrase);
        let mut cursor = 0;
        while let Some(rel) = slice[cursor..].find(phrase) {
            let match_start = start_floor + cursor + rel;
            let match_end = match_start + phrase.len();
            let valid = if cjk {
                true
            } else {
                let left_ok = lower[..match_start]
                    .chars()
                    .next_back()
                    .is_none_or(|c| !c.is_alphanumeric());
                let right_ok = phrase.ends_with(|c: char| !c.is_alphanumeric())
                    || lower[match_end..]
                        .chars()
                        .next()
                        .is_none_or(|c| !c.is_alphanumeric());
                left_ok && right_ok
            };
            if valid {
                match best {
                    None => best = Some((phrase, match_end)),
                    Some((_, best_end)) if match_end > best_end => {
                        best = Some((phrase, match_end));
                    }
                    _ => {}
                }
            }
            cursor += rel + phrase.len();
        }
    }
    best
}

fn contains_cjk(s: &str) -> bool {
    s.chars().any(|c| {
        matches!(
            c as u32,
            0x3040..=0x30FF // Hiragana & Katakana
                | 0x3400..=0x4DBF // CJK Extension A
                | 0x4E00..=0x9FFF // CJK Unified Ideographs
                | 0xAC00..=0xD7AF // Hangul Syllables
        )
    })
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

    #[test]
    fn detects_seven_language_retraction_phrases_with_word_boundaries() {
        // Chinese
        assert!(is_retraction_phrase("打开微信，不对，打开飞书"));
        assert!(is_retraction_phrase("算了"));
        assert!(is_retraction_phrase("等等，先别点"));
        // English
        assert!(is_retraction_phrase("open chrome, wait, open edge"));
        assert!(is_retraction_phrase("send email, scratch that"));
        assert!(is_retraction_phrase("click save, don't click"));
        // Japanese
        assert!(is_retraction_phrase("ブラウザを開いて、ちょっと待って"));
        assert!(is_retraction_phrase("送信ボタンを押さないで"));
        // Korean
        assert!(is_retraction_phrase("크롬 열어, 잠깐만"));
        assert!(is_retraction_phrase("확인 버튼 누르지 마"));
        // German
        assert!(is_retraction_phrase("Öffne Chrome, warte, nicht klicken"));
        assert!(is_retraction_phrase("Nein, vergiss es"));
        // Russian
        assert!(is_retraction_phrase("Открой браузер, подожди, не нажимай"));
        assert!(is_retraction_phrase("Нет, отмена"));
        // Turkish
        assert!(is_retraction_phrase("Chrome aç, bekle, tıklama"));
        assert!(is_retraction_phrase("Dur, vazgeç"));

        // Non-retraction normal commands & substring boundary traps must NOT match
        assert!(!is_retraction_phrase("打开设置页面"));
        assert!(!is_retraction_phrase(
            "awaiting server response during build"
        ));
        assert!(!is_retraction_phrase("open notepad and write a note"));
        assert!(!is_retraction_phrase("open duration settings"));
    }
}
