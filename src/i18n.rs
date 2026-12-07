//! Application translations backed by cpui's Fluent i18n support.
//!
//! Simplified Chinese is the source language; English is the second catalog.
//! Every user-facing string lives in the `locales` files, so adding another
//! language is a matter of adding one file, without touching widget code.

use std::sync::Once;

use cpui::i18n::Translations;
use cpui::t;

const ZH_FTL: &str = include_str!("../locales/zh-CN/app.ftl");
const EN_FTL: &str = include_str!("../locales/en-US/app.ftl");

/// The catalog, source language first so missing messages fall back to it.
pub fn translations() -> Translations {
    Translations::new()
        .add("zh-CN", ZH_FTL)
        .add("en-US", EN_FTL)
}

static INSTALLED: Once = Once::new();

/// Install once per process. Safe to call from `main` and from unit tests.
///
/// cpui picks the initial language from the OS preferences, which makes tests
/// and CLI output depend on the machine locale (English on CI runners, Chinese
/// locally). Pin the source language here so behaviour is deterministic; the
/// GUI then applies the user's saved preference explicitly in
/// `ClientApp::new()` via `set_language`.
pub fn install() {
    INSTALLED.call_once(|| {
        translations().install();
        cpui::i18n::set_language("zh-CN");
    });
}

/// A language's display name, written in that language itself. Unknown tags
/// fall back to the tag so the menu always has a usable label.
pub fn language_label(tag: &str) -> String {
    match tag {
        "zh-CN" => t!("lang-zh-CN").to_string(),
        "en-US" => t!("lang-en-US").to_string(),
        other => other.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use cpui::t;

    use super::translations;

    #[test]
    fn translations_are_complete() {
        assert_eq!(translations().check(), Vec::<String>::new());
    }

    // Language is process-global: keep every assertion in one test so parallel
    // tests cannot observe a half-switched catalog.
    #[test]
    fn messages_render_in_both_languages() {
        super::install();
        cpui::i18n::set_language("zh-CN");
        assert_eq!(t!("badge-unmounted").to_string(), "未挂载");
        assert_eq!(t!("status-items-count", count = 3).to_string(), "3 个项目");
        assert_eq!(t!("cache-mode-writes").to_string(), "缓存写入（自动重试）");
        assert_eq!(
            t!("dlg-cache-switch-body", mode = "off", count = 2).to_string(),
            "该服务还有 2 个文件没有上传完成。切换到 “off” 后，新的写入将不再排队重试。"
        );
        // Two placeholders in one message: a renamed argument would leave the
        // literal "{ $files }" on the card instead of a number.
        assert_eq!(
            t!("svc-cache-tooltip", size = "1.5 MB", files = 3).to_string(),
            "暂存数据：1.5 MB（3 个文件），含尚未上传的文件"
        );
        assert_eq!(
            t!("dlg-delete-service-cache", size = "1.5 MB", files = 3).to_string(),
            "将一并删除 1.5 MB 暂存数据（3 个文件）。"
        );

        cpui::i18n::set_language("en-US");
        assert_eq!(t!("badge-unmounted").to_string(), "Not mounted");
        assert_eq!(t!("menu-language").to_string(), "Language");
        assert_eq!(t!("lang-zh-CN").to_string(), "简体中文");
        assert_eq!(t!("cache-mode-off").to_string(), "No cache (write through)");
        assert_eq!(
            t!("svc-cache-tooltip", size = "1.5 MB", files = 3).to_string(),
            "Staged data: 1.5 MB in 3 file(s), including uploads not yet sent"
        );

        cpui::i18n::set_language("zh-CN");
    }
}
