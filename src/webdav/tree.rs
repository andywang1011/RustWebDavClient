//! Iterative directory-tree download.
//!
//! The browser's single-file GET cannot download a WebDAV collection. This
//! module walks a collection with `Depth: 1` PROPFIND requests using an
//! explicit stack, so deep trees cannot overflow the call stack and no single
//! request asks the server for an unbounded listing. Two hard limits bound the
//! total work, cancellation is checked on every step, and existing local files
//! whose size matches the server's reported size are reused.

use std::collections::HashSet;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use cpui::t;

use super::client::DavClient;
use super::error::DavError;
use super::path::{file_name, normalize};

/// Maximum number of nested subdirectories below the selected folder.
pub const MAX_DEPTH: u8 = 10;
/// Maximum number of remote entries (files plus directories) visited in one run.
pub const MAX_ENTRIES: usize = 10_000;

/// Progress snapshot emitted while a directory tree is being downloaded.
#[derive(Debug, Clone)]
pub struct TreeProgress {
    pub files: u64,
    pub dirs: u64,
    pub current: String,
    pub done: u64,
    pub total: u64,
}

/// Outcome of a completed tree download, including partial failures.
#[derive(Debug, Default)]
pub struct TreeStats {
    pub root: PathBuf,
    pub files: u64,
    pub dirs: u64,
    pub skipped: u64,
    pub failures: Vec<String>,
}

/// Why a tree download stopped before finishing.
#[derive(Debug)]
pub enum TreeError {
    Cancelled,
    DepthLimit(u8),
    EntryLimit(usize),
    Failed { message: String },
}

impl fmt::Display for TreeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Cancelled => write!(f, "{}", t!("dav-cancelled")),
            Self::DepthLimit(limit) => write!(f, "{}", t!("err-tree-depth-limit", limit = *limit)),
            Self::EntryLimit(limit) => write!(f, "{}", t!("err-tree-entry-limit", limit = *limit)),
            Self::Failed { message } => write!(f, "{message}"),
        }
    }
}

struct PendingDir {
    remote: String,
    local: PathBuf,
    depth: u8,
}

/// Convert a remote name into a single safe Windows path segment.
pub fn safe_segment(name: &str) -> String {
    const RESERVED: &[char] = &['<', '>', ':', '"', '/', '\\', '|', '?', '*'];
    const DEVICES: &[&str] = &[
        "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7",
        "COM8", "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
    ];

    let mut out = String::with_capacity(name.len());
    for ch in name.chars() {
        if RESERVED.contains(&ch) || ch.is_control() {
            out.push('_');
        } else {
            out.push(ch);
        }
    }
    let trimmed = out.trim_end_matches([' ', '.']);
    let value = if trimmed.is_empty() {
        "_".to_owned()
    } else {
        trimmed.to_owned()
    };
    let stem = value.split('.').next().unwrap_or("").to_ascii_uppercase();
    if value == "." || value == ".." || DEVICES.contains(&stem.as_str()) {
        format!("_{value}")
    } else {
        value
    }
}

/// Download `remote` as a local folder tree below `parent`.
///
/// The root folder is named after the last segment of `remote`. Already
/// downloaded files whose local size matches `DAV:getcontentlength` are kept
/// without another GET, so a cancelled run can be resumed by starting again.
pub fn download_tree<F>(
    client: &DavClient,
    remote: &str,
    parent: &Path,
    cancel: &AtomicBool,
    mut on_progress: F,
) -> Result<TreeStats, TreeError>
where
    F: FnMut(TreeProgress),
{
    let root_remote = normalize(remote);
    let root_name = safe_segment(file_name(&root_remote));
    let root_name = if root_name.is_empty() {
        "download".to_owned()
    } else {
        root_name
    };
    let root_local = parent.join(root_name);
    let mut stats = TreeStats {
        root: root_local.clone(),
        ..TreeStats::default()
    };

    if cancel.load(Ordering::Relaxed) {
        return Err(TreeError::Cancelled);
    }
    if let Err(err) = std::fs::create_dir_all(&root_local) {
        return Err(TreeError::Failed {
            message: err.to_string(),
        });
    }

    let mut visited = HashSet::new();
    visited.insert(root_remote.clone());
    let mut stack = vec![PendingDir {
        remote: root_remote.clone(),
        local: root_local,
        depth: 0,
    }];
    let mut entries = 0usize;

    while let Some(dir) = stack.pop() {
        if cancel.load(Ordering::Relaxed) {
            return Err(TreeError::Cancelled);
        }
        let items = match client.list(&dir.remote, 1) {
            Ok(items) => items,
            Err(err) => {
                let message = format!("{}: {}", dir.remote, err);
                if dir.remote == root_remote {
                    return Err(TreeError::Failed { message });
                }
                stats.failures.push(message);
                continue;
            }
        };

        let mut subdirs = Vec::new();
        for item in items {
            if cancel.load(Ordering::Relaxed) {
                return Err(TreeError::Cancelled);
            }
            entries += 1;
            if entries > MAX_ENTRIES {
                return Err(TreeError::EntryLimit(MAX_ENTRIES));
            }
            let child_remote = normalize(&item.path);
            if !visited.insert(child_remote.clone()) {
                continue;
            }
            let child_local = dir.local.join(safe_segment(&item.name));
            if item.is_dir {
                if dir.depth >= MAX_DEPTH {
                    return Err(TreeError::DepthLimit(MAX_DEPTH));
                }
                if let Err(err) = std::fs::create_dir_all(&child_local) {
                    stats.failures.push(format!("{}: {}", item.path, err));
                    continue;
                }
                stats.dirs += 1;
                on_progress(TreeProgress {
                    files: stats.files,
                    dirs: stats.dirs,
                    current: item.name,
                    done: 0,
                    total: 0,
                });
                subdirs.push(PendingDir {
                    remote: child_remote,
                    local: child_local,
                    depth: dir.depth + 1,
                });
            } else {
                if let Some(expected) = item.size
                    && child_local.is_file()
                    && std::fs::metadata(&child_local).is_ok_and(|m| m.len() == expected)
                {
                    stats.files += 1;
                    stats.skipped += 1;
                    on_progress(TreeProgress {
                        files: stats.files,
                        dirs: stats.dirs,
                        current: item.name,
                        done: expected,
                        total: expected,
                    });
                    continue;
                }
                on_progress(TreeProgress {
                    files: stats.files,
                    dirs: stats.dirs,
                    current: item.name.clone(),
                    done: 0,
                    total: item.size.unwrap_or(0),
                });
                let result = client.download_cancellable(
                    &item.path,
                    &child_local,
                    cancel,
                    |done, total| {
                        on_progress(TreeProgress {
                            files: stats.files,
                            dirs: stats.dirs,
                            current: item.name.clone(),
                            done,
                            total,
                        });
                    },
                );
                match result {
                    Ok(()) => stats.files += 1,
                    Err(DavError::Cancelled) => return Err(TreeError::Cancelled),
                    Err(err) => stats.failures.push(format!("{}: {}", item.path, err)),
                }
            }
        }
        // The stack is LIFO; pushing in reverse keeps directory order natural.
        stack.extend(subdirs.into_iter().rev());
    }

    Ok(stats)
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::net::TcpListener;

    use super::*;
    use crate::webdav::{AuthKind, ConnectionProfile};

    const ROOT_LISTING: &str = "<?xml version=\"1.0\" encoding=\"utf-8\"?>\
<d:multistatus xmlns:d=\"DAV:\">\
<d:response><d:href>/root/</d:href><d:propstat><d:prop><d:resourcetype><d:collection/></d:resourcetype></d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response>\
<d:response><d:href>/root/sub/</d:href><d:propstat><d:prop><d:resourcetype><d:collection/></d:resourcetype></d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response>\
<d:response><d:href>/root/a.txt</d:href><d:propstat><d:prop><d:resourcetype/><d:getcontentlength>3</d:getcontentlength></d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response>\
</d:multistatus>";

    const SUB_LISTING: &str = "<?xml version=\"1.0\" encoding=\"utf-8\"?>\
<d:multistatus xmlns:d=\"DAV:\">\
<d:response><d:href>/root/sub/</d:href><d:propstat><d:prop><d:resourcetype><d:collection/></d:resourcetype></d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response>\
<d:response><d:href>/root/sub/b.txt</d:href><d:propstat><d:prop><d:resourcetype/><d:getcontentlength>4</d:getcontentlength></d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response>\
</d:multistatus>";

    fn spawn_mock_dav() -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let mut stream = stream;
                let mut request = Vec::new();
                let mut buf = [0u8; 1024];
                while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                    let len = match stream.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(len) => len,
                    };
                    request.extend_from_slice(&buf[..len]);
                }
                let request = String::from_utf8_lossy(&request);
                let line = request.lines().next().unwrap_or("");
                let mut parts = line.split_whitespace();
                let method = parts.next().unwrap_or("");
                let path = parts.next().unwrap_or("/");
                let (status, body) = match (method, path) {
                    ("PROPFIND", "/root") => ("207 Multi-Status", ROOT_LISTING),
                    ("PROPFIND", "/root/sub") => ("207 Multi-Status", SUB_LISTING),
                    ("GET", "/root/a.txt") => ("200 OK", "abc"),
                    ("GET", "/root/sub/b.txt") => ("200 OK", "data"),
                    _ => ("404 Not Found", ""),
                };
                let response = format!(
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes());
            }
        });
        format!("http://{addr}/")
    }

    fn mock_client() -> DavClient {
        let profile = ConnectionProfile {
            url: spawn_mock_dav(),
            auth: AuthKind::Anonymous,
            ..ConnectionProfile::default()
        };
        DavClient::connect(&profile).unwrap()
    }

    fn test_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("rwdav-tree-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn safe_segment_replaces_illegal_windows_characters() {
        assert_eq!(safe_segment("a/b\\c:d*e?f\"g<h>i|j"), "a_b_c_d_e_f_g_h_i_j");
        assert_eq!(safe_segment("report.pdf "), "report.pdf");
    }

    #[test]
    fn safe_segment_guards_device_names_and_dot_segments() {
        assert_eq!(safe_segment("CON"), "_CON");
        assert_eq!(safe_segment("nul.txt"), "_nul.txt");
        assert_eq!(safe_segment(".."), "_");
        assert_eq!(safe_segment("  "), "_");
    }

    #[test]
    fn download_tree_recreates_nested_folders_and_reuses_files() {
        let client = mock_client();
        let temp = test_dir("reuse");
        let cancel = AtomicBool::new(false);

        let first = download_tree(&client, "/root/", &temp, &cancel, |_| {}).unwrap();
        assert_eq!((first.files, first.dirs, first.skipped), (2, 1, 0));
        assert!(first.failures.is_empty());
        assert_eq!(
            std::fs::read_to_string(temp.join("root/a.txt")).unwrap(),
            "abc"
        );
        assert_eq!(
            std::fs::read_to_string(temp.join("root/sub/b.txt")).unwrap(),
            "data"
        );

        let second = download_tree(&client, "/root/", &temp, &cancel, |_| {}).unwrap();
        assert_eq!((second.files, second.dirs, second.skipped), (2, 1, 2));
        assert!(second.failures.is_empty());

        std::fs::remove_dir_all(&temp).unwrap();
    }

    #[test]
    fn download_tree_stops_when_cancelled_mid_walk() {
        let client = mock_client();
        let temp = test_dir("cancel");
        let cancel = AtomicBool::new(false);

        let err = download_tree(&client, "/root/", &temp, &cancel, |_| {
            cancel.store(true, Ordering::Relaxed);
        })
        .unwrap_err();
        assert!(matches!(err, TreeError::Cancelled));

        std::fs::remove_dir_all(&temp).unwrap();
    }
}
