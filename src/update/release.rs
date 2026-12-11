//! GitHub release response model.
//!
//! Only the fields needed for an update notice are deserialized. The `assets`
//! array is deliberately absent because the client never downloads a release.

use serde::Deserialize;

use super::version::is_newer as compare_versions;

/// The subset of a GitHub release that an update notice needs.
#[derive(Debug, Clone, Deserialize)]
pub struct ReleaseInfo {
    /// Tag as published, for example `v0.2.0`.
    pub tag_name: String,
    /// Publication timestamp in RFC 3339 form.
    #[serde(default)]
    pub published_at: String,
}

impl ReleaseInfo {
    /// Return whether this release is strictly newer than the local version.
    pub fn is_newer_than(&self, local: &str) -> Result<bool, String> {
        compare_versions(&self.tag_name, local)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_the_fields_the_notice_needs() {
        let json = r#"{
            "tag_name": "v0.2.0",
            "name": "v0.2.0",
            "draft": false,
            "prerelease": false,
            "published_at": "2026-12-10T08:26:45Z",
            "html_url": "https://github.com/andywang1011/RustWebDavClient/releases/tag/v0.2.0",
            "assets": []
        }"#;
        let release: ReleaseInfo = serde_json::from_str(json).unwrap();
        assert_eq!(release.tag_name, "v0.2.0");
        assert_eq!(release.published_at, "2026-12-10T08:26:45Z");
    }

    #[test]
    fn tolerates_a_missing_published_at() {
        let release: ReleaseInfo = serde_json::from_str(r#"{"tag_name":"v0.2.1"}"#).unwrap();
        assert_eq!(release.tag_name, "v0.2.1");
        assert_eq!(release.published_at, "");
    }

    #[test]
    fn rejects_a_response_without_a_tag() {
        assert!(serde_json::from_str::<ReleaseInfo>(r#"{"name":"v0.2.1"}"#).is_err());
    }

    #[test]
    fn compares_the_parsed_release_against_a_local_version() {
        let release: ReleaseInfo = serde_json::from_str(r#"{"tag_name":"v0.2.1"}"#).unwrap();
        assert!(release.is_newer_than("0.2.0").unwrap());
        assert!(!release.is_newer_than("0.2.1").unwrap());
        assert!(!release.is_newer_than("0.3.0").unwrap());
    }
}
