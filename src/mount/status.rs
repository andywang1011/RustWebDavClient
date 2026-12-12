//! Mount status files: the mount process owns the "current state", the GUI
//! only reads it. Truth is decided by heartbeat + PID validation, so a UI
//! restart needs no cooperation from any old process.
//!
//! Each service gets one file at `%TEMP%\RustWebDavClient-spool\mounts\<id>.json`,
//! written atomically (temp file + rename) to avoid the GUI reading a partial
//! JSON document. A file is considered live only when it parses, its profile
//! is known, its heartbeat is fresh, and the recorded PID is still the same
//! process (creation time match). Stale files are removed on scan.
//!
//! The public API is delivered ahead of its consumers: the mount process
//! (phase 3) will use `MountStatus`/`Heartbeat`/`write_status`, and the service
//! list GUI (phases 4-6) will use `scan_mounts`/`cleanup_stale`/`read_status`.
//! Allow dead code here so each phase builds warning-free until it is wired up.
#![allow(dead_code)]

use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::webdav::ErrorCategory;

/// Heartbeat interval written by the mount process.
pub const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(5);
/// A status is stale when its heartbeat is older than three intervals.
pub const STALE_AFTER_SECS: u64 = 15;
/// Tolerance when comparing recorded vs. real process creation time.
pub const PID_CREATE_TOLERANCE_SECS: u64 = 2;

/// Serialises status-file writes inside one process. Cross-process writers
/// still use unique temporary files and the revision field below.
static STATUS_WRITE_LOCK: Mutex<()> = Mutex::new(());
static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Signature of the pluggable process probe. The default implementation uses
/// Win32 APIs; tests inject a fake so liveness checks stay deterministic.
pub type ProcessProbe = fn(u32, u64) -> bool;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MountState {
    Starting,
    Mounted,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MountStatus {
    pub profile_id: String,
    pub drive: String,
    pub pid: u32,
    pub state: MountState,
    pub error: Option<String>,
    /// Structured failure reason, so callers never need to parse a localised
    /// message to decide whether credentials were rejected. `None` in older
    /// status files written before this field existed.
    #[serde(default)]
    pub category: Option<ErrorCategory>,
    pub heartbeat: u64,
    pub started_at: u64,
    /// Monotonic publish counter. Older snapshots must not replace newer ones.
    #[serde(default)]
    pub revision: u64,
}

impl MountStatus {
    pub fn new(profile_id: impl Into<String>, drive: impl Into<String>, pid: u32) -> Self {
        let now = now_secs();
        Self {
            profile_id: profile_id.into(),
            drive: drive.into(),
            pid,
            state: MountState::Starting,
            error: None,
            category: None,
            heartbeat: now,
            started_at: process_creation_unix(pid).unwrap_or(now),
            revision: 0,
        }
    }
}

/// Seconds since the Unix epoch.
pub fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// Milliseconds since the Unix epoch. Refresh requests use this resolution so
/// two clicks in the same second are both honoured.
fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

/// A collision-resistant sibling path for an atomic rename.
fn unique_sibling(path: &Path, tag: &str) -> PathBuf {
    let name = path
        .file_name()
        .map(|value| value.to_string_lossy().into_owned())
        .unwrap_or_else(|| "item".into());
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    path.with_file_name(format!("{name}.{tag}.{nanos}.{seq}"))
}

pub fn spool_dir() -> PathBuf {
    std::env::temp_dir().join("RustWebDavClient-spool")
}

pub fn mounts_dir() -> PathBuf {
    spool_dir().join("mounts")
}

/// How long an unmount marker stays trustworthy. A marker older than this is
/// discarded, so a leftover file can never suppress a future crash restart.
pub const SUPPRESS_TTL_SECS: u64 = 120;

/// Written just before an intentional unmount. The supervisor compares `pid`
/// with the child it was waiting on: a match means a user-initiated stop, a
/// mismatch (or no marker) means a crash.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Suppression {
    pub pid: u32,
    pub ts: u64,
}

pub fn suppress_dir() -> PathBuf {
    spool_dir().join("suppress")
}

fn suppression_path_at(dir: &Path, id: &str) -> PathBuf {
    dir.join(format!("{}.json", sanitize_id(id)))
}

/// Record an intentional unmount of `pid`, replacing any older marker for the
/// same service. Atomically enough for its purpose: the supervisor only reads
/// it after the child has already exited.
pub fn write_suppression_at(dir: &Path, id: &str, pid: u32) -> io::Result<()> {
    fs::create_dir_all(dir)?;
    let payload = serde_json::to_vec(&Suppression {
        pid,
        ts: now_secs(),
    })
    .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    fs::write(suppression_path_at(dir, id), payload)
}

pub fn write_suppression(id: &str, pid: u32) -> io::Result<()> {
    write_suppression_at(&suppress_dir(), id, pid)
}

/// Consume the marker for `id` if it belongs to `pid` and is still fresh.
/// Foreign or expired markers are deleted too, so they cannot accumulate or
/// accidentally suppress a later mount of the same service.
pub fn take_suppression_at(dir: &Path, id: &str, pid: u32, now: u64) -> bool {
    let path = suppression_path_at(dir, id);
    let Ok(text) = fs::read_to_string(&path) else {
        return false;
    };
    let parsed = serde_json::from_str::<Suppression>(&text).ok();
    let matched = parsed
        .as_ref()
        .is_some_and(|marker| marker.pid == pid && now.abs_diff(marker.ts) < SUPPRESS_TTL_SECS);
    let _ = fs::remove_file(&path);
    matched
}

pub fn take_suppression(id: &str, pid: u32) -> bool {
    take_suppression_at(&suppress_dir(), id, pid, now_secs())
}

/// A GUI request to drop the directory cache of a mounted service.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RefreshRequest {
    /// Milliseconds since the Unix epoch.
    pub ts: u64,
}

pub fn refresh_dir() -> PathBuf {
    spool_dir().join("refresh")
}

fn refresh_path_at(dir: &Path, id: &str) -> PathBuf {
    dir.join(format!("{}.json", sanitize_id(id)))
}

/// Ask whichever process mounts `id` to discard its cached listings.
pub fn request_refresh_at(dir: &Path, id: &str) -> io::Result<()> {
    fs::create_dir_all(dir)?;
    let payload = serde_json::to_vec(&RefreshRequest { ts: now_millis() })
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    let target = refresh_path_at(dir, id);
    let tmp = unique_sibling(&target, "write");
    fs::write(&tmp, &payload)?;
    if let Err(error) = fs::rename(&tmp, &target) {
        let _ = fs::remove_file(&tmp);
        return Err(error);
    }
    Ok(())
}

pub fn request_refresh(id: &str) -> io::Result<()> {
    request_refresh_at(&refresh_dir(), id)
}

/// Consume a request from `since` onwards, returning its timestamp.
///
/// The file is removed either way: a request older than the last honoured one
/// was already applied (or was written while nothing was mounted, in which
/// case the cache is empty anyway), so leaving it behind would only make the
/// next mount repeat the work. Equal timestamps are honoured: two clicks can
/// share a millisecond, and both of them asked for a refresh.
pub fn take_refresh_at(dir: &Path, id: &str, since: u64) -> Option<u64> {
    let path = refresh_path_at(dir, id);
    let claim = unique_sibling(&path, "claim");
    if fs::rename(&path, &claim).is_err() {
        return None;
    }
    let parsed = fs::read_to_string(&claim)
        .ok()
        .and_then(|text| serde_json::from_str::<RefreshRequest>(&text).ok());
    let _ = fs::remove_file(&claim);
    parsed.map(|request| request.ts).filter(|ts| *ts >= since)
}

pub fn take_refresh(id: &str, since: u64) -> Option<u64> {
    take_refresh_at(&refresh_dir(), id, since)
}

/// Supervisor-wide idle marker. Written when the supervisor exits because
/// every watched service was intentionally unmounted. The GUI honours it so
/// it does not immediately spawn a replacement (which would remount the very
/// services the user just stopped). Any explicit mount operation clears it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IdleMarker {
    pub ts: u64,
}

fn idle_marker_path_at(dir: &Path) -> PathBuf {
    dir.join("idle.json")
}

pub fn idle_marker_path() -> PathBuf {
    idle_marker_path_at(&spool_dir())
}

pub fn write_idle_at(dir: &Path) -> io::Result<()> {
    fs::create_dir_all(dir)?;
    let payload = serde_json::to_vec(&IdleMarker { ts: now_secs() })
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    fs::write(idle_marker_path_at(dir), payload)
}

pub fn write_idle() -> io::Result<()> {
    write_idle_at(&spool_dir())
}

pub fn clear_idle_at(dir: &Path) {
    let _ = fs::remove_file(idle_marker_path_at(dir));
}

pub fn clear_idle() {
    clear_idle_at(&spool_dir());
}

pub fn is_idle_at(dir: &Path) -> bool {
    let Ok(text) = fs::read_to_string(idle_marker_path_at(dir)) else {
        return false;
    };
    serde_json::from_str::<IdleMarker>(&text).is_ok()
}

pub fn is_idle() -> bool {
    is_idle_at(&spool_dir())
}

/// Keep status file names inside the directory and ASCII-safe.
pub(crate) fn sanitize_id(id: &str) -> String {
    let safe: String = id
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
                ch
            } else {
                '_'
            }
        })
        .collect();
    if safe.is_empty() {
        "unknown".into()
    } else {
        safe
    }
}

fn status_path_at(dir: &Path, id: &str) -> PathBuf {
    dir.join(format!("{}.json", sanitize_id(id)))
}

/// Atomically write a status file under `dir`.
pub fn write_status_at(dir: &Path, status: &MountStatus) -> io::Result<()> {
    fs::create_dir_all(dir)?;
    let _write_guard = STATUS_WRITE_LOCK.lock().unwrap();
    if let Some(current) = read_status_at(dir, &status.profile_id)
        && current.revision > status.revision
        && current.pid == status.pid
        && current.started_at == status.started_at
    {
        return Ok(());
    }
    let text = serde_json::to_vec_pretty(status)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    let target = status_path_at(dir, &status.profile_id);
    let tmp = unique_sibling(&target, "tmp");
    fs::write(&tmp, &text)?;
    if let Err(error) = fs::rename(&tmp, &target) {
        let _ = fs::remove_file(&tmp);
        return Err(error);
    }
    Ok(())
}

pub fn write_status(status: &MountStatus) -> io::Result<()> {
    write_status_at(&mounts_dir(), status)
}

/// Read a status file. A missing or corrupted file yields `None`, which is how
/// damaged JSON gets isolated from the scan.
pub fn read_status_at(dir: &Path, id: &str) -> Option<MountStatus> {
    let text = fs::read_to_string(status_path_at(dir, id)).ok()?;
    serde_json::from_str(&text).ok()
}

pub fn read_status(id: &str) -> Option<MountStatus> {
    read_status_at(&mounts_dir(), id)
}

pub fn remove_status_at(dir: &Path, id: &str) -> io::Result<()> {
    match fs::remove_file(status_path_at(dir, id)) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

pub fn remove_status(id: &str) -> io::Result<()> {
    remove_status_at(&mounts_dir(), id)
}

/// True when the heartbeat is within the staleness window in either direction
/// (a future timestamp means the system clock moved back — treat it as live).
pub fn is_fresh(status: &MountStatus, now: u64) -> bool {
    status.heartbeat.abs_diff(now) < STALE_AFTER_SECS
}

/// Full truth check: known profile, fresh heartbeat, live PID.
/// `probe` returns whether `pid` is the very process created at `started_at`.
pub fn is_valid(
    status: &MountStatus,
    now: u64,
    known_ids: &HashSet<String>,
    probe: ProcessProbe,
) -> bool {
    known_ids.contains(&status.profile_id)
        && is_fresh(status, now)
        && probe(status.pid, status.started_at)
}

/// Scan a status directory and return only live records. Invalid files are
/// returned by path so the caller can remove them explicitly.
pub fn collect_at(
    dir: &Path,
    known_ids: &HashSet<String>,
    now: u64,
    probe: ProcessProbe,
) -> (Vec<MountStatus>, Vec<PathBuf>) {
    let mut live = Vec::new();
    let mut stale = Vec::new();
    let Ok(entries) = fs::read_dir(dir) else {
        return (live, stale);
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
            continue;
        }
        let file_id = path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .unwrap_or_default();
        let parsed = fs::read_to_string(&path)
            .ok()
            .and_then(|text| serde_json::from_str::<MountStatus>(&text).ok());
        let valid = match parsed {
            Some(status) if status.profile_id == file_id => {
                if status.state == MountState::Failed {
                    // A failed mount writes its error and exits immediately,
                    // so its PID is already gone. Keep the report until the
                    // heartbeat expires instead of deleting it on first scan.
                    known_ids.contains(&status.profile_id) && is_fresh(&status, now)
                } else {
                    is_valid(&status, now, known_ids, probe)
                }
            }
            // Corrupted JSON, wrong id in file, or a non-live record: stale.
            _ => false,
        };
        if valid {
            if let Some(status) = read_status_at(dir, file_id) {
                live.push(status);
            }
        } else {
            stale.push(path);
        }
    }
    (live, stale)
}

pub fn scan_mounts(known_ids: &HashSet<String>, now: u64, probe: ProcessProbe) -> Vec<MountStatus> {
    collect_at(&mounts_dir(), known_ids, now, probe).0
}

/// Remove all stale status files and return how many were deleted.
pub fn cleanup_stale(known_ids: &HashSet<String>, now: u64, probe: ProcessProbe) -> usize {
    let (_, stale) = collect_at(&mounts_dir(), known_ids, now, probe);
    let mut removed = 0;
    for path in stale {
        if fs::remove_file(path).is_ok() {
            removed += 1;
        }
    }
    removed
}

/// Owns a mount's status file and refreshes its heartbeat on a background
/// thread. Dropping the guard stops the thread; `finish` additionally removes
/// the file (used on a clean unmount).
#[allow(dead_code)]
pub struct Heartbeat {
    state: Arc<Mutex<MountStatus>>,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

#[allow(dead_code)]
impl Heartbeat {
    /// Mutate and publish one snapshot while holding the state lock. The
    /// monotonic revision prevents a delayed writer from replacing it later.
    fn publish(state: &Mutex<MountStatus>, mutate: impl FnOnce(&mut MountStatus)) {
        let mut guard = state.lock().unwrap();
        mutate(&mut guard);
        guard.revision = guard.revision.wrapping_add(1);
        let snapshot = guard.clone();
        let _ = write_status(&snapshot);
    }

    pub fn start(status: MountStatus) -> io::Result<Self> {
        write_status(&status)?;
        let state = Arc::new(Mutex::new(status));
        let stop = Arc::new(AtomicBool::new(false));
        let shared = Arc::clone(&state);
        let flag = Arc::clone(&stop);
        let handle = thread::spawn(move || {
            loop {
                if flag.load(Ordering::Relaxed) {
                    break;
                }
                thread::sleep(HEARTBEAT_INTERVAL);
                if flag.load(Ordering::Relaxed) {
                    break;
                }
                Self::publish(&shared, |guard| {
                    guard.heartbeat = now_secs();
                });
            }
        });
        Ok(Self {
            state,
            stop,
            handle: Some(handle),
        })
    }

    pub fn set_state(&self, state: MountState, error: Option<String>) {
        Self::publish(&self.state, |guard| {
            guard.state = state;
            guard.error = error;
            guard.heartbeat = now_secs();
        });
    }

    /// Publish a failure together with its structured category. Keeping the
    /// category out of the message text means i18n can never break the
    /// "never retry a 401/403" rule.
    pub fn set_failed(&self, error: String, category: ErrorCategory) {
        // Log the stable code alongside the text so log analysis never has to
        // match localised messages. The status file carries the same code.
        let id = self.state.lock().unwrap().profile_id.clone();
        crate::diag::log_info(&format!(
            "MOUNT FAILED [{id}] code={} error={error}",
            category.code()
        ));
        Self::publish(&self.state, |guard| {
            guard.state = MountState::Failed;
            guard.error = Some(error);
            guard.category = Some(category);
            guard.heartbeat = now_secs();
        });
    }

    pub fn status(&self) -> MountStatus {
        self.state.lock().unwrap().clone()
    }

    pub fn finish(mut self) {
        let id = self.state.lock().unwrap().profile_id.clone();
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
        let _ = remove_status(&id);
    }
}

#[allow(dead_code)]
impl Drop for Heartbeat {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

/// Default process probe: PID must be alive and its creation time must match
/// the recorded stamp (guards against PID reuse). Uses raw kernel32 calls so
/// no extra `windows` crate feature — and thus no `dlltool` — is required.
pub fn process_alive(pid: u32, started_at: u64) -> bool {
    match process_creation_unix(pid) {
        Some(created) => created.abs_diff(started_at) <= PID_CREATE_TOLERANCE_SECS,
        None => false,
    }
}

#[cfg(windows)]
mod os {
    use std::ffi::c_void;

    pub const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
    pub const STILL_ACTIVE: u32 = 259;

    #[repr(C)]
    #[derive(Default)]
    pub struct FileTime {
        pub low: u32,
        pub high: u32,
    }

    pub type Handle = *mut c_void;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        pub fn OpenProcess(access: u32, inherit: i32, pid: u32) -> Handle;
        pub fn GetExitCodeProcess(handle: Handle, code: *mut u32) -> i32;
        pub fn GetProcessTimes(
            handle: Handle,
            create: *mut FileTime,
            exit: *mut FileTime,
            kernel: *mut FileTime,
            user: *mut FileTime,
        ) -> i32;
        pub fn CloseHandle(handle: Handle) -> i32;
    }
}

/// Return the process creation time as Unix seconds, if the PID is alive.
#[cfg(windows)]
pub fn process_creation_unix(pid: u32) -> Option<u64> {
    if pid == 0 {
        return None;
    }
    unsafe {
        let handle = os::OpenProcess(os::PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            return None;
        }
        let mut code = 0u32;
        let running = os::GetExitCodeProcess(handle, &mut code) != 0 && code == os::STILL_ACTIVE;
        let created = if running {
            let mut create = os::FileTime::default();
            let mut ignored = os::FileTime::default();
            if os::GetProcessTimes(
                handle,
                &mut create,
                &mut ignored,
                &mut ignored,
                &mut ignored,
            ) != 0
            {
                let ticks = ((create.high as u64) << 32) | create.low as u64;
                Some(ticks / 10_000_000)
            } else {
                None
            }
        } else {
            None
        };
        os::CloseHandle(handle);
        created.map(|ticks| ticks.saturating_sub(11_644_473_600))
    }
}

#[cfg(not(windows))]
pub fn process_creation_unix(_pid: u32) -> Option<u64> {
    None
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::{
        MountState, MountStatus, SUPPRESS_TTL_SECS, Suppression, clear_idle_at, collect_at,
        idle_marker_path_at, is_fresh, is_idle_at, is_valid, now_secs, process_alive,
        process_creation_unix, read_status_at, refresh_path_at, remove_status_at,
        request_refresh_at, suppression_path_at, take_refresh_at, take_suppression_at,
        write_idle_at, write_status_at, write_suppression_at,
    };

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    fn temp_dir() -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "webdav-status-test-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    fn status(id: &str, heartbeat: u64, started_at: u64) -> MountStatus {
        MountStatus {
            profile_id: id.into(),
            drive: "X:".into(),
            pid: 4242,
            state: MountState::Mounted,
            error: None,
            category: None,
            heartbeat,
            started_at,
            revision: 0,
        }
    }

    #[test]
    fn an_older_revision_does_not_replace_a_newer_status() {
        let dir = temp_dir();
        let mut newer = status("svc_a", 1_700_000_000, 1_699_999_990);
        newer.revision = 4;
        newer.state = MountState::Failed;
        newer.error = Some("new".into());
        write_status_at(&dir, &newer).expect("newer write");

        let mut older = status("svc_a", 1_700_000_000, 1_699_999_990);
        older.revision = 2;
        older.state = MountState::Mounted;
        older.error = None;
        write_status_at(&dir, &older).expect("older write");

        let loaded = read_status_at(&dir, "svc_a").expect("read");
        assert_eq!(loaded.revision, 4);
        assert_eq!(loaded.state, MountState::Failed);
        assert_eq!(loaded.error.as_deref(), Some("new"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn concurrent_status_writes_keep_the_largest_revision() {
        let dir = temp_dir();
        let mut handles = Vec::new();
        for revision in 1..=8u64 {
            let dir = dir.clone();
            handles.push(std::thread::spawn(move || {
                let mut record = status("svc_a", 1_700_000_000, 1_699_999_990);
                record.revision = revision;
                write_status_at(&dir, &record).expect("write");
            }));
        }
        for handle in handles {
            handle.join().expect("join");
        }
        let loaded = read_status_at(&dir, "svc_a").expect("read");
        assert_eq!(loaded.revision, 8);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn status_file_roundtrip() {
        let dir = temp_dir();
        let original = status("svc_a", 1_700_000_000, 1_699_999_990);
        write_status_at(&dir, &original).expect("write");
        let loaded = read_status_at(&dir, "svc_a").expect("read");
        assert_eq!(loaded, original);
        remove_status_at(&dir, "svc_a").expect("remove");
        assert!(read_status_at(&dir, "svc_a").is_none());
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn freshness_window_boundary() {
        let base = status("svc_a", 100, 100);
        assert!(is_fresh(&base, 114)); // 14s old
        assert!(!is_fresh(&base, 115)); // 15s old -> stale
        assert!(is_fresh(&base, 99)); // future heartbeat (clock moved back)
    }

    #[test]
    fn validity_checks_known_id_freshness_and_pid() {
        let known: HashSet<String> = ["svc_a".to_string()].into_iter().collect();
        let good = status("svc_a", 1_000, 900);
        let alive = |_pid: u32, _started: u64| true;

        assert!(is_valid(&good, 1_000, &known, alive));
        assert!(!is_valid(&good, 1_000, &HashSet::new(), alive)); // unknown id
        let expired = status("svc_a", 1_000 - 16, 900);
        assert!(!is_valid(&expired, 1_000, &known, alive)); // stale heartbeat
        let dead = |_pid: u32, _started: u64| false;
        assert!(!is_valid(&good, 1_000, &known, dead)); // dead PID
    }

    #[test]
    fn scan_isolates_corrupt_and_stale_files() {
        let dir = temp_dir();
        let known: HashSet<String> = ["svc_a".into(), "svc_c".into()].into_iter().collect();
        let now = 2_000_000_000u64;
        let alive = |_pid: u32, _started: u64| true;

        write_status_at(&dir, &status("svc_a", now, now - 10)).expect("valid");
        write_status_at(&dir, &status("svc_c", now - 60, now - 70)).expect("expired");
        write_status_at(&dir, &status("svc_x", now, now - 10)).expect("unknown");
        let bad = dir.join("svc_bad.json");
        std::fs::write(&bad, "{ not json").expect("corrupt");

        let (live, stale) = collect_at(&dir, &known, now, alive);
        assert_eq!(live.len(), 1);
        assert_eq!(live[0].profile_id, "svc_a");
        assert_eq!(stale.len(), 3, "expired + unknown + corrupt are stale");

        for path in stale {
            std::fs::remove_file(path).ok();
        }
        assert!(read_status_at(&dir, "svc_a").is_some());
        assert!(read_status_at(&dir, "svc_c").is_none());
        assert!(!bad.exists());
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn failed_status_outlives_exited_pid_until_heartbeat_expires() {
        let dir = temp_dir();
        let known: HashSet<String> = ["svc_a".into()].into_iter().collect();
        let now = 2_000_000_000u64;
        let mut failed = status("svc_a", now, now - 70);
        failed.state = MountState::Failed;
        failed.error = Some("服务器拒绝访问".into());
        write_status_at(&dir, &failed).expect("write failed status");

        // The mount process has already exited; the error must still be visible.
        let dead = |_pid: u32, _started: u64| false;
        let (live, stale) = collect_at(&dir, &known, now, dead);
        assert_eq!(live.len(), 1);
        assert_eq!(live[0].state, MountState::Failed);
        assert!(stale.is_empty());

        // Once the heartbeat expires it becomes stale like any other record.
        let (live, stale) = collect_at(&dir, &known, now + 16, dead);
        assert!(live.is_empty());
        assert_eq!(stale.len(), 1);
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn mismatched_id_in_file_is_stale() {
        let dir = temp_dir();
        let known: HashSet<String> = ["svc_a".into()].into_iter().collect();
        write_status_at(&dir, &status("svc_a", 100, 90)).expect("write");
        // Rename the file so its stem no longer matches the embedded id.
        std::fs::rename(dir.join("svc_a.json"), dir.join("svc_renamed.json")).expect("rename");
        let (live, stale) = collect_at(&dir, &known, 100, |_: u32, _: u64| true);
        assert!(live.is_empty());
        assert_eq!(stale.len(), 1);
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn suppression_marker_is_consumed_once() {
        let dir = temp_dir();
        write_suppression_at(&dir, "svc_a", 4242).expect("write");
        assert!(take_suppression_at(&dir, "svc_a", 4242, now_secs()));
        // A second look cannot suppress the same exit twice.
        assert!(!take_suppression_at(&dir, "svc_a", 4242, now_secs()));
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn suppression_marker_records_pid_and_timestamp() {
        let dir = temp_dir();
        write_suppression_at(&dir, "svc_a", 77).expect("write");
        let text =
            std::fs::read_to_string(suppression_path_at(&dir, "svc_a")).expect("read marker");
        let marker: Suppression = serde_json::from_str(&text).expect("parse marker");
        assert_eq!(marker.pid, 77);
        assert!(marker.ts <= now_secs());
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn foreign_pid_or_expired_marker_is_discarded() {
        let dir = temp_dir();
        // A leftover marker from an earlier mount must not suppress this exit.
        write_suppression_at(&dir, "svc_a", 100).expect("write");
        assert!(!take_suppression_at(&dir, "svc_a", 999, now_secs()));
        assert!(!take_suppression_at(&dir, "svc_a", 100, now_secs()));

        // Even a matching PID is ignored once the marker has aged out.
        write_suppression_at(&dir, "svc_b", 200).expect("write");
        let future = now_secs() + SUPPRESS_TTL_SECS + 1;
        assert!(!take_suppression_at(&dir, "svc_b", 200, future));
        assert!(!suppression_path_at(&dir, "svc_b").exists());
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn idle_marker_roundtrip_and_clear() {
        let dir = temp_dir();
        assert!(!is_idle_at(&dir));
        write_idle_at(&dir).expect("write idle marker");
        assert!(is_idle_at(&dir));
        clear_idle_at(&dir);
        assert!(!is_idle_at(&dir));
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn corrupt_idle_marker_is_not_idle() {
        let dir = temp_dir();
        std::fs::write(idle_marker_path_at(&dir), "{ not json").expect("write corrupt");
        assert!(!is_idle_at(&dir));
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn corrupt_suppression_marker_is_discarded() {
        let dir = temp_dir();
        std::fs::write(suppression_path_at(&dir, "svc_a"), "{ not json").expect("write");
        assert!(!take_suppression_at(&dir, "svc_a", 1, now_secs()));
        assert!(!suppression_path_at(&dir, "svc_a").exists());
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn a_refresh_request_is_honoured_once() {
        let dir = temp_dir();
        let refresh = dir.join("refresh");
        request_refresh_at(&refresh, "svc_a").expect("write request");

        let first = take_refresh_at(&refresh, "svc_a", 0).expect("first read");
        assert!(first > 0);
        assert!(
            !refresh_path_at(&refresh, "svc_a").exists(),
            "a request is consumed by the read that honours it"
        );
        assert!(
            take_refresh_at(&refresh, "svc_a", 0).is_none(),
            "the same request must not be applied twice"
        );

        // A request the caller has already passed is dropped, not replayed:
        // that is what keeps a second click after a slow tick from being
        // silently swallowed while still not repeating old work.
        request_refresh_at(&refresh, "svc_a").expect("second request");
        assert!(take_refresh_at(&refresh, "svc_a", u64::MAX).is_none());
        assert!(!refresh_path_at(&refresh, "svc_a").exists());
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn concurrent_refresh_writes_are_never_observed_as_partial_json() {
        use std::sync::Arc;
        use std::sync::atomic::AtomicBool;

        let dir = temp_dir();
        let refresh = dir.join("refresh");
        std::fs::create_dir_all(&refresh).expect("create refresh dir");

        let done = Arc::new(AtomicBool::new(false));
        let mut writers = Vec::new();
        for _ in 0..2 {
            let refresh = refresh.clone();
            writers.push(std::thread::spawn(move || {
                for _ in 0..200 {
                    request_refresh_at(&refresh, "svc_a").expect("write marker");
                }
            }));
        }

        // The published path must always hold a complete JSON document: the
        // writer renames a finished temp file into place instead of writing
        // directly to the path the reader opens.
        let published = refresh_path_at(&refresh, "svc_a");
        let observer_done = Arc::clone(&done);
        let observer = std::thread::spawn(move || {
            let mut observed = 0usize;
            while !observer_done.load(Ordering::Relaxed) {
                if let Ok(text) = std::fs::read_to_string(&published) {
                    let parsed: Result<super::RefreshRequest, _> = serde_json::from_str(&text);
                    assert!(parsed.is_ok(), "partial JSON observed: {text}");
                    observed += 1;
                }
            }
            observed
        });

        // A consuming reader must accept complete markers without panicking.
        let taker_refresh = refresh.clone();
        let taker_done = Arc::clone(&done);
        let taker = std::thread::spawn(move || {
            let mut accepted = 0usize;
            while !taker_done.load(Ordering::Relaxed) {
                if take_refresh_at(&taker_refresh, "svc_a", 1).is_some() {
                    accepted += 1;
                }
            }
            accepted
        });

        for writer in writers {
            writer.join().expect("writer");
        }
        done.store(true, Ordering::Relaxed);
        let observed = observer.join().expect("observer");
        let accepted = taker.join().expect("taker");

        assert!(observed > 0, "the observer must see published markers");
        assert!(accepted > 0, "the taker must accept complete markers");

        let leftovers: Vec<_> = std::fs::read_dir(&refresh)
            .expect("read dir")
            .filter_map(|entry| entry.ok())
            .filter(|entry| {
                let name = entry.file_name().to_string_lossy().into_owned();
                name.contains(".write.") || name.contains(".claim.")
            })
            .collect();
        assert!(
            leftovers.is_empty(),
            "no partial temp or claim files may remain"
        );
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn corrupt_refresh_marker_is_discarded() {
        let dir = temp_dir();
        let refresh = dir.join("refresh");
        std::fs::create_dir_all(&refresh).expect("create refresh dir");
        std::fs::write(refresh_path_at(&refresh, "svc_a"), "{ not json").expect("write");
        assert!(take_refresh_at(&refresh, "svc_a", 0).is_none());
        assert!(!refresh_path_at(&refresh, "svc_a").exists());
        std::fs::remove_dir_all(dir).ok();
    }

    #[cfg(windows)]
    #[test]
    fn process_probe_detects_live_dead_and_reused() {
        let pid = std::process::id();
        let created = process_creation_unix(pid).expect("current process creation time");
        assert!(process_alive(pid, created));
        assert!(!process_alive(pid, created.saturating_sub(60)));
        assert!(!process_alive(u32::MAX, created));
        assert!(created <= now_secs());
    }
}
