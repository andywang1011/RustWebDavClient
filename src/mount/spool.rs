//! Per-service spool directory and write-back file lifecycle.
//!
//! Every service owns `%USERPROFILE%\.RustWebDavClient\spool\<profile_id>\`,
//! a sibling of `logs`. `origin.json` records the endpoint and user the
//! directory was created for: a service whose endpoint changed is treated as
//! a different target, so the directory is deleted and recreated instead of
//! replaying pending writes against the new server.
//!
//! Spool files are named after the DAV path plus a process-unique suffix, so
//! two handles (or two services) can never share one file by accident. A
//! leftover file that no queue references is never reused as a write base;
//! it is reclaimed by [`gc_orphans`] once it is old enough.

use std::collections::HashSet;
use std::ffi::OsStr;
use std::fs::{self, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::config::CachePolicy;
use crate::mount::status::sanitize_id;
use crate::webdav::{ConnectionProfile, DavError};

/// Unreferenced spool files younger than this may belong to another mount of
/// the same service, so they are left alone until they age out.
pub(crate) const ORPHAN_MAX_AGE: Duration = Duration::from_secs(60 * 60);

const ORIGIN_FILE: &str = "origin.json";
const PENDING_FILE: &str = "pending.json";
/// Handle-scoped write buffers for the direct cache modes.
const TXN_DIR: &str = "txn";
const SPOOL_ATTEMPTS: usize = 16;

static SPOOL_SEQ: AtomicU64 = AtomicU64::new(0);

/// Identity of the target a spool directory was created for.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Origin {
    pub endpoint: String,
    pub username: String,
}

impl Origin {
    fn for_profile(profile: &ConnectionProfile) -> Self {
        Self {
            endpoint: normalized_endpoint(&profile.url),
            username: profile.username.trim().to_owned(),
        }
    }
}

/// Whether `cleanup` should delete the spool of a closing handle.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Disposition {
    Remove,
    Keep,
}

/// A dirty handle still needs its spool for the upload; a queue entry owns it
/// until the retry worker succeeds. Anything else is safe to delete.
pub(crate) fn disposition(dirty: bool, queued: bool) -> Disposition {
    if dirty || queued {
        Disposition::Keep
    } else {
        Disposition::Remove
    }
}

/// `%USERPROFILE%\.RustWebDavClient\spool`, falling back to `<exe>\spool`.
pub(crate) fn service_root() -> PathBuf {
    service_root_from(std::env::var_os("USERPROFILE").as_deref())
}

/// Resolve the spool root from a profile directory, keeping the mapping
/// injectable so tests never touch the real user profile.
pub(crate) fn service_root_from(profile: Option<&OsStr>) -> PathBuf {
    match profile.filter(|value| !value.is_empty()) {
        Some(profile) => PathBuf::from(profile)
            .join(".RustWebDavClient")
            .join("spool"),
        None => exe_dir().join("spool"),
    }
}

fn exe_dir() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(Path::to_path_buf))
        .unwrap_or_else(|| PathBuf::from("."))
}

/// Directory that holds one service's spool files and retry queue.
pub(crate) fn service_dir(root: &Path, profile_id: &str) -> PathBuf {
    root.join(sanitize_id(profile_id))
}

/// Directory holding the write buffers of `Off`/`Minimal` handles.
///
/// Those files are transactions, not cache: no `pending.json` entry ever
/// references them, they die with their handle, and a leftover one is
/// reclaimed by [`gc_orphans`] like any other orphan.
pub(crate) fn txn_dir(dir: &Path) -> PathBuf {
    dir.join(TXN_DIR)
}

/// How many uploads a service still has queued.
///
/// A missing or unparsable queue counts as zero. The queue file is written
/// atomically, so this only happens before the first queued write.
pub(crate) fn pending_count(dir: &Path) -> usize {
    match fs::read_to_string(dir.join(PENDING_FILE)) {
        Ok(text) => serde_json::from_str::<Vec<serde_json::Value>>(&text)
            .map(|entries| entries.len())
            .unwrap_or(0),
        Err(_) => 0,
    }
}

/// Spool files the queue still references.
///
/// `None` means the queue exists but cannot be read: a corrupted file must not
/// look like an empty queue, or every buffer in the directory would appear
/// unreferenced and a sweep would delete uploads that are still owed to the
/// server. A missing queue really is empty.
pub(crate) fn pending_names(dir: &Path) -> Option<HashSet<String>> {
    let text = match fs::read_to_string(dir.join(PENDING_FILE)) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Some(HashSet::new()),
        Err(_) => return None,
    };
    let entries = serde_json::from_str::<Vec<serde_json::Value>>(&text).ok()?;
    Some(
        entries
            .iter()
            .filter_map(|entry| entry.get("spool_file")?.as_str())
            .filter(|name| is_spool_name(name))
            .map(str::to_owned)
            .collect(),
    )
}

/// What a service's staged data occupies on disk.
///
/// Counts spool files only: `origin.json` and `pending.json` are bookkeeping,
/// a few hundred bytes that would make every card look non-empty.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Usage {
    pub files: usize,
    pub bytes: u64,
}

/// Sum the spool files of one service, including its direct-write buffers.
///
/// Both directories are read without locking: a file appearing between the
/// two calls at worst shifts the number by one upload, and the value is only
/// ever displayed.
pub(crate) fn usage(dir: &Path) -> Usage {
    let mut usage = Usage::default();
    for folder in [dir.to_path_buf(), txn_dir(dir)] {
        let Ok(entries) = fs::read_dir(&folder) else {
            continue;
        };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if !is_spool_name(&name) {
                continue;
            }
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            if !meta.is_file() {
                continue;
            }
            usage.files += 1;
            usage.bytes += meta.len();
        }
    }
    usage
}

/// Create or validate the service directory.
///
/// A directory created for a different endpoint or username is removed and
/// recreated, so pending writes can never be replayed against a new server.
/// Read errors other than "missing" abort instead of wiping data.
pub(crate) fn prepare_service_dir(root: &Path, profile: &ConnectionProfile) -> io::Result<PathBuf> {
    let dir = service_dir(root, &profile.id);
    let wanted = Origin::for_profile(profile);
    if dir.exists() {
        match read_origin(&dir)? {
            Some(current) if current == wanted => return Ok(dir),
            Some(_) | None => {
                fs::remove_dir_all(&dir)?;
                crate::diag::log_line(
                    &serde_json::json!({
                        "event": "spool_reset",
                        "id": profile.id,
                        "dir": dir.display().to_string(),
                    })
                    .to_string(),
                );
            }
        }
    }
    fs::create_dir_all(&dir)?;
    if let Err(error) = write_origin(&dir, &wanted) {
        let _ = fs::remove_dir_all(&dir);
        return Err(error);
    }
    Ok(dir)
}

/// Delete one service's directory, tolerating handles that are still closing.
pub(crate) fn remove_service_dir(root: &Path, profile_id: &str) -> io::Result<()> {
    let dir = service_dir(root, profile_id);
    let mut last_error = None;
    for attempt in 0..5 {
        match fs::remove_dir_all(&dir) {
            Ok(()) => return Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => {
                last_error = Some(error);
                if attempt < 4 {
                    std::thread::sleep(Duration::from_millis(100));
                }
            }
        }
    }
    Err(last_error.unwrap_or_else(|| io::Error::other("spool removal failed")))
}

/// Delete directories whose service id is no longer configured.
pub(crate) fn sweep_unconfigured(root: &Path, keep: &HashSet<String>) -> usize {
    let Ok(entries) = fs::read_dir(root) else {
        return 0;
    };
    let mut removed = 0;
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if keep.contains(&name) {
            continue;
        }
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_dir() && fs::remove_dir_all(entry.path()).is_ok() {
            removed += 1;
        }
    }
    removed
}

/// Reserve a fresh, empty spool file for one write handle.
///
/// `create_new` guarantees the name was not in use, so an existing pending
/// file can never be truncated by a new write to the same path.
pub(crate) fn reserve_spool(dir: &Path, dav_path: &str) -> io::Result<PathBuf> {
    fs::create_dir_all(dir)?;
    for _ in 0..SPOOL_ATTEMPTS {
        let candidate = dir.join(candidate_name(dav_path));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(_) => return Ok(candidate),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "spool name collision",
    ))
}

/// Move a queued spool aside so the new handle owns its bytes without
/// re-uploading them twice. Returns `None` when the file is busy.
pub(crate) fn adopt_spool(dir: &Path, dav_path: &str, source: &Path) -> Option<PathBuf> {
    let target = dir.join(candidate_name(dav_path));
    fs::rename(source, &target).ok().map(|()| target)
}

/// Fill an already reserved spool buffer with the remote file's bytes.
///
/// The caller keeps ownership of the reserved path, so a failed fetch leaves
/// an empty buffer behind instead of deleting the handle's storage. A missing
/// remote file is likewise an empty base, not an error.
pub(crate) fn fill_spool<F>(spool: &Path, fetch: F) -> Result<(), DavError>
where
    F: FnOnce(&Path) -> Result<(), DavError>,
{
    match fetch(spool) {
        Ok(()) => Ok(()),
        Err(DavError::Http { status: 404, .. }) => {
            let _ = fs::write(spool, []);
            Ok(())
        }
        Err(error) => {
            let _ = fs::write(spool, []);
            Err(error)
        }
    }
}

/// Files and bytes reclaimed by one spool sweep.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct SweepOutcome {
    pub removed: usize,
    pub bytes: u64,
}

/// Reclaim unreferenced spool files by idle age and total size.
///
/// `keep` holds names owned by the pending queue or a live handle; those files
/// are never candidates. Age eviction runs first, then the size cap deletes
/// the least recently active remaining files until the reclaimable total fits.
/// Queue-referenced uploads are excluded from the cap, so a busy queue can
/// never be trimmed into data loss. The caller must skip the sweep when the
/// queue cannot be parsed, rather than passing an empty `keep` set.
///
/// Activity uses the file's modification time: an orphan buffer is never
/// reused as a write base, so its last write is its last use, and Windows
/// commonly disables NTFS last-access updates, which makes `accessed()`
/// unreliable for deciding what is stale.
pub(crate) fn sweep_orphans(
    dir: &Path,
    keep: &HashSet<String>,
    policy: &CachePolicy,
    now: SystemTime,
) -> SweepOutcome {
    struct Candidate {
        path: PathBuf,
        len: u64,
        activity: SystemTime,
    }

    let Ok(entries) = fs::read_dir(dir) else {
        return SweepOutcome::default();
    };
    let mut candidates = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !is_spool_name(&name) || keep.contains(&name) {
            continue;
        }
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if !file_type.is_file() {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        let Ok(activity) = meta.modified() else {
            continue;
        };
        candidates.push(Candidate {
            path: entry.path(),
            len: meta.len(),
            activity,
        });
    }
    // Oldest activity first; stable sorting keeps eviction deterministic.
    candidates.sort_by_key(|candidate| candidate.activity);

    let mut outcome = SweepOutcome::default();
    let mut survivors = Vec::with_capacity(candidates.len());
    for candidate in candidates {
        let too_old = policy
            .max_age
            .is_some_and(|age| now.duration_since(candidate.activity).unwrap_or_default() >= age);
        if too_old {
            if fs::remove_file(&candidate.path).is_ok() {
                outcome.removed += 1;
                outcome.bytes = outcome.bytes.saturating_add(candidate.len);
            }
        } else {
            survivors.push(candidate);
        }
    }

    if let Some(limit) = policy.max_bytes {
        // Only reclaimable (unreferenced) buffers count toward the cap.
        let mut reclaimable: u64 = survivors.iter().map(|candidate| candidate.len).sum();
        for candidate in survivors {
            if reclaimable <= limit {
                break;
            }
            if fs::remove_file(&candidate.path).is_ok() {
                reclaimable = reclaimable.saturating_sub(candidate.len);
                outcome.removed += 1;
                outcome.bytes = outcome.bytes.saturating_add(candidate.len);
            }
        }
    }
    outcome
}

/// Remove unreferenced spool files older than `max_age` without a size cap.
pub(crate) fn gc_orphans(dir: &Path, keep: &HashSet<String>, max_age: Duration) -> usize {
    sweep_orphans(
        dir,
        keep,
        &CachePolicy {
            max_age: Some(max_age),
            max_bytes: None,
            poll_interval: Duration::from_secs(60),
        },
        SystemTime::now(),
    )
    .removed
}

/// Drop the pre-upgrade global `%TEMP%\RustWebDavClient-spool` data.
///
/// Only a queue that parses as an empty list is cleaned up: entries cannot be
/// attributed to a service, and replaying them would write one service's data
/// to another. Status files (`mounts`, `suppress`) are never touched.
pub(crate) fn cleanup_legacy_temp(temp_root: &Path) -> usize {
    let legacy = temp_root.join("RustWebDavClient-spool");
    if !legacy.is_dir() {
        return 0;
    }
    let pending = legacy.join("pending.json");
    let empty = match fs::read_to_string(&pending) {
        Ok(text) => serde_json::from_str::<Vec<serde_json::Value>>(&text)
            .map(|entries| entries.is_empty())
            .unwrap_or(false),
        Err(error) if error.kind() == io::ErrorKind::NotFound => true,
        Err(_) => false,
    };
    if !empty {
        crate::diag::log_line(
            &serde_json::json!({
                "event": "legacy_spool_kept",
                "dir": legacy.display().to_string(),
            })
            .to_string(),
        );
        return 0;
    }

    let mut removed = 0;
    for name in ["pending.json", "pending.json.tmp", "pending.json.bad"] {
        if fs::remove_file(legacy.join(name)).is_ok() {
            removed += 1;
        }
    }
    if let Ok(entries) = fs::read_dir(&legacy) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if !is_legacy_spool_name(&name) {
                continue;
            }
            if entry.file_type().is_ok_and(|kind| kind.is_file())
                && fs::remove_file(entry.path()).is_ok()
            {
                removed += 1;
            }
        }
    }
    if removed > 0 {
        crate::diag::log_line(
            &serde_json::json!({
                "event": "legacy_spool_removed",
                "files": removed,
            })
            .to_string(),
        );
    }
    removed
}

fn normalized_endpoint(raw: &str) -> String {
    let trimmed = raw.trim();
    match url::Url::parse(trimmed) {
        Ok(mut url) => {
            url.set_query(None);
            url.set_fragment(None);
            let mut path = url.path().to_owned();
            if !path.ends_with('/') {
                path.push('/');
            }
            url.set_path(&path);
            url.to_string()
        }
        Err(_) => trimmed.trim_end_matches('/').to_lowercase(),
    }
}

fn candidate_name(dav_path: &str) -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos() as u64;
    let seq = SPOOL_SEQ.fetch_add(1, Ordering::Relaxed);
    format!(
        "{:016x}-{:x}-{:016x}-{:x}.tmp",
        hash_path(dav_path),
        std::process::id(),
        nanos,
        seq
    )
}

/// FNV-1a over the DAV path. Also used as the file index number.
pub(crate) fn hash_path(path: &str) -> u64 {
    let mut value = 0xcbf2_9ce4_8422_2325u64;
    for byte in path.bytes() {
        value ^= byte as u64;
        value = value.wrapping_mul(0x100_0000_01b3);
    }
    value
}

/// New layout: `<16 hex>-<pid>-<nanos>-<seq>.tmp`.
fn is_spool_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    bytes.len() > 18
        && bytes.ends_with(b".tmp")
        && bytes[16] == b'-'
        && bytes[..16].iter().all(u8::is_ascii_hexdigit)
}

/// Pre-upgrade layout: `<16 hex>.tmp` in the shared temp directory.
fn is_legacy_spool_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    bytes.len() == 20 && bytes.ends_with(b".tmp") && bytes[..16].iter().all(u8::is_ascii_hexdigit)
}

fn write_origin(dir: &Path, origin: &Origin) -> io::Result<()> {
    let tmp = dir.join(format!("{ORIGIN_FILE}.tmp"));
    let text = serde_json::to_vec_pretty(origin)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    fs::write(&tmp, text)?;
    match fs::rename(&tmp, dir.join(ORIGIN_FILE)) {
        Ok(()) => Ok(()),
        Err(error) => {
            let _ = fs::remove_file(&tmp);
            Err(error)
        }
    }
}

fn read_origin(dir: &Path) -> io::Result<Option<Origin>> {
    match fs::read_to_string(dir.join(ORIGIN_FILE)) {
        Ok(text) => Ok(serde_json::from_str(&text).ok()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::webdav::AuthKind;
    use std::cell::Cell;

    fn temp_root(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "webdav-spool-{tag}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn profile(id: &str, url: &str, username: &str) -> ConnectionProfile {
        ConnectionProfile {
            id: id.into(),
            url: url.into(),
            username: username.into(),
            auth: AuthKind::Anonymous,
            ..Default::default()
        }
    }

    #[test]
    fn root_is_a_sibling_of_logs() {
        let base = temp_root("root");
        let root = service_root_from(Some(base.as_os_str()));
        assert_eq!(root, base.join(".RustWebDavClient").join("spool"));
        assert!(root.starts_with(std::env::temp_dir()));
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn prepare_creates_origin_and_keeps_the_same_target() {
        let root = temp_root("prepare");
        let profile = profile("svc_a", "https://Example.com/dav", "u");
        let dir = prepare_service_dir(&root, &profile).unwrap();
        assert!(dir.join(ORIGIN_FILE).exists());
        let origin = read_origin(&dir).unwrap().expect("origin written");
        assert_eq!(origin.endpoint, "https://example.com/dav/");
        assert_eq!(dir, prepare_service_dir(&root, &profile).unwrap());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn changed_endpoint_wipes_the_directory() {
        let root = temp_root("reset");
        let first = profile("svc_a", "https://a.example/dav", "u");
        let dir = prepare_service_dir(&root, &first).unwrap();
        let spool = reserve_spool(&dir, "/report.txt").unwrap();
        fs::write(&spool, b"old bytes").unwrap();

        let second = profile("svc_a", "https://b.example/dav", "u");
        let dir = prepare_service_dir(&root, &second).unwrap();
        assert!(!spool.exists());
        let origin = read_origin(&dir).unwrap().unwrap();
        assert_eq!(origin.endpoint, "https://b.example/dav/");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn reserved_names_are_unique_and_well_formed() {
        let root = temp_root("unique");
        let mut names = HashSet::new();
        for _ in 0..64 {
            let spool = reserve_spool(&root, "/same/path.txt").unwrap();
            let name = spool.file_name().unwrap().to_string_lossy().into_owned();
            assert!(is_spool_name(&name), "{name}");
            assert!(names.insert(name));
        }
        assert_eq!(names.len(), 64);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn unreferenced_leftover_is_not_reused_as_write_base() {
        let root = temp_root("leftover");
        let stale = reserve_spool(&root, "/a.txt").unwrap();
        fs::write(&stale, b"stale").unwrap();
        let fresh = reserve_spool(&root, "/a.txt").unwrap();
        let calls = Cell::new(0);
        fill_spool(&fresh, |destination| {
            calls.set(calls.get() + 1);
            fs::write(destination, b"fresh").map_err(|error| DavError::Io(error.to_string()))
        })
        .unwrap();
        assert_eq!(calls.get(), 1);
        assert_ne!(fresh, stale);
        assert_eq!(fs::read(&fresh).unwrap(), b"fresh");
        assert_eq!(fs::read(&stale).unwrap(), b"stale");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn missing_remote_file_starts_empty() {
        let root = temp_root("404");
        let spool = reserve_spool(&root, "/new.txt").unwrap();
        fs::write(&spool, b"half").unwrap();
        fill_spool(&spool, |_| {
            Err(DavError::Http {
                status: 404,
                method: "GET",
                detail: String::new(),
            })
        })
        .unwrap();
        assert_eq!(fs::metadata(&spool).unwrap().len(), 0);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn failed_download_leaves_an_empty_buffer() {
        let root = temp_root("partial");
        let spool = reserve_spool(&root, "/broken.txt").unwrap();
        let result = fill_spool(&spool, |destination| {
            fs::write(destination, b"half").unwrap();
            Err(DavError::Transport("network".into()))
        });
        assert!(result.is_err());
        assert_eq!(fs::read(&spool).unwrap(), b"");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn adoption_moves_the_queued_file() {
        let root = temp_root("adopt");
        let old = reserve_spool(&root, "/a.txt").unwrap();
        fs::write(&old, b"edited").unwrap();
        let adopted = adopt_spool(&root, "/a.txt", &old).expect("adopted");
        assert!(!old.exists());
        assert_eq!(fs::read(&adopted).unwrap(), b"edited");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn gc_only_removes_old_unreferenced_files() {
        let root = temp_root("gc");
        let old_orphan = reserve_spool(&root, "/old.txt").unwrap();
        let fresh_orphan = reserve_spool(&root, "/fresh.txt").unwrap();
        let referenced = reserve_spool(&root, "/keep.txt").unwrap();
        OpenOptions::new()
            .write(true)
            .open(&old_orphan)
            .unwrap()
            .set_modified(SystemTime::now() - Duration::from_secs(2 * 60 * 60))
            .unwrap();
        OpenOptions::new()
            .write(true)
            .open(&referenced)
            .unwrap()
            .set_modified(SystemTime::now() - Duration::from_secs(2 * 60 * 60))
            .unwrap();

        let keep: HashSet<String> = [referenced
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned()]
        .into_iter()
        .collect();
        assert_eq!(gc_orphans(&root, &keep, ORPHAN_MAX_AGE), 1);
        assert!(!old_orphan.exists());
        assert!(fresh_orphan.exists());
        assert!(referenced.exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn size_cap_evicts_oldest_reclaimable_first_and_protects_queued() {
        let root = temp_root("cap");
        let oldest = reserve_spool(&root, "/old.txt").unwrap();
        let middle = reserve_spool(&root, "/mid.txt").unwrap();
        let newest = reserve_spool(&root, "/new.txt").unwrap();
        let queued = reserve_spool(&root, "/queued.txt").unwrap();
        let now = SystemTime::now();
        for (path, bytes, age_secs) in [
            (&oldest, 100u64, 1800u64),
            (&middle, 100u64, 900u64),
            (&newest, 100u64, 60u64),
            (&queued, 500u64, 3600u64),
        ] {
            fs::write(path, vec![b'x'; bytes as usize]).unwrap();
            OpenOptions::new()
                .write(true)
                .open(path)
                .unwrap()
                .set_modified(now - Duration::from_secs(age_secs))
                .unwrap();
        }
        let keep: HashSet<String> = [queued.file_name().unwrap().to_string_lossy().into_owned()]
            .into_iter()
            .collect();
        let policy = CachePolicy {
            max_age: None,
            max_bytes: Some(150),
            poll_interval: Duration::from_secs(60),
        };
        // 300 reclaimable bytes against a 150-byte cap: the two oldest orphans
        // go, the newest stays, and the protected 500-byte upload is untouched.
        let outcome = sweep_orphans(&root, &keep, &policy, now);
        assert_eq!(outcome.removed, 2);
        assert_eq!(outcome.bytes, 200);
        assert!(!oldest.exists());
        assert!(!middle.exists());
        assert!(newest.exists());
        assert!(queued.exists());
        assert_eq!(fs::metadata(&queued).unwrap().len(), 500);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn age_eviction_runs_before_size_cap() {
        let root = temp_root("age-cap");
        let stale = reserve_spool(&root, "/stale.txt").unwrap();
        let recent = reserve_spool(&root, "/recent.txt").unwrap();
        let now = SystemTime::now();
        for (path, bytes, age_secs) in [(&stale, 50u64, 7200u64), (&recent, 50u64, 60u64)] {
            fs::write(path, vec![b'x'; bytes as usize]).unwrap();
            OpenOptions::new()
                .write(true)
                .open(path)
                .unwrap()
                .set_modified(now - Duration::from_secs(age_secs))
                .unwrap();
        }
        let policy = CachePolicy {
            max_age: Some(Duration::from_secs(3600)),
            max_bytes: Some(50),
            poll_interval: Duration::from_secs(60),
        };
        let outcome = sweep_orphans(&root, &HashSet::new(), &policy, now);
        assert_eq!(outcome.removed, 1);
        assert_eq!(outcome.bytes, 50);
        assert!(!stale.exists());
        assert!(recent.exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn sweep_deletes_directories_without_a_configured_id() {
        let root = temp_root("sweep");
        let keep_dir = root.join("svc_keep");
        let drop_dir = root.join("svc_drop");
        fs::create_dir_all(&keep_dir).unwrap();
        fs::create_dir_all(&drop_dir).unwrap();
        let keep: HashSet<String> = ["svc_keep".to_owned()].into_iter().collect();
        assert_eq!(sweep_unconfigured(&root, &keep), 1);
        assert!(keep_dir.exists());
        assert!(!drop_dir.exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn legacy_cleanup_only_touches_an_empty_queue() {
        let root = temp_root("legacy-empty");
        let legacy = root.join("RustWebDavClient-spool");
        fs::create_dir_all(legacy.join("mounts")).unwrap();
        fs::write(legacy.join("pending.json"), b"[]").unwrap();
        fs::write(legacy.join("897b55dce0e695fb.tmp"), b"").unwrap();
        assert_eq!(cleanup_legacy_temp(&root), 2);
        assert!(!legacy.join("pending.json").exists());
        assert!(!legacy.join("897b55dce0e695fb.tmp").exists());
        assert!(legacy.join("mounts").is_dir());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn legacy_cleanup_keeps_a_non_empty_queue() {
        let root = temp_root("legacy-busy");
        let legacy = root.join("RustWebDavClient-spool");
        fs::create_dir_all(&legacy).unwrap();
        fs::write(
            legacy.join("pending.json"),
            br#"[{"path":"/a.txt","spool_file":"deadbeef.tmp"}]"#,
        )
        .unwrap();
        fs::write(legacy.join("deadbeefcafe0001.tmp"), b"data").unwrap();
        assert_eq!(cleanup_legacy_temp(&root), 0);
        assert!(legacy.join("pending.json").exists());
        assert!(legacy.join("deadbeefcafe0001.tmp").exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn removing_a_missing_service_directory_is_success() {
        let root = temp_root("remove");
        assert!(remove_service_dir(&root, "svc_missing").is_ok());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn declaration_disposition_keeps_dirty_or_queued_files() {
        assert_eq!(disposition(false, false), Disposition::Remove);
        assert_eq!(disposition(true, false), Disposition::Keep);
        assert_eq!(disposition(false, true), Disposition::Keep);
    }

    #[test]
    fn pending_count_reads_the_queue_and_ignores_missing_files() {
        let root = temp_root("pending-count");
        assert_eq!(pending_count(&root), 0);
        fs::write(root.join("pending.json"), b"[]").unwrap();
        assert_eq!(pending_count(&root), 0);
        fs::write(
            root.join("pending.json"),
            br#"[{"path":"/a.txt","spool_file":"x.tmp"},{"path":"/b.txt","spool_file":"y.tmp"}]"#,
        )
        .unwrap();
        assert_eq!(pending_count(&root), 2);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn pending_names_separate_an_empty_queue_from_a_broken_one() {
        let root = temp_root("pending-names");
        // No queue file at all is an empty queue, not a failure.
        assert_eq!(pending_names(&root), Some(HashSet::new()));
        fs::write(
            root.join("pending.json"),
            br#"[{"path":"/a.txt","spool_file":"0123456789abcdef-1f-2-0.tmp"},
                 {"path":"/b.txt","spool_file":"../escape.tmp"}]"#,
        )
        .unwrap();
        let names = pending_names(&root).expect("parsed");
        assert_eq!(names.len(), 1);
        assert!(names.contains("0123456789abcdef-1f-2-0.tmp"));
        // A truncated queue must not look empty: the caller has to skip the
        // sweep instead of deleting every buffer in the directory.
        fs::write(root.join("pending.json"), b"[{\"path\":").unwrap();
        assert_eq!(pending_names(&root), None);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn usage_counts_spool_files_and_their_buffers() {
        let root = temp_root("usage");
        assert_eq!(usage(&root), Usage::default());
        let queued = reserve_spool(&root, "/a.txt").unwrap();
        fs::write(&queued, b"12345").unwrap();
        let txn = txn_dir(&root);
        fs::create_dir_all(&txn).unwrap();
        let buffer = reserve_spool(&txn, "/b.txt").unwrap();
        fs::write(&buffer, b"123").unwrap();
        // Bookkeeping files sit beside the uploads and must not be counted.
        fs::write(root.join("origin.json"), b"{}").unwrap();
        fs::write(root.join("pending.json"), b"[]").unwrap();

        assert_eq!(usage(&root), Usage { files: 2, bytes: 8 });
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn txn_buffers_live_in_their_own_subdirectory() {
        let root = temp_root("txn");
        let txn = txn_dir(&root);
        assert_eq!(txn, root.join("txn"));
        let buffer = reserve_spool(&txn, "/a.txt").unwrap();
        assert!(buffer.starts_with(&txn));
        // The name still matches the spool predicate, so the orphan sweep at
        // mount reclaims one left behind by a process that was killed.
        let name = buffer.file_name().unwrap().to_string_lossy().into_owned();
        assert!(is_spool_name(&name));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn spool_name_predicate_rejects_legacy_and_foreign_names() {
        assert!(is_spool_name("0123456789abcdef-1f-18-0.tmp"));
        assert!(!is_spool_name("0123456789abcdef.tmp"));
        assert!(!is_spool_name("origin.json"));
        assert!(is_legacy_spool_name("897b55dce0e695fb.tmp"));
    }
}
