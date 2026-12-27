//! Multi-language i18n resolution and native desktop copy (zh-CN / en-US / zh-TW / ja-JP).

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lang {
    ZhCn,
    EnUs,
    ZhTw,
    JaJp,
}

impl Lang {
    pub fn code(self) -> &'static str {
        match self {
            Self::ZhCn => "zh-CN",
            Self::EnUs => "en-US",
            Self::ZhTw => "zh-TW",
            Self::JaJp => "ja-JP",
        }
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
pub struct NativeStrings {
    pub control_center_title: &'static str,
    pub command_box_title: &'static str,
    pub tray_tooltip: &'static str,
    pub menu_open_command: &'static str,
    pub menu_open_control: &'static str,
    pub menu_teach_mode: &'static str,
    pub menu_stop_task: &'static str,
    pub menu_quit: &'static str,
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
    }
}
