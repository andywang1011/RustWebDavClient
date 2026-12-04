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
    pub const ALL: [(Self, &'static str); 3] = [
        (Self::Anonymous, "匿名访问"),
        (Self::Basic, "用户名 / 密码"),
        (Self::Bearer, "Bearer Token"),
    ];
}

/// Persisted connection settings.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ConnectionProfile {
    pub name: String,
    pub url: String,
    pub username: String,
    pub password: String,
    pub token: String,
    pub auth: AuthKind,
    pub accept_invalid_certs: bool,
}

impl ConnectionProfile {
    pub fn display_name(&self) -> &str {
        if self.name.is_empty() {
            "未命名连接"
        } else {
            &self.name
        }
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
