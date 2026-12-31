//! Multi-language i18n resolution and native desktop copy (zh-CN / en-US / zh-TW / ja-JP).

#![cfg_attr(not(target_os = "windows"), allow(dead_code))]

use std::sync::atomic::{AtomicU8, Ordering};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lang {
    ZhCn,
    EnUs,
    ZhTw,
    JaJp,
}

static ACTIVE_LANG: AtomicU8 = AtomicU8::new(0);

impl Lang {
    #[allow(dead_code)]
    pub fn code(self) -> &'static str {
        match self {
            Self::ZhCn => "zh-CN",
            Self::EnUs => "en-US",
            Self::ZhTw => "zh-TW",
            Self::JaJp => "ja-JP",
        }
    }

    fn to_u8(self) -> u8 {
        match self {
            Self::ZhCn => 0,
            Self::EnUs => 1,
            Self::ZhTw => 2,
            Self::JaJp => 3,
        }
    }

    fn from_u8(raw: u8) -> Self {
        match raw {
            0 => Self::ZhCn,
            2 => Self::ZhTw,
            3 => Self::JaJp,
            _ => Self::EnUs,
        }
    }
}

/// Update the active desktop language used by background runtime toasts and native overlays.
#[allow(dead_code)]
pub fn set_active_lang(lang: Lang) {
    ACTIVE_LANG.store(lang.to_u8(), Ordering::Relaxed);
}

/// Read the active desktop language without hitting disk.
#[allow(dead_code)]
pub fn active_lang() -> Lang {
    Lang::from_u8(ACTIVE_LANG.load(Ordering::Relaxed))
}

/// Pick localized copy across all 4 supported desktop languages.
#[allow(dead_code)]
pub fn pick<'a>(
    lang: Lang,
    zh_cn: &'a str,
    en_us: &'a str,
    zh_tw: &'a str,
    ja_jp: &'a str,
) -> &'a str {
    match lang {
        Lang::ZhCn => zh_cn,
        Lang::EnUs => en_us,
        Lang::ZhTw => zh_tw,
        Lang::JaJp => ja_jp,
    }
}

/// Resolve configured language (`"auto"`, `"zh-CN"`, `"en-US"`, `"zh-TW"`, `"ja-JP"`) to a concrete [`Lang`].
pub fn resolve_language(pref: &str) -> Lang {
    match pref.trim().to_lowercase().as_str() {
        "zh-cn" | "zh" | "zh_cn" => Lang::ZhCn,
        "zh-tw" | "zh-hk" | "zh_tw" => Lang::ZhTw,
        "ja-jp" | "ja" => Lang::JaJp,
        "en-us" | "en" | "en_us" => Lang::EnUs,
        _ => detect_system_language(),
    }
}

fn detect_system_language() -> Lang {
    #[cfg(target_os = "windows")]
    {
        #[allow(unsafe_code)]
        let lang_id = unsafe { windows::Win32::Globalization::GetUserDefaultUILanguage() };
        let primary = lang_id & 0x03FF;
        let sub = (lang_id >> 10) & 0x003F;
        match primary {
            0x04 => {
                // Chinese: 0x02 = PRC (Simplified), 0x04 = Singapore; 0x01 = Taiwan, 0x03 = HK
                if sub == 0x02 || sub == 0x04 {
                    Lang::ZhCn
                } else {
                    Lang::ZhTw
                }
            }
            0x11 => Lang::JaJp,
            _ => Lang::EnUs,
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        Lang::EnUs
    }
}

/// Native Win32 copy bundle used across tray tooltip, context menu, window titles, and overlay.
#[allow(dead_code)]
pub struct NativeStrings {
    pub control_center_title: &'static str,
    pub command_box_title: &'static str,
    pub tray_tooltip: &'static str,
    pub menu_open_command: &'static str,
    pub menu_open_control: &'static str,
    pub menu_teach_mode: &'static str,
    pub menu_stop_task: &'static str,
    pub menu_quit: &'static str,
    pub confirm_hint: &'static str,
    pub confirm_approve: &'static str,
    pub confirm_cancel: &'static str,
}

pub fn native_strings(lang: Lang) -> NativeStrings {
    match lang {
        Lang::ZhCn => NativeStrings {
            control_center_title: "Swoop 控制中心",
            command_box_title: "Swoop 快捷指令",
            tray_tooltip: "Swoop 桌面助手（连按两次 Esc 急停）",
            menu_open_command: "打开快捷指令栏",
            menu_open_control: "打开控制中心",
            menu_teach_mode: "教学指路模式（画框指引，由你点击）",
            menu_stop_task: "停止当前任务（双击 Esc）",
            menu_quit: "退出 Swoop",
            confirm_hint: "口头说「确认/取消」或点按钮 · 双击 Esc 急停",
            confirm_approve: "确认执行",
            confirm_cancel: "取消",
        },
        Lang::ZhTw => NativeStrings {
            control_center_title: "Swoop 控制中心",
            command_box_title: "Swoop 快捷指令",
            tray_tooltip: "Swoop 桌面助手（連按兩次 Esc 急停）",
            menu_open_command: "開啟快捷指令列",
            menu_open_control: "開啟控制中心",
            menu_teach_mode: "教學指路模式（畫框指引，由你點擊）",
            menu_stop_task: "停止目前任務（雙擊 Esc）",
            menu_quit: "結束 Swoop",
            confirm_hint: "口頭說「確認/取消」或點按鈕 · 雙擊 Esc 急停",
            confirm_approve: "確認執行",
            confirm_cancel: "取消",
        },
        Lang::JaJp => NativeStrings {
            control_center_title: "Swoop コントロールセンター",
            command_box_title: "Swoop コマンドパレット",
            tray_tooltip: "Swoop デスクトップアシスタント（Esc 2回で緊急停止）",
            menu_open_command: "コマンドパレットを開く",
            menu_open_control: "コントロールセンターを開く",
            menu_teach_mode: "ティーチモード（画面案内のみ）",
            menu_stop_task: "実行中のタスクを停止（Esc×2）",
            menu_quit: "Swoop を終了",
            confirm_hint: "「はい/キャンセル」と話すかクリック · Esc×2で停止",
            confirm_approve: "実行を承認",
            confirm_cancel: "キャンセル",
        },
        Lang::EnUs => NativeStrings {
            control_center_title: "Swoop Control Center",
            command_box_title: "Swoop Command Palette",
            tray_tooltip: "Swoop Desktop Assistant (Double-Esc to Stop)",
            menu_open_command: "Open Command Palette",
            menu_open_control: "Open Control Center",
            menu_teach_mode: "Teach Mode (Guide & Let Me Click)",
            menu_stop_task: "Stop Active Task (Double-Esc)",
            menu_quit: "Quit Swoop",
            confirm_hint: "Say 'confirm/cancel' or click · Double-Esc to stop",
            confirm_approve: "Approve",
            confirm_cancel: "Cancel",
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_language_preferences_and_returns_localized_copy() {
        assert_eq!(resolve_language("zh-CN"), Lang::ZhCn);
        assert_eq!(resolve_language("en-US"), Lang::EnUs);
        assert_eq!(resolve_language("zh-TW"), Lang::ZhTw);
        assert_eq!(resolve_language("ja-JP"), Lang::JaJp);
        assert_eq!(native_strings(Lang::ZhCn).menu_quit, "退出 Swoop");
        assert_eq!(native_strings(Lang::EnUs).menu_quit, "Quit Swoop");
        assert_eq!(native_strings(Lang::JaJp).confirm_approve, "実行を承認");
        assert_eq!(native_strings(Lang::EnUs).confirm_approve, "Approve");
        set_active_lang(Lang::JaJp);
        assert_eq!(active_lang(), Lang::JaJp);
        assert_eq!(pick(Lang::EnUs, "中", "EN", "繁", "日"), "EN");
    }

    #[test]
    fn control_center_html_has_theme_tokens_and_complete_4lang_i18n() {
        use std::collections::BTreeSet;

        let html = include_str!("../assets/ui/control_center.html");
        assert!(html.contains(":root {"), "light theme :root tokens missing");
        assert!(
            html.contains("[data-theme=\"dark\"] {"),
            "dark theme [data-theme=\"dark\"] tokens missing"
        );

        let i18n_start = html
            .find("const I18N = {")
            .expect("const I18N block must exist");
        let i18n_end = html[i18n_start..]
            .find("\n};")
            .map(|rel| i18n_start + rel)
            .expect("end of I18N block must exist");
        let block = &html[i18n_start..i18n_end];

        fn extract_keys(src: &str, lang: &str, next_lang: Option<&str>) -> BTreeSet<String> {
            let marker = format!("'{lang}': {{");
            let start = src
                .find(&marker)
                .unwrap_or_else(|| panic!("missing language block {lang}"))
                + marker.len();
            let end = next_lang
                .and_then(|nl| src[start..].find(&format!("'{nl}': {{")).map(|r| start + r))
                .unwrap_or(src.len());
            let slice = &src[start..end];
            let mut keys = BTreeSet::new();
            let bytes = slice.as_bytes();
            let mut i = 0;
            let mut in_str = false;
            let mut escaped = false;
            while i < bytes.len() {
                let b = bytes[i];
                if in_str {
                    if escaped {
                        escaped = false;
                    } else if b == b'\\' {
                        escaped = true;
                    } else if b == b'\'' {
                        in_str = false;
                    }
                    i += 1;
                    continue;
                }
                if b == b'\'' {
                    in_str = true;
                    i += 1;
                    continue;
                }
                if b.is_ascii_alphabetic() || b == b'_' {
                    let word_start = i;
                    while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_')
                    {
                        i += 1;
                    }
                    let word = &slice[word_start..i];
                    let mut j = i;
                    while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                        j += 1;
                    }
                    if j < bytes.len() && bytes[j] == b':' {
                        keys.insert(word.to_string());
                        i = j + 1;
                        continue;
                    }
                } else {
                    i += 1;
                }
            }
            keys
        }

        let zh_cn = extract_keys(block, "zh-CN", Some("en-US"));
        let en_us = extract_keys(block, "en-US", Some("zh-TW"));
        let zh_tw = extract_keys(block, "zh-TW", Some("ja-JP"));
        let ja_jp = extract_keys(block, "ja-JP", None);

        assert!(zh_cn.len() >= 275, "expected at least 275 zh-CN keys");
        assert_eq!(
            en_us,
            zh_cn,
            "en-US keys drifted from zh-CN: missing={:?}",
            zh_cn.difference(&en_us).collect::<Vec<_>>()
        );
        assert_eq!(
            zh_tw,
            zh_cn,
            "zh-TW keys drifted from zh-CN: missing={:?}",
            zh_cn.difference(&zh_tw).collect::<Vec<_>>()
        );
        assert_eq!(
            ja_jp,
            zh_cn,
            "ja-JP keys drifted from zh-CN: missing={:?}",
            zh_cn.difference(&ja_jp).collect::<Vec<_>>()
        );
    }
}
