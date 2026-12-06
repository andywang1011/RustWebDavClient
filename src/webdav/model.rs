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
