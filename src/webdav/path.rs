//! Remote path helpers: normalization, percent-encoding and URL joining.

use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, percent_decode_str, utf8_percent_encode};

/// RFC 3986 unreserved characters plus the path separator.
const PATH_SEGMENT: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'~')
    .remove(b'/');

/// Percent-encode a remote path while keeping `/` intact.
pub fn encode_path(path: &str) -> String {
    utf8_percent_encode(path, PATH_SEGMENT).to_string()
}

/// Decode an `href` value from a PROPFIND response.
pub fn decode_href(href: &str) -> String {
    percent_decode_str(href).decode_utf8_lossy().into_owned()
}

/// Normalize a remote path: forward slashes, leading slash, no trailing slash (except root).
pub fn normalize(path: &str) -> String {
    let mut value = path.trim().replace('\\', "/");
    while value.contains("//") {
        value = value.replace("//", "/");
    }
    if !value.starts_with('/') {
        value.insert(0, '/');
    }
    while value.len() > 1 && value.ends_with('/') {
        value.pop();
    }
    value
}

/// Join a directory path and a child name.
pub fn join(dir: &str, name: &str) -> String {
    let dir = normalize(dir);
    let name = name.trim().trim_matches('/');
    if dir == "/" {
        normalize(&format!("/{name}"))
    } else {
        normalize(&format!("{dir}/{name}"))
    }
}

/// Parent directory of a path; `None` for the collection root.
pub fn parent(path: &str) -> Option<String> {
    let path = normalize(path);
    if path == "/" {
        return None;
    }
    let idx = path.rfind('/').unwrap_or(0);
    if idx == 0 {
        Some("/".to_owned())
    } else {
        Some(path[..idx].to_owned())
    }
}

/// Last segment of a path.
pub fn file_name(path: &str) -> &str {
    let path = path.trim_end_matches('/');
    path.rsplit('/').next().unwrap_or("")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_paths() {
        assert_eq!(normalize("docs\\sub/"), "/docs/sub");
        assert_eq!(normalize(""), "/");
        assert_eq!(normalize("/a//b"), "/a/b");
    }

    #[test]
    fn joins_and_finds_parent() {
        assert_eq!(join("/", "report.pdf"), "/report.pdf");
        assert_eq!(join("/docs", "sub"), "/docs/sub");
        assert_eq!(parent("/docs/sub/file.txt"), Some("/docs/sub".into()));
        assert_eq!(parent("/"), None);
        assert_eq!(file_name("/docs/a.txt"), "a.txt");
    }

    #[test]
    fn encodes_only_reserved_characters() {
        assert_eq!(
            encode_path("/我的 文档/a+b#1.txt"),
            "/%E6%88%91%E7%9A%84%20%E6%96%87%E6%A1%A3/a%2Bb%231.txt"
        );
    }
}
