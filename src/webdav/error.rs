use std::fmt;

use cpui::t;
use serde::{Deserialize, Serialize};

/// A failure from a WebDAV operation, with enough context for a user-facing message.
#[derive(Debug)]
pub enum DavError {
    /// The server answered with a non-success status.
    Http {
        status: u16,
        method: &'static str,
        detail: String,
    },
    /// Transport / TLS / connection failure.
    Transport(String),
    /// The response was not well-formed WebDAV XML.
    Xml(String),
    /// The endpoint or a remote path could not be parsed.
    InvalidUrl(String),
    /// A local file operation failed.
    Io(String),
    /// A `multistatus` response did not contain the expected `propstat`.
    Protocol(String),
    /// The user cancelled an in-flight transfer.
    Cancelled,
}

impl fmt::Display for DavError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DavError::Http {
                status,
                method,
                detail,
            } => write!(
                f,
                "{}",
                t!(
                    "dav-http-failed",
                    method = *method,
                    status = *status,
                    error = detail
                )
            ),
            DavError::Transport(e) => write!(f, "{}", t!("dav-network-failed", error = e)),
            DavError::Xml(e) => write!(f, "{}", t!("dav-xml-failed", error = e)),
            DavError::InvalidUrl(e) => write!(f, "{}", t!("dav-invalid-url", error = e)),
            DavError::Io(e) => write!(f, "{}", t!("dav-io-failed", error = e)),
            DavError::Protocol(e) => write!(f, "{}", t!("dav-protocol-failed", error = e)),
            DavError::Cancelled => write!(f, "{}", t!("dav-cancelled")),
        }
    }
}

/// A coarse, user-facing reason for a failed operation. Keeps the full
/// `DavError` available for logs while letting the UI say something precise
/// (for example "wrong password" instead of "server unreachable").
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ErrorCategory {
    /// 401 / 403 — credentials were rejected by the server.
    Authentication,
    /// Connection, DNS or TLS failure — the server could not be reached.
    Network,
    /// Bad URL, malformed XML, protocol mismatch, local I/O, other HTTP status.
    Other,
}

impl ErrorCategory {
    /// Stable, locale-independent machine code. Matches the serde representation
    /// written to status files, so logs and status files share one vocabulary.
    pub fn code(self) -> &'static str {
        match self {
            Self::Authentication => "authentication",
            Self::Network => "network",
            Self::Other => "other",
        }
    }

    /// A short label suitable for a service card badge.
    pub fn label(self) -> String {
        match self {
            Self::Authentication => t!("badge-auth-failed").to_string(),
            Self::Network => t!("badge-network-failed").to_string(),
            Self::Other => t!("badge-connection-failed").to_string(),
        }
    }
}

/// A precise title for a failed mount, derived from the structured category
/// rather than from localised message text. Reused by the Windows system
/// notification and the in-app toast so both channels name the same cause.
pub fn mount_failure_title(category: ErrorCategory) -> String {
    match category {
        ErrorCategory::Authentication => t!("badge-auth-failed").to_string(),
        ErrorCategory::Network => t!("badge-network-failed").to_string(),
        ErrorCategory::Other => t!("title-mount-failed").to_string(),
    }
}

/// The title and body shared by every mount-failure notification. The title
/// carries the failure category and the body always names the service and the
/// concrete reason, so the system notification and the in-app toast read
/// identically for the same failure.
pub fn mount_failure_text(category: ErrorCategory, name: &str, error: &str) -> (String, String) {
    (
        mount_failure_title(category),
        t!("status-mount-failed", name = name, error = error).to_string(),
    )
}

impl DavError {
    pub fn category(&self) -> ErrorCategory {
        match self {
            DavError::Http {
                status: 401 | 403, ..
            } => ErrorCategory::Authentication,
            DavError::Transport(_) => ErrorCategory::Network,
            _ => ErrorCategory::Other,
        }
    }

    /// True for 401/403. Callers must not retry these automatically: repeated
    /// bad credentials can get the client IP blocked by the server.
    pub fn is_auth(&self) -> bool {
        self.category() == ErrorCategory::Authentication
    }

    /// True for HTTP 404 on the configured WebDAV root. That means the
    /// address/path is wrong, so retrying cannot help; callers should suspend
    /// until the configuration changes instead of backing off.
    pub fn is_not_found(&self) -> bool {
        matches!(self, DavError::Http { status: 404, .. })
    }
}

impl std::error::Error for DavError {}

impl From<reqwest::Error> for DavError {
    fn from(err: reqwest::Error) -> Self {
        if err.is_builder() {
            DavError::InvalidUrl(err.to_string())
        } else {
            DavError::Transport(err.to_string())
        }
    }
}

impl From<url::ParseError> for DavError {
    fn from(err: url::ParseError) -> Self {
        DavError::InvalidUrl(err.to_string())
    }
}

impl From<roxmltree::Error> for DavError {
    fn from(err: roxmltree::Error) -> Self {
        DavError::Xml(err.to_string())
    }
}

impl From<std::io::Error> for DavError {
    fn from(err: std::io::Error) -> Self {
        DavError::Io(err.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::{DavError, ErrorCategory};

    #[test]
    fn auth_statuses_are_classified_as_authentication() {
        crate::i18n::install();
        for status in [401, 403] {
            let error = DavError::Http {
                status,
                method: "PROPFIND",
                detail: "Unauthorized".into(),
            };
            assert_eq!(error.category(), ErrorCategory::Authentication);
            assert_eq!(error.category().label(), "用户名或密码错误");
        }
    }

    #[test]
    fn transport_failures_are_classified_as_network() {
        crate::i18n::install();
        let error = DavError::Transport("connection refused".into());
        assert_eq!(error.category(), ErrorCategory::Network);
        assert_eq!(error.category().label(), "服务器不可达");
        assert_eq!(error.to_string(), "网络连接失败：connection refused");
    }

    #[test]
    fn other_statuses_are_not_mistaken_for_auth_or_network() {
        crate::i18n::install();
        let error = DavError::Http {
            status: 500,
            method: "PROPFIND",
            detail: "Server Error".into(),
        };
        assert_eq!(error.category(), ErrorCategory::Other);
        assert_eq!(error.category().label(), "连接失败");
        assert!(!error.is_not_found());
    }

    #[test]
    fn error_category_codes_are_stable_and_match_serde() {
        assert_eq!(ErrorCategory::Authentication.code(), "authentication");
        assert_eq!(ErrorCategory::Network.code(), "network");
        assert_eq!(ErrorCategory::Other.code(), "other");
        assert_eq!(
            serde_json::to_string(&ErrorCategory::Authentication).unwrap(),
            "\"authentication\""
        );
        assert_eq!(
            serde_json::to_string(&ErrorCategory::Network).unwrap(),
            "\"network\""
        );
        assert_eq!(
            serde_json::to_string(&ErrorCategory::Other).unwrap(),
            "\"other\""
        );
    }

    #[test]
    fn not_found_is_a_config_error_not_an_auth_failure() {
        let error = DavError::Http {
            status: 404,
            method: "PROPFIND",
            detail: "Not Found".into(),
        };
        assert!(error.is_not_found());
        assert!(!error.is_auth());
        assert_eq!(error.category(), ErrorCategory::Other);
    }
}
