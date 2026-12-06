//! Application translations backed by cpui's Fluent i18n support.
//!
//! Simplified Chinese is the only (source) language for now. Keeping every
//! user-facing string in `locales/zh-CN/app.ftl` means adding a language later
//! is a matter of adding one file, without touching widget code.

use std::sync::Once;

use cpui::i18n::Translations;

const APP_FTL: &str = include_str!("../locales/zh-CN/app.ftl");

/// A fresh catalog, used both at startup and by the completeness test.
pub fn translations() -> Translations {
    Translations::new().add("zh-CN", APP_FTL)
}

static INSTALLED: Once = Once::new();

/// Install once per process. Safe to call from `main` and from unit tests.
pub fn install() {
    INSTALLED.call_once(|| translations().install());
}

#[cfg(test)]
mod tests {
    use cpui::t;

    use super::translations;

    #[test]
    fn translations_are_complete() {
        assert_eq!(translations().check(), Vec::<String>::new());
    }

    #[test]
    fn messages_render_in_source_language() {
        super::install();
        assert_eq!(t!("badge-unmounted").to_string(), "未挂载");
        assert_eq!(t!("status-items-count", count = 3).to_string(), "3 个项目");
    }
}
