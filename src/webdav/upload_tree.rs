//! Iterative folder-tree upload.
//!
//! Mirrors `download_tree`: an explicit stack walks the local directory tree,
//! `MKCOL` creates each remote collection (treating 405 as "already exists"),
//! and existing remote files of the same size are reused so a cancelled run
//! can be resumed. The same depth and entry-count limits and cancellation
//! flag bound the work.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use cpui::t;

use super::client::DavClient;
use super::path::{join, normalize};
use super::tree::{MAX_DEPTH, MAX_ENTRIES, TreeError, TreeProgress, TreeStats, safe_segment};

struct PendingDir {
    local: PathBuf,
    remote: String,
    depth: u8,
}

/// Thread-safe callback for folder-tree progress events.
pub type TreeProgressCallback = Arc<dyn Fn(TreeProgress) + Send + Sync>;

/// Upload `local_root` as a remote folder below `remote_parent`.
///
/// Cancellation is checked between entries and between files; the in-flight
/// file upload finishes before the loop exits.
pub fn upload_tree(
    client: &DavClient,
    local_root: &Path,
    remote_parent: &str,
    cancel: &AtomicBool,
    on_progress: TreeProgressCallback,
) -> Result<TreeStats, TreeError> {
    let root_name = match local_root.file_name() {
        Some(name) => safe_segment(&name.to_string_lossy()),
        None => "upload".to_owned(),
    };
    let root_name = if root_name.is_empty() {
        "upload".to_owned()
    } else {
        root_name
    };
    let root_remote = join(remote_parent, &root_name);
    let mut stats = TreeStats {
        root: local_root.to_path_buf(),
        ..TreeStats::default()
    };

    if cancel.load(Ordering::Relaxed) {
        return Err(TreeError::Cancelled);
    }
    if !local_root.is_dir() {
        return Err(TreeError::Failed {
            message: t!(
                "err-upload-tree-not-folder",
                path = local_root.display().to_string()
            )
            .to_string(),
        });
    }
    if let Err(err) = client.ensure_collection(&root_remote) {
        return Err(TreeError::Failed {
            message: format!("{root_remote}: {err}"),
        });
    }

    let mut visited = HashSet::new();
    visited.insert(normalize(&root_remote));
    let mut stack = vec![PendingDir {
        local: local_root.to_path_buf(),
        remote: root_remote,
        depth: 0,
    }];
    let mut entries = 0usize;

    while let Some(dir) = stack.pop() {
        if cancel.load(Ordering::Relaxed) {
            return Err(TreeError::Cancelled);
        }
        // Existing remote sizes let a resumed run skip unchanged files.
        let remote_items: HashMap<String, Option<u64>> = match client.list(&dir.remote, 1) {
            Ok(items) => items
                .into_iter()
                .map(|item| (item.name, item.size))
                .collect(),
            Err(err) => {
                stats.failures.push(format!("{}: {}", dir.remote, err));
                HashMap::new()
            }
        };
        let mut children = match std::fs::read_dir(&dir.local) {
            Ok(entries) => entries.flatten().collect::<Vec<_>>(),
            Err(err) => {
                stats
                    .failures
                    .push(format!("{}: {}", dir.local.display(), err));
                continue;
            }
        };
        children.sort_by_cached_key(|entry| {
            let is_dir = entry.file_type().map(|t| t.is_dir()).unwrap_or(false);
            (
                if is_dir { 0u8 } else { 1u8 },
                entry.file_name().to_string_lossy().to_lowercase(),
            )
        });

        let mut subdirs = Vec::new();
        for entry in children {
            if cancel.load(Ordering::Relaxed) {
                return Err(TreeError::Cancelled);
            }
            entries += 1;
            if entries > MAX_ENTRIES {
                return Err(TreeError::EntryLimit(MAX_ENTRIES));
            }
            let name = safe_segment(&entry.file_name().to_string_lossy());
            let child_remote = join(&dir.remote, &name);
            if !visited.insert(normalize(&child_remote)) {
                continue;
            }
            let child_local = entry.path();
            let is_dir = entry.file_type().map(|t| t.is_dir()).unwrap_or(false);
            if is_dir {
                if dir.depth >= MAX_DEPTH {
                    return Err(TreeError::DepthLimit(MAX_DEPTH));
                }
                if let Err(err) = client.ensure_collection(&child_remote) {
                    stats.failures.push(format!("{child_remote}: {err}"));
                    continue;
                }
                stats.dirs += 1;
                on_progress(TreeProgress {
                    files: stats.files,
                    dirs: stats.dirs,
                    current: name,
                    done: 0,
                    total: 0,
                });
                subdirs.push(PendingDir {
                    local: child_local,
                    remote: child_remote,
                    depth: dir.depth + 1,
                });
            } else {
                let size = entry.metadata().ok().map(|m| m.len());
                if size.is_some() && remote_items.get(&name).copied().flatten() == size {
                    stats.files += 1;
                    stats.skipped += 1;
                    on_progress(TreeProgress {
                        files: stats.files,
                        dirs: stats.dirs,
                        current: name,
                        done: size.unwrap_or(0),
                        total: size.unwrap_or(0),
                    });
                    continue;
                }
                on_progress(TreeProgress {
                    files: stats.files,
                    dirs: stats.dirs,
                    current: name.clone(),
                    done: 0,
                    total: size.unwrap_or(0),
                });
                let files = stats.files;
                let dirs = stats.dirs;
                let current = name.clone();
                let tree_progress = Arc::clone(&on_progress);
                let result = client.upload(
                    &child_remote,
                    &child_local,
                    Arc::new(move |done, total| {
                        tree_progress(TreeProgress {
                            files,
                            dirs,
                            current: current.clone(),
                            done,
                            total,
                        });
                    }),
                );
                match result {
                    Ok(()) => stats.files += 1,
                    Err(err) => stats.failures.push(format!("{child_remote}: {err}")),
                }
            }
        }
        stack.extend(subdirs.into_iter().rev());
    }

    Ok(stats)
}
