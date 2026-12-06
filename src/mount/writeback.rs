//! Write-back failure tracking and retry for the WinFsp backend.
//!
//! A failed PUT must never silently discard the local spool: the file is kept
//! in `%TEMP%\RustWebDavClient-spool`, recorded in `pending.json`, and retried
//! with exponential backoff by a background thread. Every state change is
//! appended to the shared date-rotated log as JSON lines.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use cpui::t;

use crate::diag;
use crate::webdav::{DavClient, DavError, DavItem, parent};

pub type ItemCache = Arc<RwLock<HashMap<String, Vec<DavItem>>>>;

const RETICK_SECONDS: u64 = 2;
const MAX_BACKOFF_SECONDS: u64 = 300;
const NOTIFY_COOLDOWN: Duration = Duration::from_secs(300);

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct FileStamp {
    size: u64,
    modified_ns: u128,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct PendingWrite {
    path: String,
    spool_file: String,
    attempts: u32,
    last_error: String,
    next_attempt: u64,
    stamp: Option<FileStamp>,
}

#[derive(Serialize)]
struct LogEntry<'a> {
    time_unix: u64,
    event: &'a str,
    path: &'a str,
    attempts: u32,
    error: Option<&'a str>,
}

/// Owns the persistent retry queue. Shared by the filesystem callbacks and a
/// dedicated retry thread; all mutable state is behind interior mutability.
pub struct WritebackManager {
    client: Arc<DavClient>,
    spool_dir: PathBuf,
    pending_path: PathBuf,
    cache: ItemCache,
    pending: Mutex<Vec<PendingWrite>>,
    submitting: Mutex<HashSet<String>>,
    notified: Mutex<HashMap<String, Instant>>,
    /// Test hook: force PUT failures for a window after mount. `None` in normal use.
    fail_until: Option<Instant>,
}

impl WritebackManager {
    pub fn new(
        client: Arc<DavClient>,
        spool_dir: PathBuf,
        cache: ItemCache,
    ) -> Result<Self, String> {
        let pending = load_pending(&spool_dir.join("pending.json"));
        let fail_seconds = std::env::var("WEBDAV_WRITEBACK_FAIL_SECONDS")
            .ok()
            .and_then(|value| value.parse::<u64>().ok())
            .filter(|seconds| *seconds > 0);
        if let Some(seconds) = fail_seconds {
            crate::diag::log_info(&t!("log-fault-injection", seconds = seconds).to_string());
        }
        let fail_until = fail_seconds.map(|seconds| Instant::now() + Duration::from_secs(seconds));
        Ok(Self {
            pending_path: spool_dir.join("pending.json"),
            client,
            spool_dir,
            cache,
            pending: Mutex::new(pending),
            submitting: Mutex::new(HashSet::new()),
            notified: Mutex::new(HashMap::new()),
            fail_until,
        })
    }

    /// Spawn the retry worker. The mount process lives for the whole session,
    /// so the worker intentionally runs until the process exits.
    pub fn start(self: Arc<Self>) {
        std::thread::Builder::new()
            .name("webdav-writeback-retry".into())
            .spawn(move || {
                loop {
                    std::thread::sleep(Duration::from_secs(RETICK_SECONDS));
                    self.retry_tick();
                }
            })
            .expect("spawn writeback retry thread");
    }

    /// Attempt an immediate PUT. On failure the spool is retained and queued.
    /// Returns the original `DavError` so callers can map it to NTSTATUS or
    /// show it to the user.
    pub fn submit(&self, path: &str, spool: &Path) -> Result<(), DavError> {
        let Some(spool_file) = spool
            .file_name()
            .and_then(|name| name.to_str())
            .map(str::to_owned)
        else {
            return Err(DavError::Io(t!("dav-cache-name-invalid").to_string()));
        };
        if !self.submitting.lock().unwrap().insert(spool_file.clone()) {
            // Another callback or the retry worker is already uploading this
            // exact spool; do not issue a second PUT for the same bytes.
            return Ok(());
        }
        let result = self.try_upload(path, spool, &spool_file);
        self.submitting.lock().unwrap().remove(&spool_file);
        result
    }

    /// Drop any queued retry for a file that was deleted remotely.
    pub fn cancel(&self, spool: &Path) {
        let Some(spool_file) = spool
            .file_name()
            .and_then(|name| name.to_str())
            .map(str::to_owned)
        else {
            return;
        };
        self.remove_pending(&spool_file);
        let _ = std::fs::remove_file(spool);
        self.log("canceled", "", 0, None);
    }

    /// A cleanup callback cannot report errors to Windows. Show one throttled
    /// notification so the user knows the data is safe locally but not remote.
    pub fn notify_failure(&self, path: &str, error: &DavError) {
        {
            let mut notified = self.notified.lock().unwrap();
            if notified
                .get(path)
                .is_some_and(|last| last.elapsed() < NOTIFY_COOLDOWN)
            {
                return;
            }
            notified.insert(path.to_owned(), Instant::now());
        }
        let error_text = error.to_string();
        let detail = crate::logging::current_log_path().display().to_string();
        let text = format!(
            "{}\n\n{}\n{}\n\n{}",
            cpui::t!("writeback-body"),
            cpui::t!("writeback-path", path = path),
            cpui::t!("writeback-error", error = &error_text),
            cpui::t!("writeback-detail", detail = &detail),
        );
        // Never block a WinFsp callback thread on a modal dialog. The helper
        // spawns a detached --notify process, so this thread returns at once.
        diag::show_warning(&cpui::t!("writeback-title").to_string(), &text);
    }

    /// Clear stale directory listings after a successful background PUT.
    pub fn invalidate_cache(&self, path: &str) {
        let mut cache = self.cache.write().unwrap();
        cache.remove(path);
        if let Some(directory) = parent(path) {
            cache.remove(&directory);
        }
        cache.remove("/");
    }

    fn try_upload(&self, path: &str, spool: &Path, spool_file: &str) -> Result<(), DavError> {
        let before = file_stamp(spool);
        if self.fail_until.is_some_and(|until| Instant::now() < until) {
            let error = DavError::Transport(t!("log-fault-injection-triggered").to_string());
            let message = error.to_string();
            let attempts = self.record_failure(path, spool, spool_file, before, &message);
            self.log("inject_failed", path, attempts, Some(&message));
            return Err(error);
        }
        match self.client.upload(path, spool, |_, _| {}) {
            Ok(()) => {
                let after = file_stamp(spool);
                self.remove_pending(spool_file);
                self.invalidate_cache(path);
                if after == before {
                    let _ = std::fs::remove_file(spool);
                } else {
                    // A new handle started writing while the PUT was in
                    // flight: keep the spool for the next cleanup.
                    self.log("uploaded_but_changed", path, 0, None);
                }
                Ok(())
            }
            Err(error) => {
                let message = error.to_string();
                let attempts = self.record_failure(path, spool, spool_file, before, &message);
                self.log("submit_failed", path, attempts, Some(&message));
                Err(error)
            }
        }
    }

    fn record_failure(
        &self,
        path: &str,
        spool: &Path,
        spool_file: &str,
        stamp: Option<FileStamp>,
        message: &str,
    ) -> u32 {
        let mut pending = self.pending.lock().unwrap();
        let now = unix_now();
        let attempts = if let Some(entry) = pending
            .iter_mut()
            .find(|entry| entry.spool_file == spool_file)
        {
            if entry.stamp != stamp {
                // The spool was rewritten since the last failure; start over.
                entry.attempts = 0;
            }
            entry.attempts += 1;
            entry.path = path.to_owned();
            entry.stamp = stamp;
            entry.last_error = message.to_owned();
            entry.next_attempt = now + backoff(entry.attempts);
            entry.attempts
        } else {
            pending.push(PendingWrite {
                path: path.to_owned(),
                spool_file: spool_file.to_owned(),
                attempts: 1,
                last_error: message.to_owned(),
                next_attempt: now + backoff(1),
                stamp: stamp.or_else(|| file_stamp(spool)),
            });
            1
        };
        save_pending(&self.pending_path, &pending);
        attempts
    }

    fn retry_tick(&self) {
        let now = unix_now();
        let due: Vec<PendingWrite> = self
            .pending
            .lock()
            .unwrap()
            .iter()
            .filter(|entry| entry.next_attempt <= now)
            .cloned()
            .collect();

        for entry in due {
            let spool = self.spool_dir.join(&entry.spool_file);
            let Some(current) = file_stamp(&spool) else {
                self.remove_pending(&entry.spool_file);
                self.log(
                    "spool_missing",
                    &entry.path,
                    entry.attempts,
                    Some(&t!("log-cache-lost").to_string()),
                );
                continue;
            };
            if entry.stamp.as_ref() != Some(&current) {
                let mut pending = self.pending.lock().unwrap();
                if let Some(queued) = pending
                    .iter_mut()
                    .find(|queued| queued.spool_file == entry.spool_file)
                {
                    queued.stamp = Some(current);
                    queued.attempts = 0;
                    queued.next_attempt = now + backoff(1);
                    queued.last_error = t!("log-retry-reset").to_string();
                }
                save_pending(&self.pending_path, &pending);
                self.log("file_changed", &entry.path, 0, None);
                continue;
            }
            if !self
                .submitting
                .lock()
                .unwrap()
                .insert(entry.spool_file.clone())
            {
                continue;
            }
            let result = self.try_upload(&entry.path, &spool, &entry.spool_file);
            self.submitting.lock().unwrap().remove(&entry.spool_file);
            if let Err(error) = result {
                self.log(
                    "retry_failed",
                    &entry.path,
                    entry.attempts + 1,
                    Some(&error.to_string()),
                );
            } else {
                self.log("retry_succeeded", &entry.path, entry.attempts, None);
            }
        }
    }

    fn remove_pending(&self, spool_file: &str) {
        let mut pending = self.pending.lock().unwrap();
        let before = pending.len();
        pending.retain(|entry| entry.spool_file != spool_file);
        if pending.len() != before {
            save_pending(&self.pending_path, &pending);
        }
    }

    fn log(&self, event: &str, path: &str, attempts: u32, error: Option<&str>) {
        let entry = LogEntry {
            time_unix: unix_now(),
            event,
            path,
            attempts,
            error,
        };
        if let Ok(line) = serde_json::to_string(&entry) {
            crate::logging::append(crate::logging::TAG_WRITEBACK, &line);
        }
    }
}

fn file_stamp(path: &Path) -> Option<FileStamp> {
    let meta = std::fs::metadata(path).ok()?;
    Some(FileStamp {
        size: meta.len(),
        modified_ns: meta
            .modified()
            .ok()?
            .duration_since(UNIX_EPOCH)
            .ok()?
            .as_nanos(),
    })
}

fn backoff(attempts: u32) -> u64 {
    (5u64 << attempts.saturating_sub(1).min(6)).min(MAX_BACKOFF_SECONDS)
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn load_pending(path: &Path) -> Vec<PendingWrite> {
    let Ok(text) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    match serde_json::from_str::<Vec<PendingWrite>>(&text) {
        Ok(entries) => entries,
        Err(_) => {
            let _ = std::fs::rename(path, path.with_extension("json.bad"));
            Vec::new()
        }
    }
}

fn save_pending(path: &Path, pending: &[PendingWrite]) {
    let Ok(text) = serde_json::to_string_pretty(pending) else {
        return;
    };
    let tmp = path.with_extension("json.tmp");
    if std::fs::write(&tmp, text).is_ok() {
        let _ = std::fs::rename(&tmp, path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_grows_and_caps() {
        let expected = [5, 10, 20, 40, 80, 160, 300, 300];
        for (index, seconds) in expected.iter().enumerate() {
            assert_eq!(backoff(index as u32 + 1), *seconds);
        }
    }

    #[test]
    fn pending_queue_survives_roundtrip() {
        let dir =
            std::env::temp_dir().join(format!("webdav-writeback-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("pending.json");
        let entry = PendingWrite {
            path: "/dir/file.txt".into(),
            spool_file: "deadbeef.tmp".into(),
            attempts: 3,
            last_error: "PUT 失败：HTTP 503".into(),
            next_attempt: 1_700_000_000,
            stamp: Some(FileStamp {
                size: 42,
                modified_ns: 123,
            }),
        };
        save_pending(&path, std::slice::from_ref(&entry));
        let loaded = load_pending(&path);
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].path, entry.path);
        assert_eq!(loaded[0].attempts, 3);
        assert_eq!(loaded[0].stamp, entry.stamp);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn corrupt_queue_is_quarantined() {
        let dir =
            std::env::temp_dir().join(format!("webdav-writeback-corrupt-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("pending.json");
        std::fs::write(&path, b"not json").unwrap();
        assert!(load_pending(&path).is_empty());
        assert!(path.with_extension("json.bad").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
