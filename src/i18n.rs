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

    /// Every literal `t!("key")` in the source must exist in both catalogs.
    /// `t!` accepts an expression, so a renamed key cannot be caught at
    /// compile time; this test closes that gap without a regex dependency.
    #[test]
    fn all_literal_message_keys_exist() {
        use std::collections::BTreeSet;
        use std::fs;
        use std::path::{Path, PathBuf};

        fn catalog_keys(ftl: &str) -> BTreeSet<String> {
            ftl.lines()
                .filter_map(|line| {
                    let line = line.trim();
                    if line.is_empty() || line.starts_with('#') {
                        return None;
                    }
                    line.split_once('=').map(|(key, _)| key.trim().to_owned())
                })
                .collect()
        }

        fn collect_rs(dir: &Path, out: &mut Vec<PathBuf>) {
            for entry in fs::read_dir(dir).expect("read source directory") {
                let path = entry.expect("directory entry").path();
                if path.is_dir() {
                    collect_rs(&path, out);
                } else if path.extension().and_then(|ext| ext.to_str()) == Some("rs") {
                    out.push(path);
                }
            }
        }

        /// Scan for `t!` followed by an optional whitespace and a quoted key.
        /// Line and block comments are skipped: documentation examples such
        /// as `t!("key")` are not real catalog references.
        fn literal_keys(source: &str) -> Vec<String> {
            let bytes = source.as_bytes();
            let mut keys = Vec::new();
            let mut i = 0;
            let mut in_block_comment = false;
            while i + 1 < bytes.len() {
                if in_block_comment {
                    if bytes[i] == b'*' && bytes.get(i + 1) == Some(&b'/') {
                        in_block_comment = false;
                        i += 2;
                        continue;
                    }
                    i += 1;
                    continue;
                }
                if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'*') {
                    in_block_comment = true;
                    i += 2;
                    continue;
                }
                if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'/') {
                    while i < bytes.len() && bytes[i] != b'\n' {
                        i += 1;
                    }
                    continue;
                }
                // A macro name starts at an identifier boundary; skip the
                // `t!` inside longer names and inside string literals.
                let boundary =
                    i == 0 || !(bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_');
                if boundary && bytes[i] == b't' && bytes[i + 1] == b'!' {
                    let mut j = i + 2;
                    while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                        j += 1;
                    }
                    if j < bytes.len() && bytes[j] == b'(' {
                        j += 1;
                        while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                            j += 1;
                        }
                        if j < bytes.len() && bytes[j] == b'"' {
                            j += 1;
                            let start = j;
                            while j < bytes.len() && bytes[j] != b'"' {
                                j += 1;
                            }
                            if j < bytes.len() {
                                keys.push(source[start..j].to_owned());
                                i = j;
                            }
                        }
                    }
                }
                i += 1;
            }
            keys
        }

        let zh = catalog_keys(super::ZH_FTL);
        let en = catalog_keys(super::EN_FTL);
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut files = Vec::new();
        collect_rs(&root, &mut files);

        let mut missing = Vec::new();
        for file in files {
            let source = fs::read_to_string(&file).expect("read source file");
            for key in literal_keys(&source) {
                if !zh.contains(&key) {
                    missing.push(format!("zh-CN: {key} (in {})", file.display()));
                }
                if !en.contains(&key) {
                    missing.push(format!("en-US: {key} (in {})", file.display()));
                }
            }
        }
        missing.sort();
        missing.dedup();
        assert!(
            missing.is_empty(),
            "message keys missing from catalogs:\n{}",
            missing.join("\n")
        );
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
