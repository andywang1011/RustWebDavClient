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
use crate::mount::spool;
use crate::mount::status;
use crate::webdav::{DavClient, DavError, DavItem, parent};

/// How long a directory listing is served without asking the server again.
///
/// Shorter values surface remote changes sooner but put a PROPFIND on the hot
/// path of every `stat`; longer values hide another client's edits for that
/// window. Twenty seconds keeps a directory that is merely being browsed
/// quiet, while a user who wants an immediate look can use the refresh button
/// instead of remounting the drive.
pub const DIRECTORY_TTL: Duration = Duration::from_secs(20);

struct CachedListing {
    items: Vec<DavItem>,
    fetched: Instant,
}

/// Directory listings with a short lifetime.
///
/// Only listings are cached; file contents always come from a ranged GET. An
/// entry older than the TTL is dropped on read, so a listing can never outlive
/// the window: the next caller pays one PROPFIND and sees the current state.
/// Cloning is cheap; every clone shares one table.
#[derive(Clone)]
pub struct ItemCache {
    inner: Arc<CacheInner>,
}

struct CacheInner {
    entries: RwLock<HashMap<String, CachedListing>>,
    ttl: Duration,
}

impl ItemCache {
    pub fn new() -> Self {
        Self::with_ttl(DIRECTORY_TTL)
    }

    /// Same cache with a caller-chosen lifetime, so tests need not sleep.
    pub fn with_ttl(ttl: Duration) -> Self {
        Self {
            inner: Arc::new(CacheInner {
                entries: RwLock::new(HashMap::new()),
                ttl,
            }),
        }
    }

    /// The listing for `path` if it is still fresh; `None` otherwise.
    pub fn get(&self, path: &str) -> Option<Vec<DavItem>> {
        let entries = self.inner.entries.read().unwrap();
        let entry = entries.get(path)?;
        (entry.fetched.elapsed() < self.inner.ttl).then(|| entry.items.clone())
    }

    /// Store or replace the listing for `path`, restarting its lifetime.
    pub fn put(&self, path: &str, items: Vec<DavItem>) {
        self.inner.entries.write().unwrap().insert(
            path.to_owned(),
            CachedListing {
                items,
                fetched: Instant::now(),
            },
        );
    }

    /// Drop `path`, its parent and the root after a local change.
    pub fn invalidate(&self, path: &str) {
        let mut entries = self.inner.entries.write().unwrap();
        entries.remove(path);
        if let Some(directory) = parent(path) {
            entries.remove(&directory);
        }
        entries.remove("/");
    }

    /// Drop every listing, for a user-requested refresh. Returns how many
    /// entries were discarded, for the log line.
    pub fn clear(&self) -> usize {
        let mut entries = self.inner.entries.write().unwrap();
        let dropped = entries.len();
        entries.clear();
        dropped
    }
}

impl Default for ItemCache {
    fn default() -> Self {
        Self::new()
    }
}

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

/// A GUI request to drop this service's cached listings without unmounting.
///
/// The GUI cannot call into the mount process, so it writes a marker file and
/// the retry tick picks it up. `seen` holds the newest timestamp already
/// honoured, so a second click a moment later is not swallowed by the tick
/// having read the first one.
struct RefreshWatch {
    dir: PathBuf,
    id: String,
    seen: Mutex<u64>,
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
    /// `Some` once the mount process opts into honouring refresh requests.
    refresh: Option<RefreshWatch>,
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
        let manager = Self {
            pending_path: spool_dir.join("pending.json"),
            client,
            spool_dir,
            cache,
            pending: Mutex::new(pending),
            submitting: Mutex::new(HashSet::new()),
            notified: Mutex::new(HashMap::new()),
            refresh: None,
            fail_until,
        };
        // Reclaim leftovers from a previous process that no queue references.
        // A referenced file is never touched, so a pending upload survives.
        let removed = spool::gc_orphans(
            &manager.spool_dir,
            &manager.pending_files(),
            spool::ORPHAN_MAX_AGE,
        );
        if removed > 0 {
            diag::log_line(
                &serde_json::json!({
                    "event": "spool_gc",
                    "dir": manager.spool_dir.display().to_string(),
                    "removed": removed,
                })
                .to_string(),
            );
        }
        Ok(manager)
    }

    /// Honour refresh markers written by the GUI at `dir/<id>.json`.
    pub fn with_refresh(mut self, dir: PathBuf, id: &str) -> Self {
        self.refresh = Some(RefreshWatch {
            dir,
            id: id.to_owned(),
            seen: Mutex::new(0),
        });
        self
    }

    /// Drop every cached listing when the GUI asked for it.
    ///
    /// Runs on the retry tick rather than a thread of its own: the marker is
    /// consumed at most `RETICK_SECONDS` after the click, which is well inside
    /// what a user perceives as "I pressed refresh".
    fn apply_refresh(&self) {
        let Some(watch) = &self.refresh else {
            return;
        };
        let mut seen = watch.seen.lock().unwrap();
        let Some(ts) = status::take_refresh_at(&watch.dir, &watch.id, *seen) else {
            return;
        };
        *seen = ts;
        let dropped = self.cache.clear();
        diag::log_line(
            &serde_json::json!({
                "event": "dir_cache_refresh",
                "id": watch.id,
                "dropped": dropped,
            })
            .to_string(),
        );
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
    /// `retain` keeps a successfully uploaded spool on disk because an open
    /// handle still owns it; `cleanup` passes `false` to release it.
    /// Returns the original `DavError` so callers can map it to NTSTATUS or
    /// show it to the user.
    pub fn submit(&self, path: &str, spool: &Path, retain: bool) -> Result<(), DavError> {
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
        let result = self.try_upload(path, spool, &spool_file, retain);
        self.submitting.lock().unwrap().remove(&spool_file);
        result
    }

    /// Drop any queued retry for a file that was deleted remotely.
    pub fn cancel(&self, spool: &Path) {
        let Some(spool_file) = spool_name(spool) else {
            return;
        };
        self.remove_pending(&spool_file);
        let _ = std::fs::remove_file(spool);
        self.log("canceled", "", 0, None);
    }

    /// Drop the queue entry without touching the file. Used after a write
    /// handle adopted the pending bytes and now owns their upload.
    pub fn forget(&self, spool_file: &str) {
        self.remove_pending(spool_file);
    }

    /// Spool file currently queued for `path`, newest entry first.
    pub fn pending_for_path(&self, path: &str) -> Option<String> {
        self.pending
            .lock()
            .unwrap()
            .iter()
            .rev()
            .find(|entry| entry.path == path)
            .map(|entry| entry.spool_file.clone())
    }

    /// Every spool file the queue currently owns.
    pub fn pending_files(&self) -> HashSet<String> {
        self.pending
            .lock()
            .unwrap()
            .iter()
            .map(|entry| entry.spool_file.clone())
            .collect()
    }

    /// Whether the queue still references this exact file.
    pub fn contains_spool(&self, spool: &Path) -> bool {
        spool_name(spool).is_some_and(|name| {
            self.pending
                .lock()
                .unwrap()
                .iter()
                .any(|entry| entry.spool_file == name)
        })
    }

    /// Cancel every queued write for `path`, including its spool files.
    /// Creating, overwriting, or re-basing a path supersedes older attempts.
    pub fn cancel_path(&self, path: &str) {
        let files: Vec<String> = {
            let mut pending = self.pending.lock().unwrap();
            let before = pending.len();
            let files = pending
                .iter()
                .filter(|entry| entry.path == path)
                .map(|entry| entry.spool_file.clone())
                .collect();
            pending.retain(|entry| entry.path != path);
            if pending.len() != before {
                save_pending(&self.pending_path, &pending);
            }
            files
        };
        for file in files {
            let _ = std::fs::remove_file(self.spool_dir.join(&file));
            self.log("superseded", path, 0, None);
        }
    }

    /// A cleanup callback cannot report errors to Windows. Show one throttled
    /// notification so the user knows the data is safe locally but not remote.
    pub fn notify_failure(&self, path: &str, error: &DavError) {
        let body = cpui::t!("writeback-body").to_string();
        self.notify(path, &body, error);
    }

    /// A direct-mode PUT failed and its buffer is about to be deleted: there
    /// is no queue to retry from, so the message must not promise one.
    pub fn notify_discarded(&self, path: &str, mode: &str, error: &DavError) {
        let body = cpui::t!("writeback-discard-body", mode = mode).to_string();
        self.notify(path, &body, error);
    }

    fn notify(&self, path: &str, body: &str, error: &DavError) {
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
            body,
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
        self.cache.invalidate(path);
    }

    fn try_upload(
        &self,
        path: &str,
        spool: &Path,
        spool_file: &str,
        retain: bool,
    ) -> Result<(), DavError> {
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
                if retain {
                    // The open handle still owns the file; its cleanup will
                    // delete it once the handle stops writing.
                } else if after == before {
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
        self.apply_refresh();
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
            // The entry may have been superseded between the snapshot and
            // here; uploading it then would resurrect older bytes.
            if !self
                .pending
                .lock()
                .unwrap()
                .iter()
                .any(|queued| queued.spool_file == entry.spool_file)
            {
                self.submitting.lock().unwrap().remove(&entry.spool_file);
                continue;
            }
            let result = self.try_upload(&entry.path, &spool, &entry.spool_file, false);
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

fn spool_name(spool: &Path) -> Option<String> {
    spool
        .file_name()
        .and_then(|name| name.to_str())
        .map(str::to_owned)
}

fn is_safe_spool_file(name: &str) -> bool {
    !name.is_empty() && !name.contains(['/', '\\', ':']) && name.ends_with(".tmp")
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
        Ok(entries) => entries
            .into_iter()
            .filter(|entry| is_safe_spool_file(&entry.spool_file))
            .collect(),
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
    use crate::webdav::ConnectionProfile;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "webdav-writeback-{tag}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn manager(dir: &Path) -> WritebackManager {
        let profile = ConnectionProfile {
            url: "http://127.0.0.1:1/".into(),
            ..Default::default()
        };
        let client = Arc::new(DavClient::connect(&profile).expect("client"));
        WritebackManager::new(client, dir.to_path_buf(), ItemCache::new()).expect("manager")
    }

    fn entry(path: &str, spool_file: &str) -> PendingWrite {
        PendingWrite {
            path: path.into(),
            spool_file: spool_file.into(),
            attempts: 1,
            last_error: "queued".into(),
            next_attempt: 0,
            stamp: Some(FileStamp {
                size: 4,
                modified_ns: 1,
            }),
        }
    }

    #[test]
    fn cancel_path_only_removes_matching_entries_and_files() {
        let dir = temp_dir("cancel-path");
        save_pending(
            &dir.join("pending.json"),
            &[entry("/a.txt", "aaaa.tmp"), entry("/b.txt", "bbbb.tmp")],
        );
        std::fs::write(dir.join("aaaa.tmp"), b"a").unwrap();
        std::fs::write(dir.join("bbbb.tmp"), b"b").unwrap();
        let manager = manager(&dir);

        manager.cancel_path("/a.txt");

        assert!(!dir.join("aaaa.tmp").exists());
        assert!(dir.join("bbbb.tmp").exists());
        assert_eq!(manager.pending_files(), ["bbbb.tmp".to_owned()].into());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pending_for_path_prefers_the_newest_entry() {
        let dir = temp_dir("newest");
        save_pending(
            &dir.join("pending.json"),
            &[entry("/a.txt", "old.tmp"), entry("/a.txt", "new.tmp")],
        );
        let manager = manager(&dir);
        assert_eq!(
            manager.pending_for_path("/a.txt").as_deref(),
            Some("new.tmp")
        );
        assert_eq!(manager.pending_for_path("/missing.txt"), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn forget_drops_the_entry_but_keeps_the_file() {
        let dir = temp_dir("forget");
        save_pending(&dir.join("pending.json"), &[entry("/a.txt", "aaaa.tmp")]);
        std::fs::write(dir.join("aaaa.tmp"), b"a").unwrap();
        let manager = manager(&dir);

        manager.forget("aaaa.tmp");

        assert!(manager.pending_files().is_empty());
        assert!(dir.join("aaaa.tmp").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn contains_spool_follows_the_queue() {
        let dir = temp_dir("contains");
        save_pending(&dir.join("pending.json"), &[entry("/a.txt", "aaaa.tmp")]);
        let manager = manager(&dir);
        assert!(manager.contains_spool(Path::new("aaaa.tmp")));
        assert!(!manager.contains_spool(Path::new("bbbb.tmp")));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn unsafe_spool_names_are_dropped_on_load() {
        let dir = temp_dir("unsafe");
        let payload = r#"[
            {"path":"/a.txt","spool_file":"../evil.tmp","attempts":1,"last_error":"x","next_attempt":0,"stamp":null},
            {"path":"/b.txt","spool_file":"safe.tmp","attempts":1,"last_error":"x","next_attempt":0,"stamp":null}
        ]"#;
        std::fs::write(dir.join("pending.json"), payload).unwrap();
        let manager = manager(&dir);
        assert_eq!(manager.pending_files(), ["safe.tmp".to_owned()].into());
        let _ = std::fs::remove_dir_all(&dir);
    }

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

    fn listing(name: &str) -> Vec<DavItem> {
        vec![DavItem {
            path: format!("/{name}"),
            name: name.to_owned(),
            is_dir: false,
            size: Some(1),
            modified: None,
            content_type: None,
            etag: None,
        }]
    }

    #[test]
    fn a_listing_is_served_only_while_fresh() {
        let cache = ItemCache::new();
        cache.put("/docs", listing("a.txt"));
        let cached = cache.get("/docs").expect("fresh hit");
        assert_eq!(cached.len(), 1);
        assert_eq!(cached[0].name, "a.txt");

        // A zero lifetime expires immediately, which is how this test avoids
        // sleeping for the real TTL.
        let expired = ItemCache::with_ttl(Duration::ZERO);
        expired.put("/docs", listing("a.txt"));
        assert!(expired.get("/docs").is_none());
        assert!(cache.get("/missing").is_none());
    }

    #[test]
    fn a_local_change_drops_the_path_parent_and_root() {
        let cache = ItemCache::new();
        cache.put("/", listing("root"));
        cache.put("/docs", listing("docs"));
        cache.put("/docs/file.txt", listing("file"));
        cache.put("/other", listing("other"));

        cache.invalidate("/docs/file.txt");

        assert!(cache.get("/docs/file.txt").is_none());
        assert!(cache.get("/docs").is_none(), "parent listing is stale");
        assert!(cache.get("/").is_none(), "root listing is stale");
        assert!(cache.get("/other").is_some(), "unrelated listing kept");
    }

    #[test]
    fn clearing_the_cache_reports_what_it_dropped() {
        let cache = ItemCache::new();
        cache.put("/", listing("root"));
        cache.put("/docs", listing("docs"));
        assert_eq!(cache.clear(), 2);
        assert!(cache.get("/").is_none());
        assert!(cache.get("/docs").is_none());
        assert_eq!(cache.clear(), 0);
    }

    #[test]
    fn the_default_cache_times_out_after_the_documented_ttl() {
        assert_eq!(ItemCache::new().inner.ttl, DIRECTORY_TTL);
        assert_eq!(DIRECTORY_TTL, Duration::from_secs(20));
    }

    #[test]
    fn a_refresh_marker_clears_cached_listings() {
        let dir = temp_dir("refresh");
        let refresh = dir.join("refresh");
        let cache = ItemCache::new();
        cache.put("/docs", listing("a.txt"));
        let profile = ConnectionProfile {
            url: "http://127.0.0.1:1/".into(),
            ..Default::default()
        };
        let client = Arc::new(DavClient::connect(&profile).expect("client"));
        let manager = WritebackManager::new(client, dir.clone(), cache.clone())
            .expect("manager")
            .with_refresh(refresh.clone(), "svc_t");

        status::request_refresh_at(&refresh, "svc_t").expect("write marker");
        manager.apply_refresh();

        assert!(cache.get("/docs").is_none(), "listing dropped");
        assert!(
            !refresh.join("svc_t.json").exists(),
            "the marker is consumed so it cannot be replayed"
        );
        // A tick with no marker must not keep clearing: the next listing the
        // user loads stays cached until its TTL expires.
        cache.put("/docs", listing("b.txt"));
        manager.apply_refresh();
        assert!(cache.get("/docs").is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn requests_newer_than_the_last_tick_are_still_honoured() {
        let dir = temp_dir("refresh-twice");
        let refresh = dir.join("refresh");
        let cache = ItemCache::new();
        let profile = ConnectionProfile {
            url: "http://127.0.0.1:1/".into(),
            ..Default::default()
        };
        let client = Arc::new(DavClient::connect(&profile).expect("client"));
        let manager = WritebackManager::new(client, dir.clone(), cache.clone())
            .expect("manager")
            .with_refresh(refresh.clone(), "svc_t");

        status::request_refresh_at(&refresh, "svc_t").expect("first marker");
        manager.apply_refresh();
        cache.put("/docs", listing("a.txt"));
        status::request_refresh_at(&refresh, "svc_t").expect("second marker");
        manager.apply_refresh();
        assert!(
            cache.get("/docs").is_none(),
            "a second click must not be dropped as 'already seen'"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
