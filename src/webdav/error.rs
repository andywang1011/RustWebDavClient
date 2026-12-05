use std::fmt;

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
}

impl fmt::Display for DavError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DavError::Http {
                status,
                method,
                detail,
            } => write!(f, "{method} 失败：HTTP {status} {detail}"),
            DavError::Transport(e) => write!(f, "网络连接失败：{e}"),
            DavError::Xml(e) => write!(f, "服务器返回的 XML 无法解析：{e}"),
            DavError::InvalidUrl(e) => write!(f, "地址无效：{e}"),
            DavError::Io(e) => write!(f, "本地文件操作失败：{e}"),
            DavError::Protocol(e) => write!(f, "服务器响应不符合 WebDAV 规范：{e}"),
        }
    }
}

/// A coarse, user-facing reason for a failed operation. Keeps the full
/// `DavError` available for logs while letting the UI say something precise
/// (for example "wrong password" instead of "server unreachable").
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorCategory {
    /// 401 / 403 — credentials were rejected by the server.
    Authentication,
    /// Connection, DNS or TLS failure — the server could not be reached.
    Network,
    /// Bad URL, malformed XML, protocol mismatch, local I/O, other HTTP status.
    Other,
}

impl ErrorCategory {
    /// A short label suitable for a service card badge.
    pub fn label(self) -> &'static str {
        match self {
            Self::Authentication => "用户名或密码错误",
            Self::Network => "服务器不可达",
            Self::Other => "连接失败",
        }
    }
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
        let error = DavError::Transport("connection refused".into());
        assert_eq!(error.category(), ErrorCategory::Network);
        assert_eq!(error.category().label(), "服务器不可达");
    }

    #[test]
    fn other_statuses_are_not_mistaken_for_auth_or_network() {
        let error = DavError::Http {
            status: 500,
            method: "PROPFIND",
            detail: "Server Error".into(),
        };
        assert_eq!(error.category(), ErrorCategory::Other);
        assert_eq!(error.category().label(), "连接失败");
    }
}
