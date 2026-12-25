//! Write-back failure tracking and retry for the WinFsp backend.
//!
//! A failed PUT must never silently discard the local spool: the file is kept
//! in `%TEMP%\RustWebDavClient-spool`, recorded in `pending.json`, and retried
//! with exponential backoff by a background thread. Every state change is
//! appended to the shared date-rotated log as JSON lines.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
#[cfg(test)]
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use cpui::t;

use crate::config::CachePolicy;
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

/// Upper bound on cached directory listings.
///
/// Browsing a large tree can visit hundreds of directories; without a cap the
/// table would grow for the whole lifetime of the mount even if every entry
/// expires on read. Evicting the oldest listing keeps cache memory bounded.
pub const MAX_CACHE_ENTRIES: usize = 256;

struct CachedListing {
    items: Vec<DavItem>,
    fetched: Instant,
}

/// Directory listings with a short lifetime and a bounded size.
///
/// Only listings are cached; file contents always come from a ranged GET. An
/// entry older than the TTL is removed on read, on write, and by the retry
/// tick, so a listing can never outlive the window and stale entries never
/// accumulate: the next caller pays one PROPFIND and sees the current state.
/// Cloning is cheap; every clone shares one table.
#[derive(Clone)]
pub struct ItemCache {
    inner: Arc<CacheInner>,
}

struct CacheInner {
    entries: RwLock<HashMap<String, CachedListing>>,
    ttl: Duration,
    max_entries: usize,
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
                max_entries: MAX_CACHE_ENTRIES,
            }),
        }
    }

    /// The listing for `path` if it is still fresh; `None` otherwise.
    /// An expired entry is removed so its memory is released immediately.
    pub fn get(&self, path: &str) -> Option<Vec<DavItem>> {
        {
            let entries = self.inner.entries.read().unwrap();
            let entry = entries.get(path)?;
            if entry.fetched.elapsed() < self.inner.ttl {
                return Some(entry.items.clone());
            }
        }
        // Fast path missed on an expired entry; upgrade to a write lock and
        // re-check in case another thread refreshed it in the meantime.
        let mut entries = self.inner.entries.write().unwrap();
        if entries
            .get(path)
            .is_some_and(|entry| entry.fetched.elapsed() >= self.inner.ttl)
        {
            entries.remove(path);
        }
        None
    }

    /// Store or replace the listing for `path`, restarting its lifetime.
    /// Expired entries are purged first, and the table is capped by evicting
    /// the oldest listing so it cannot grow without bound.
    pub fn put(&self, path: &str, items: Vec<DavItem>) {
        let mut entries = self.inner.entries.write().unwrap();
        let now = Instant::now();
        let ttl = self.inner.ttl;
        entries.retain(|_, entry| now.duration_since(entry.fetched) < ttl);
        if !entries.contains_key(path) {
            while entries.len() >= self.inner.max_entries {
                let Some(oldest) = entries
                    .iter()
                    .min_by_key(|(_, entry)| entry.fetched)
                    .map(|(key, _)| key.clone())
                else {
                    break;
                };
                entries.remove(&oldest);
            }
        }
        entries.insert(
            path.to_owned(),
            CachedListing {
                items,
                fetched: now,
            },
        );
    }

    /// Drop listings that outlived the TTL even when nobody reads them again.
    /// Returns how many entries were released.
    pub fn purge_expired(&self) -> usize {
        let mut entries = self.inner.entries.write().unwrap();
        let before = entries.len();
        entries.retain(|_, entry| entry.fetched.elapsed() < self.inner.ttl);
        before - entries.len()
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

/// Whether a caller may treat the requested bytes as already remote.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UploadStatus {
    Uploaded,
    Superseded,
}

/// Per-spool upload ownership.
///
/// `generation` invalidates an in-flight PUT when a newer write supersedes it.
/// `stamp` records the bytes that were handed to PUT, and `uploaded` records
/// whether those exact bytes completed successfully.
#[derive(Clone, Debug, Default)]
struct UploadSlot {
    path: String,
    generation: u64,
    stamp: Option<FileStamp>,
    in_flight: bool,
    uploaded: bool,
}

enum UploadOutcome {
    /// PUT succeeded for these exact bytes. The stamp is carried back so the
    /// caller can mark the slot uploaded without re-reading the spool, which
    /// `retain=false` has already deleted.
    Uploaded(FileStamp),
    Superseded,
    Failed(DavError),
}

#[cfg(test)]
#[derive(Default)]
pub(crate) struct UploadGateState {
    entered: bool,
    release: bool,
}

#[cfg(test)]
#[derive(Default)]
pub(crate) struct UploadGate {
    pub(crate) state: Mutex<UploadGateState>,
    pub(crate) cv: Condvar,
}

#[cfg(test)]
impl UploadGate {
    pub(crate) fn wait_for_upload(&self) {
        let mut state = self.state.lock().unwrap();
        state.entered = true;
        self.cv.notify_all();
        while !state.release {
            state = self.cv.wait(state).unwrap();
        }
    }

    pub(crate) fn wait_until_entered(&self) {
        let mut state = self.state.lock().unwrap();
        while !state.entered {
            state = self.cv.wait(state).unwrap();
        }
    }

    pub(crate) fn release(&self) {
        let mut state = self.state.lock().unwrap();
        state.release = true;
        self.cv.notify_all();
    }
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
    slots: Mutex<HashMap<String, UploadSlot>>,
    upload_done: Condvar,
    notified: Mutex<HashMap<String, Instant>>,
    /// `Some` once the mount process opts into honouring refresh requests.
    refresh: Option<RefreshWatch>,
    /// Global age and size limits for reclaiming unreferenced spool buffers.
    cache_policy: CachePolicy,
    /// Test hook: force PUT failures for a window after mount. `None` in normal use.
    fail_until: Option<Instant>,
    #[cfg(test)]
    upload_gate: Option<Arc<UploadGate>>,
    /// Test hook: counts submits that found an in-flight upload and waited.
    #[cfg(test)]
    pub(crate) submit_waits: AtomicUsize,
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
            slots: Mutex::new(HashMap::new()),
            upload_done: Condvar::new(),
            notified: Mutex::new(HashMap::new()),
            refresh: None,
            cache_policy: CachePolicy::default(),
            fail_until,
            #[cfg(test)]
            upload_gate: None,
            #[cfg(test)]
            submit_waits: AtomicUsize::new(0),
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

    /// Apply the persisted spool age, size and poll-interval policy.
    pub fn with_cache_policy(mut self, policy: CachePolicy) -> Self {
        self.cache_policy = policy;
        self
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

    #[cfg(test)]
    pub(crate) fn with_upload_gate(mut self, gate: Arc<UploadGate>) -> Self {
        self.upload_gate = Some(gate);
        self
    }

    /// Supersede matching slots without deleting their spool files. Only used
    /// by the `flush` race test to invalidate a paused PUT.
    #[cfg(test)]
    pub(crate) fn supersede_for_test(&self, path: &str) {
        self.invalidate_slots(|_, slot| slot.path == path, false);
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
                let mut last_gc = Instant::now();
                loop {
                    std::thread::sleep(Duration::from_secs(RETICK_SECONDS));
                    self.retry_tick();
                    if last_gc.elapsed() >= self.cache_policy.poll_interval {
                        self.gc_tick();
                        last_gc = Instant::now();
                    }
                }
            })
            .expect("spawn writeback retry thread");
    }

    /// Sweep unreferenced buffers on the configured poll interval.
    ///
    /// Files owned by the pending queue or by a live upload slot are protected
    /// from both the age rule and the size cap, so reclamation can never
    /// discard data the mount process still owes to the server.
    fn gc_tick(&self) {
        let mut keep = self.pending_files();
        keep.extend(self.slots.lock().unwrap().keys().cloned());
        let mut removed = 0;
        let mut bytes = 0u64;
        for (dir, protected) in [
            (self.spool_dir.clone(), keep),
            (spool::txn_dir(&self.spool_dir), HashSet::new()),
        ] {
            let outcome =
                spool::sweep_orphans(&dir, &protected, &self.cache_policy, SystemTime::now());
            removed += outcome.removed;
            bytes = bytes.saturating_add(outcome.bytes);
        }
        if removed > 0 {
            diag::log_line(
                &serde_json::json!({
                    "event": "spool_gc_periodic",
                    "dir": self.spool_dir.display().to_string(),
                    "removed": removed,
                    "bytes": bytes,
                })
                .to_string(),
            );
        }
    }

    /// Invalidate matching upload slots and optionally wait for them to leave
    /// their in-flight state. The returned names include slots that had no
    /// pending entry, so cancellation can also retire orphaned in-flight PUTs.
    fn invalidate_slots(
        &self,
        matches: impl Fn(&String, &UploadSlot) -> bool + Copy,
        wait: bool,
    ) -> Vec<String> {
        let mut slots = self.slots.lock().unwrap();
        let bumped: Vec<(String, u64)> = slots
            .iter_mut()
            .filter_map(|(file, slot)| {
                if matches(file, slot) {
                    slot.generation = slot.generation.wrapping_add(1);
                    slot.stamp = None;
                    slot.uploaded = false;
                    Some((file.clone(), slot.generation))
                } else {
                    None
                }
            })
            .collect();
        if wait {
            loop {
                let active = bumped.iter().any(|(file, generation)| {
                    slots
                        .get(file)
                        .is_some_and(|slot| slot.in_flight && slot.generation == *generation)
                });
                if !active {
                    break;
                }
                slots = self.upload_done.wait(slots).unwrap();
            }
        }
        drop(slots);
        self.upload_done.notify_all();
        bumped.into_iter().map(|(file, _)| file).collect()
    }

    fn generation_is_current(&self, spool_file: &str, generation: u64) -> bool {
        self.slots
            .lock()
            .unwrap()
            .get(spool_file)
            .is_some_and(|slot| slot.generation == generation)
    }

    /// Queue the changed bytes after a PUT that raced with a newer write.
    fn queue_changed(&self, path: &str, spool_file: &str, stamp: Option<FileStamp>) {
        let Some(stamp) = stamp else {
            return;
        };
        let now = unix_now();
        let mut pending = self.pending.lock().unwrap();
        if let Some(entry) = pending
            .iter_mut()
            .find(|entry| entry.spool_file == spool_file)
        {
            entry.path = path.to_owned();
            entry.stamp = Some(stamp);
            entry.attempts = 0;
            entry.next_attempt = now;
            entry.last_error = t!("log-retry-reset").to_string();
        } else {
            pending.push(PendingWrite {
                path: path.to_owned(),
                spool_file: spool_file.to_owned(),
                attempts: 0,
                next_attempt: now,
                last_error: t!("log-retry-reset").to_string(),
                stamp: Some(stamp),
            });
        }
        save_pending(&self.pending_path, &pending);
    }

    /// Attempt an immediate PUT. The call waits for an in-flight PUT of the
    /// same spool, then checks whether the requested bytes still match the
    /// spool. `retain` keeps a successfully uploaded spool on disk because an
    /// open handle still owns it; `cleanup` passes `false` to release it.
    pub fn submit(&self, path: &str, spool: &Path, retain: bool) -> Result<UploadStatus, DavError> {
        let Some(spool_file) = spool_name(spool) else {
            return Err(DavError::Io(t!("dav-cache-name-invalid").to_string()));
        };
        loop {
            let Some(stamp) = file_stamp(spool) else {
                return Err(DavError::Io(t!("log-cache-lost").to_string()));
            };
            let generation = {
                let mut slots = self.slots.lock().unwrap();
                {
                    let slot = slots.entry(spool_file.clone()).or_default();
                    slot.path = path.to_owned();
                    if slot.in_flight {
                        #[cfg(test)]
                        self.submit_waits.fetch_add(1, Ordering::Relaxed);
                        let observed = slot.generation;
                        loop {
                            let active = slots.get(&spool_file).is_some_and(|waiting| {
                                waiting.in_flight && waiting.generation == observed
                            });
                            if !active {
                                break;
                            }
                            slots = self.upload_done.wait(slots).unwrap();
                        }
                        if slots
                            .get(&spool_file)
                            .is_some_and(|waiting| waiting.generation != observed)
                        {
                            return Ok(UploadStatus::Superseded);
                        }
                        continue;
                    }
                }
                let slot = slots.get_mut(&spool_file).expect("slot reserved");
                if slot.uploaded && slot.stamp == Some(stamp.clone()) {
                    return Ok(UploadStatus::Uploaded);
                }
                slot.in_flight = true;
                slot.stamp = Some(stamp.clone());
                slot.uploaded = false;
                slot.generation
            };
            let outcome = self.try_upload(path, spool, &spool_file, retain, generation, &stamp);
            let result = {
                let mut slots = self.slots.lock().unwrap();
                let Some(slot) = slots.get_mut(&spool_file) else {
                    self.upload_done.notify_all();
                    return Err(DavError::Io(t!("dav-cache-name-invalid").to_string()));
                };
                slot.in_flight = false;
                if slot.generation != generation {
                    slot.uploaded = false;
                    Ok(UploadStatus::Superseded)
                } else {
                    match outcome {
                        UploadOutcome::Uploaded(uploaded_stamp) => {
                            slot.stamp = Some(uploaded_stamp);
                            slot.uploaded = true;
                            Ok(UploadStatus::Uploaded)
                        }
                        UploadOutcome::Superseded => {
                            slot.uploaded = false;
                            Ok(UploadStatus::Superseded)
                        }
                        UploadOutcome::Failed(error) => {
                            slot.uploaded = false;
                            Err(error)
                        }
                    }
                }
            };
            self.upload_done.notify_all();
            return result;
        }
    }

    /// Drop any queued retry for a file that was deleted remotely.
    pub fn cancel(&self, spool: &Path) {
        let Some(spool_file) = spool_name(spool) else {
            return;
        };
        let _ = self.invalidate_slots(|file, _| file == &spool_file, true);
        self.remove_pending(&spool_file);
        let _ = std::fs::remove_file(spool);
        self.log("canceled", "", 0, None);
    }

    /// Drop the queue entry without touching the file. Used after a write
    /// handle adopted the pending bytes and now owns their upload.
    pub fn forget(&self, spool_file: &str) {
        let _ = self.invalidate_slots(|file, _| file == spool_file, true);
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
        let slot_files = self.invalidate_slots(|_, slot| slot.path == path, true);
        let queued: Vec<String> = {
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
        let mut files = slot_files;
        files.extend(queued);
        files.sort();
        files.dedup();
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
            cpui::t!("writeback-log-path", path = &detail),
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
        generation: u64,
        before: &FileStamp,
    ) -> UploadOutcome {
        if !self.generation_is_current(spool_file, generation) {
            return UploadOutcome::Superseded;
        }
        if self.fail_until.is_some_and(|until| Instant::now() < until) {
            let error = DavError::Transport(t!("log-fault-injection-triggered").to_string());
            if !self.generation_is_current(spool_file, generation) {
                return UploadOutcome::Superseded;
            }
            let message = error.to_string();
            let current = file_stamp(spool).unwrap_or_else(|| before.clone());
            let attempts = self.record_failure(path, spool, spool_file, Some(current), &message);
            self.log("inject_failed", path, attempts, Some(&message));
            return UploadOutcome::Failed(error);
        }
        #[cfg(test)]
        if let Some(gate) = &self.upload_gate {
            gate.wait_for_upload();
        }
        match self.client.upload(path, spool, Arc::new(|_, _| {})) {
            Ok(()) => {
                let after = file_stamp(spool);
                if !self.generation_is_current(spool_file, generation) {
                    return UploadOutcome::Superseded;
                }
                if after.as_ref() == Some(before) {
                    self.remove_pending(spool_file);
                    self.invalidate_cache(path);
                    if !retain {
                        let _ = std::fs::remove_file(spool);
                    }
                    UploadOutcome::Uploaded(before.clone())
                } else {
                    // The PUT sent the bytes we started with, but the spool
                    // changed while it was in flight. The new bytes are queued
                    // for another PUT; this slot must not claim they uploaded.
                    self.queue_changed(path, spool_file, after);
                    self.log("uploaded_but_changed", path, 0, None);
                    UploadOutcome::Superseded
                }
            }
            Err(error) => {
                if !self.generation_is_current(spool_file, generation) {
                    return UploadOutcome::Superseded;
                }
                let message = error.to_string();
                let current = file_stamp(spool).unwrap_or_else(|| before.clone());
                let attempts =
                    self.record_failure(path, spool, spool_file, Some(current), &message);
                self.log("submit_failed", path, attempts, Some(&message));
                UploadOutcome::Failed(error)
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
        let purged = self.cache.purge_expired();
        if purged > 0 {
            diag::log_line(
                &serde_json::json!({
                    "event": "dir_cache_purge",
                    "dropped": purged,
                })
                .to_string(),
            );
        }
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
            let result = self.submit(&entry.path, &spool, false);
            match result {
                Ok(UploadStatus::Uploaded) => {
                    self.log("retry_succeeded", &entry.path, entry.attempts, None);
                }
                Ok(UploadStatus::Superseded) => {
                    self.log("retry_superseded", &entry.path, entry.attempts, None);
                }
                Err(error) => {
                    self.log(
                        "retry_failed",
                        &entry.path,
                        entry.attempts + 1,
                        Some(&error.to_string()),
                    );
                }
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

    fn limited_cache(ttl: Duration, max_entries: usize) -> ItemCache {
        ItemCache {
            inner: Arc::new(CacheInner {
                entries: RwLock::new(HashMap::new()),
                ttl,
                max_entries: max_entries.max(1),
            }),
        }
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
    fn an_expired_entry_is_removed_on_read() {
        let cache = ItemCache::with_ttl(Duration::ZERO);
        cache.put("/docs", listing("a.txt"));
        assert_eq!(cache.inner.entries.read().unwrap().len(), 1);

        assert!(cache.get("/docs").is_none());
        assert!(
            cache.inner.entries.read().unwrap().is_empty(),
            "expired listing must be released, not left in the table"
        );
    }

    #[test]
    fn put_caps_the_table_and_evicts_the_oldest_listing() {
        let cache = limited_cache(Duration::from_secs(60), 2);
        cache.put("/a", listing("a"));
        cache.put("/b", listing("b"));
        cache.put("/c", listing("c"));

        assert_eq!(cache.inner.entries.read().unwrap().len(), 2);
        assert!(cache.get("/a").is_none(), "oldest listing is evicted");
        assert!(cache.get("/b").is_some());
        assert!(cache.get("/c").is_some());

        cache.put("/b", listing("b2"));
        assert_eq!(cache.inner.entries.read().unwrap().len(), 2);
        assert_eq!(cache.get("/b").unwrap()[0].name, "b2");
    }

    #[test]
    fn purge_expired_releases_stale_listings_without_touching_fresh_ones() {
        let cache = ItemCache::with_ttl(Duration::from_millis(80));
        cache.put("/old", listing("old"));
        std::thread::sleep(Duration::from_millis(100));
        {
            let mut entries = cache.inner.entries.write().unwrap();
            entries.insert(
                "/fresh".into(),
                CachedListing {
                    items: listing("fresh"),
                    fetched: Instant::now(),
                },
            );
        }

        assert_eq!(cache.purge_expired(), 1);
        assert!(cache.get("/old").is_none());
        assert!(cache.get("/fresh").is_some());
        assert_eq!(cache.purge_expired(), 0);
    }

    #[test]
    fn retry_tick_purges_expired_listings_without_a_read() {
        let dir = temp_dir("cache-purge");
        let cache = ItemCache::with_ttl(Duration::from_millis(50));
        let profile = ConnectionProfile {
            url: "http://127.0.0.1:1/".into(),
            ..Default::default()
        };
        let client = Arc::new(DavClient::connect(&profile).expect("client"));
        let manager = WritebackManager::new(client, dir.clone(), cache.clone()).expect("manager");

        cache.put("/docs", listing("a.txt"));
        std::thread::sleep(Duration::from_millis(70));
        manager.retry_tick();

        assert!(
            cache.inner.entries.read().unwrap().is_empty(),
            "background tick must release expired listings"
        );
        cache.put("/docs", listing("b.txt"));
        assert!(cache.get("/docs").is_some());
        let _ = std::fs::remove_dir_all(&dir);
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
    fn submit_rechecks_the_stamp_after_an_in_flight_upload() {
        let dir = temp_dir("inflight-stamp");
        let spool = dir.join("aaaa.tmp");
        std::fs::write(&spool, b"1234").unwrap();
        let profile = ConnectionProfile {
            url: "http://127.0.0.1:1/".into(),
            ..Default::default()
        };
        let client = Arc::new(DavClient::connect(&profile).expect("client"));
        let gate = Arc::new(UploadGate::default());
        let manager = Arc::new(
            WritebackManager::new(client, dir.clone(), ItemCache::new())
                .expect("manager")
                .with_upload_gate(gate.clone()),
        );
        let submit_manager = Arc::clone(&manager);
        let submit_spool = spool.clone();
        let handle = std::thread::spawn(move || {
            let _ = submit_manager.submit("/a.txt", &submit_spool, false);
        });

        gate.wait_until_entered();
        std::fs::write(&spool, b"12345678").unwrap();
        gate.release();
        handle.join().unwrap();

        let pending = manager.pending.lock().unwrap();
        let entry = pending
            .iter()
            .find(|entry| entry.spool_file == "aaaa.tmp")
            .expect("failed upload must stay queued");
        assert_eq!(entry.stamp.as_ref().map(|stamp| stamp.size), Some(8));
        drop(pending);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cancel_path_supersedes_an_in_flight_upload() {
        let dir = temp_dir("cancel-inflight");
        let spool = dir.join("aaaa.tmp");
        std::fs::write(&spool, b"1234").unwrap();
        let profile = ConnectionProfile {
            url: "http://127.0.0.1:1/".into(),
            ..Default::default()
        };
        let client = Arc::new(DavClient::connect(&profile).expect("client"));
        let gate = Arc::new(UploadGate::default());
        let manager = Arc::new(
            WritebackManager::new(client, dir.clone(), ItemCache::new())
                .expect("manager")
                .with_upload_gate(gate.clone()),
        );

        let submit_manager = Arc::clone(&manager);
        let submit_spool = spool.clone();
        let uploader =
            std::thread::spawn(move || submit_manager.submit("/a.txt", &submit_spool, false));

        gate.wait_until_entered();

        let cancel_manager = Arc::clone(&manager);
        let canceller = std::thread::spawn(move || cancel_manager.cancel_path("/a.txt"));

        // Wait until cancel_path has bumped the generation, then unblock the PUT.
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            let bumped = manager
                .slots
                .lock()
                .unwrap()
                .values()
                .any(|slot| slot.generation > 0);
            if bumped {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        gate.release();

        let status = uploader.join().unwrap().expect("submit");
        canceller.join().unwrap();

        assert_eq!(status, UploadStatus::Superseded);
        assert!(!spool.exists(), "superseded spool must be deleted");
        assert!(manager.pending_for_path("/a.txt").is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn successful_upload_without_retain_reports_uploaded_after_spool_removal() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind test server");
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            let mut buf = [0u8; 4096];
            loop {
                let n = stream.read(&mut buf).expect("read request");
                if n == 0 {
                    break;
                }
                if buf[..n].windows(4).any(|w| w == b"\r\n\r\n") {
                    break;
                }
            }
            stream
                .write_all(b"HTTP/1.1 201 Created\r\nContent-Length: 0\r\n\r\n")
                .expect("respond");
        });

        let dir = temp_dir("uploaded-no-retain");
        let profile = ConnectionProfile {
            url: format!("http://127.0.0.1:{port}/"),
            ..Default::default()
        };
        let client = Arc::new(DavClient::connect(&profile).expect("client"));
        let wb =
            WritebackManager::new(client, dir.to_path_buf(), ItemCache::new()).expect("manager");

        let spool = dir.join("aaaa.tmp");
        std::fs::write(&spool, b"1234").unwrap();
        {
            let mut pending = wb.pending.lock().unwrap();
            pending.push(entry("/a.txt", "aaaa.tmp"));
            save_pending(&wb.pending_path, &pending);
        }

        let status = wb.submit("/a.txt", &spool, false).expect("submit result");
        assert_eq!(
            status,
            UploadStatus::Uploaded,
            "a successful PUT must report Uploaded even though retain=false removed the spool"
        );
        assert!(!spool.exists(), "retain=false must remove the spool");
        assert!(wb.pending_for_path("/a.txt").is_none());
        server.join().expect("server thread");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn invalidating_a_slot_bumps_generation_and_waits_for_the_old_upload() {
        let dir = temp_dir("generation");
        let manager = Arc::new(manager(&dir));
        {
            let mut slots = manager.slots.lock().unwrap();
            slots.insert(
                "aaaa.tmp".into(),
                UploadSlot {
                    path: "/a.txt".into(),
                    generation: 7,
                    stamp: Some(FileStamp {
                        size: 4,
                        modified_ns: 1,
                    }),
                    in_flight: true,
                    uploaded: false,
                },
            );
        }
        let clearer = {
            let manager = Arc::clone(&manager);
            std::thread::spawn(move || {
                let mut slots = manager.slots.lock().unwrap();
                while slots
                    .get("aaaa.tmp")
                    .is_some_and(|slot| slot.generation == 7)
                {
                    slots = manager.upload_done.wait(slots).unwrap();
                }
                if let Some(slot) = slots.get_mut("aaaa.tmp") {
                    slot.in_flight = false;
                }
                drop(slots);
                manager.upload_done.notify_all();
            })
        };

        let files = manager.invalidate_slots(|_, slot| slot.path == "/a.txt", true);
        clearer.join().unwrap();

        assert_eq!(files, ["aaaa.tmp".to_owned()]);
        let slots = manager.slots.lock().unwrap();
        let slot = slots.get("aaaa.tmp").expect("slot retained");
        assert_eq!(slot.generation, 8);
        assert!(slot.stamp.is_none());
        assert!(!slot.in_flight);
        drop(slots);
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

    #[test]
    fn gc_tick_protects_queued_and_in_flight_buffers() {
        let dir = temp_dir("gc-tick");
        let manager = manager(&dir).with_cache_policy(CachePolicy {
            max_age: None,
            max_bytes: Some(10),
            poll_interval: Duration::from_secs(60),
        });
        let orphan = spool::reserve_spool(&dir, "/orphan.txt").unwrap();
        let queued = spool::reserve_spool(&dir, "/queued.txt").unwrap();
        let live = spool::reserve_spool(&dir, "/live.txt").unwrap();
        std::fs::write(&orphan, b"12345678901234567890").unwrap();
        std::fs::write(&queued, b"12345").unwrap();
        std::fs::write(&live, b"12345").unwrap();
        let queued_name = queued.file_name().unwrap().to_string_lossy().into_owned();
        let live_name = live.file_name().unwrap().to_string_lossy().into_owned();
        manager
            .pending
            .lock()
            .unwrap()
            .push(entry("/queued.txt", &queued_name));
        manager
            .slots
            .lock()
            .unwrap()
            .insert(live_name, UploadSlot::default());

        manager.gc_tick();

        assert!(!orphan.exists(), "the unreferenced buffer is reclaimed");
        assert!(queued.exists(), "a queued upload is never deleted");
        assert!(live.exists(), "a live upload slot is never deleted");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
