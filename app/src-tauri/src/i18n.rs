//! SwiftDL-owned native text. File names, paths and upstream errors stay verbatim.

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Language {
    English,
    SimplifiedChinese,
}

pub fn language(saved: &str) -> Language {
    if saved == "zh-CN" {
        Language::SimplifiedChinese
    } else {
        Language::English
    }
}

pub fn text(language: Language, key: &'static str) -> &'static str {
    match (language, key) {
        (Language::SimplifiedChinese, "tray.open") => "打开 SwiftDL",
        (Language::SimplifiedChinese, "tray.quit") => "退出 SwiftDL",
        (Language::SimplifiedChinese, "tray.noLimit") => "忽略速度限制",
        (Language::SimplifiedChinese, "download.new") => "新建下载",
        (Language::SimplifiedChinese, "download.complete") => "下载完成",
        (Language::SimplifiedChinese, "download.unpacked") => "解压完成",
        (Language::SimplifiedChinese, "download.unpackFailed") => "无法解压",
        (Language::SimplifiedChinese, "download.allFinished") => "所有下载已完成",
        (Language::SimplifiedChinese, "download.continue") => "将使用新链接继续下载",
        (Language::SimplifiedChinese, "power.sleep") => "电脑将在几秒后进入睡眠。",
        (Language::SimplifiedChinese, "power.shutdownSoon") => "电脑即将关机。",
        (Language::SimplifiedChinese, "power.shutdown") => {
            "电脑将在 60 秒后关机。要取消，请运行：shutdown /a"
        }
        (_, "tray.open") => "Open SwiftDL",
        (_, "tray.quit") => "Quit SwiftDL",
        (_, "tray.noLimit") => "Ignore speed limit",
        (_, "download.new") => "New download",
        (_, "download.complete") => "Download complete",
        (_, "download.unpacked") => "Unpacked",
        (_, "download.unpackFailed") => "Couldn't unpack",
        (_, "download.allFinished") => "Downloads finished",
        (_, "download.continue") => "Continuing with the new link",
        (_, "power.sleep") => "Going to sleep in a few seconds.",
        (_, "power.shutdownSoon") => "Shutting down soon.",
        (_, "power.shutdown") => "Shutting down in 60 seconds. To cancel, run: shutdown /a",
        _ => unreachable!("unknown native message: {key}"),
    }
}

pub fn saved_text(saved: &str, key: &'static str) -> &'static str {
    text(language(saved), key)
}

pub fn power_text(saved: &str, kind: &str) -> &'static str {
    if kind == "sleep" {
        return saved_text(saved, "power.sleep");
    }
    #[cfg(windows)]
    return saved_text(saved, "power.shutdown");
    #[cfg(not(windows))]
    return saved_text(saved, "power.shutdownSoon");
}

pub fn unpacked_body(saved: &str, name: &str, directory: &str) -> String {
    match language(saved) {
        Language::SimplifiedChinese => format!("{name} 已解压到 {directory}"),
        Language::English => format!("{name} is in {directory}"),
    }
}

pub fn continue_body(saved: &str, name: &str) -> String {
    match language(saved) {
        Language::SimplifiedChinese => format!("{name} 将从上次停止的位置继续下载。"),
        Language::English => format!("{name} picks up where it stopped."),
    }
}

pub fn expired_link_error(saved: &str, original: &str) -> String {
    match language(saved) {
        Language::SimplifiedChinese => format!("链接已过期。请在网站上重新点击下载，SwiftDL 将从此处继续。({original})"),
        Language::English => format!("The link expired. Click the download on the website again and SwiftDL continues from here. ({original})"),
    }
}

#[cfg(test)]
mod tests {
    use super::{Language, language, power_text, saved_text, unpacked_body};

    const KEYS: &[&str] = &[
        "tray.open",
        "tray.quit",
        "tray.noLimit",
        "download.new",
        "download.complete",
        "download.unpacked",
        "download.unpackFailed",
        "download.allFinished",
        "download.continue",
        "power.sleep",
        "power.shutdown",
        "power.shutdownSoon",
    ];

    #[test]
    fn only_saved_simplified_chinese_selects_chinese() {
        assert_eq!(language("zh-CN"), Language::SimplifiedChinese);
        for saved in ["en", "", "zh", "zh-CN-x", "English"] {
            assert_eq!(language(saved), Language::English);
        }
    }

    #[test]
    fn native_messages_have_english_and_chinese_text() {
        for key in KEYS {
            let en = saved_text("en", key);
            let zh = saved_text("zh-CN", key);
            assert!(!en.is_empty(), "missing English message: {key}");
            assert!(!zh.is_empty(), "missing Chinese message: {key}");
            assert_ne!(en, zh, "untranslated native message: {key}");
        }
    }

    #[test]
    fn unpack_body_keeps_the_file_name_and_path_verbatim() {
        assert_eq!(unpacked_body("zh-CN", "原 文件.zip", "/tmp/输出 目录"), "原 文件.zip 已解压到 /tmp/输出 目录");
        assert_eq!(unpacked_body("en", "file.zip", "/tmp/folder name"), "file.zip is in /tmp/folder name");
    }

    #[test]
    fn continue_body_keeps_the_file_name_verbatim() {
        assert_eq!(super::continue_body("zh-CN", "原 文件.zip"), "原 文件.zip 将从上次停止的位置继续下载。");
        assert_eq!(super::continue_body("en", "file.zip"), "file.zip picks up where it stopped.");
    }

    #[test]
    fn expired_link_keeps_the_original_error_verbatim() {
        for (saved, prefix) in [("en", "The link expired."), ("zh-CN", "链接已过期。")] {
            let text = super::expired_link_error(saved, "server returned 403 Forbidden");
            assert!(text.starts_with(prefix), "{text}");
            assert!(text.ends_with("server returned 403 Forbidden)"), "{text}");
        }
    }

    #[test]
    fn power_shutdown_matches_the_platform_command() {
        for saved in ["en", "zh-CN"] {
            if cfg!(windows) {
                assert!(power_text(saved, "shutdown").contains("shutdown /a"));
            } else {
                assert!(!power_text(saved, "shutdown").contains("shutdown /a"));
                assert!(!power_text(saved, "shutdown").contains("60"));
            }
        }
    }
}
