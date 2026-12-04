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
