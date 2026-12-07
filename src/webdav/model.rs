use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use cpui::t;
use serde::{Deserialize, Serialize};

/// Authentication scheme used for a connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum AuthKind {
    #[default]
    Anonymous,
    Basic,
    Bearer,
}

impl AuthKind {
    /// Localized choices for the authentication select widget.
    pub fn all() -> [(Self, String); 3] {
        [
            (Self::Anonymous, t!("auth-anonymous").to_string()),
            (Self::Basic, t!("auth-basic").to_string()),
            (Self::Bearer, "Bearer Token".to_string()),
        ]
    }
}

/// How much of the dataset a mounted drive keeps on the local disk.
///
/// The variants follow the familiar rclone VFS cache modes. `Off` and
/// `Minimal` never queue a failed upload: the PUT error goes straight back to
/// the application and the handle's buffer is discarded on close. `Writes`
/// and `Full` keep the buffer and retry it in the background.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CacheMode {
    /// Write straight through; nothing survives the handle.
    Off,
    /// Reserved for a read cache, which this build does not implement.
    /// Kept in the enum so a later release can enable it without a config
    /// migration; the form never offers it.
    #[allow(dead_code)]
    Minimal,
    /// Keep un-uploaded writes and retry them. The pre-0.1.8 behaviour.
    #[default]
    Writes,
    /// Reserved together with [`Self::Minimal`].
    #[allow(dead_code)]
    Full,
}

impl CacheMode {
    /// Localized display name.
    pub fn label(self) -> String {
        match self {
            Self::Off => t!("cache-mode-off").to_string(),
            Self::Minimal => t!("cache-mode-minimal").to_string(),
            Self::Writes => t!("cache-mode-writes").to_string(),
            Self::Full => t!("cache-mode-full").to_string(),
        }
    }

    /// Modes the form offers today.
    ///
    /// `Minimal` and `Full` only differ from `Off` and `Writes` by a local
    /// read cache, which this build does not implement. Offering them would
    /// promise behaviour the drive cannot deliver, so they stay in the enum
    /// until such a cache ships.
    pub fn choices() -> Vec<(Self, String)> {
        [Self::Off, Self::Writes]
            .into_iter()
            .map(|mode| (mode, mode.label()))
            .collect()
    }

    /// Whether a failed upload is kept on disk and retried. When this is
    /// false the write buffer is a transaction: it never outlives the handle
    /// and never appears in `pending.json`.
    pub fn keeps_write_cache(self) -> bool {
        matches!(self, Self::Writes | Self::Full)
    }
}

/// Persisted connection settings.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ConnectionProfile {
    /// Stable identifier used to address one service across GUI restarts.
    #[serde(default)]
    pub id: String,
    pub name: String,
    pub url: String,
    pub username: String,
    pub password: String,
    pub token: String,
    pub auth: AuthKind,
    pub accept_invalid_certs: bool,
    /// Mount this service as a drive when the GUI starts.
    #[serde(default)]
    pub auto_mount: bool,
    /// Preferred drive letter, e.g. `X:`. Empty means "choose automatically".
    #[serde(default)]
    pub drive: String,
    /// Local caching mode. Absent (older config files) means `writes`, which
    /// is exactly how those versions behaved.
    #[serde(default)]
    pub cache_mode: CacheMode,
    /// A mode switch the user chose to postpone until the write queue drains.
    /// Applied by the GUI once that service has no queued uploads left.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_cache_mode: Option<CacheMode>,
}

static ID_COUNTER: AtomicU64 = AtomicU64::new(0);

impl ConnectionProfile {
    pub fn display_name(&self) -> String {
        if self.name.is_empty() {
            t!("common-unnamed-connection").to_string()
        } else {
            self.name.clone()
        }
    }

    /// Generate a stable id: `svc_` plus 16 hex digits derived from the
    /// current time and a process-local counter.
    pub fn new_id() -> String {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos() as u64;
        let seq = ID_COUNTER.fetch_add(1, Ordering::Relaxed);
        format!("svc_{now:08x}{seq:08x}")
    }
}

/// One resource returned by PROPFIND.
#[derive(Debug, Clone)]
pub struct DavItem {
    /// Absolute path within the collection, e.g. `/docs/report.pdf` or `/docs/`.
    pub path: String,
    /// Display name (last path segment).
    pub name: String,
    pub is_dir: bool,
    pub size: Option<u64>,
    /// Raw `DAV:getlastmodified` value; WebDAV servers use several formats.
    pub modified: Option<String>,
    pub content_type: Option<String>,
    /// Retained for conditional requests / change tracking.
    #[allow(dead_code)]
    pub etag: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_cache_mode_keeps_the_old_behaviour() {
        let mut value = serde_json::to_value(ConnectionProfile::default()).expect("profile json");
        value.as_object_mut().expect("object").remove("cache_mode");
        let profile: ConnectionProfile = serde_json::from_value(value).expect("legacy profile");
        assert_eq!(profile.cache_mode, CacheMode::Writes);
        assert!(profile.pending_cache_mode.is_none());
    }

    #[test]
    fn cache_modes_round_trip_as_lowercase_names() {
        for (mode, name) in [
            (CacheMode::Off, "\"off\""),
            (CacheMode::Minimal, "\"minimal\""),
            (CacheMode::Writes, "\"writes\""),
            (CacheMode::Full, "\"full\""),
        ] {
            assert_eq!(serde_json::to_string(&mode).expect("encode"), name);
            let decoded: CacheMode = serde_json::from_str(name).expect("decode");
            assert_eq!(decoded, mode);
        }
    }

    #[test]
    fn only_writes_and_full_keep_a_failed_upload() {
        assert!(!CacheMode::Off.keeps_write_cache());
        assert!(!CacheMode::Minimal.keeps_write_cache());
        assert!(CacheMode::Writes.keeps_write_cache());
        assert!(CacheMode::Full.keeps_write_cache());
    }

    #[test]
    fn the_form_offers_only_modes_this_build_can_honour() {
        let offered: Vec<CacheMode> = CacheMode::choices()
            .into_iter()
            .map(|(mode, _)| mode)
            .collect();
        assert_eq!(offered, vec![CacheMode::Off, CacheMode::Writes]);
    }
}
