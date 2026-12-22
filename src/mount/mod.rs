//! Optional network-drive backends. The WinFsp implementation is feature-gated
//! because it needs a kernel driver, a native SDK and GPL-3.0 licensed crates.

//! Shared mount status files (used by both the GUI scanner and the mount
//! process). Not feature-gated: the GUI reads status in every build.
pub mod status;

/// Headless `--autostart` supervisor: waits for network readiness before
/// spawning the ordinary mount subprocesses.
pub mod autostart;

/// Immediate GUI → supervisor notification for `auto_mount` changes.
pub mod signal;

/// WinFsp runtime detection and guided installation.
pub mod winfsp_install;

#[cfg(feature = "winfsp")]
pub(crate) mod dll;

#[cfg(feature = "winfsp")]
pub(crate) mod writeback;

#[cfg(feature = "winfsp")]
pub(crate) mod spool;

#[cfg(feature = "winfsp")]
pub mod winfsp;

use std::process::{Child, Command, Stdio};
#[cfg(feature = "winfsp")]
use std::time::SystemTime;

#[cfg(windows)]
use std::os::windows::process::CommandExt;

use cpui::t;

use crate::webdav::{ConnectionProfile, ErrorCategory};

use self::status::{Heartbeat, MountStatus, remove_status};

/// A mount failure with its reason preserved separately from the displayed
/// text. Callers classify by `category`, never by parsing a localised string.
#[derive(Debug, Clone)]
pub struct MountFailure {
    pub message: String,
    pub category: ErrorCategory,
}

impl MountFailure {
    pub fn new(message: String, category: ErrorCategory) -> Self {
        Self { message, category }
    }

    pub fn other(message: String) -> Self {
        Self::new(message, ErrorCategory::Other)
    }
}

/// Per-profile named mutex for the mount process.
///
/// The spool directory and retry queue belong to one profile id, so two
/// mount processes for the same profile must not run under different drives.
pub mod mount_instance {
    use super::status::sanitize_id;

    /// Stable mutex identity, kept in one place for tests.
    pub fn mutex_name(profile_id: &str) -> String {
        format!(r"Local\RustWebDavClient-Mount-{}", sanitize_id(profile_id))
    }

    #[cfg(windows)]
    mod os {
        use std::ffi::c_void;
        use std::os::windows::ffi::OsStrExt;

        pub type Handle = *mut c_void;

        const ERROR_ALREADY_EXISTS: u32 = 183;

        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn CreateMutexW(
                attributes: *const c_void,
                initial_owner: i32,
                name: *const u16,
            ) -> *mut c_void;
            fn GetLastError() -> u32;
            fn CloseHandle(handle: *mut c_void) -> i32;
        }

        pub fn acquire(name: &str) -> Option<Handle> {
            let wide: Vec<u16> = std::ffi::OsStr::new(name)
                .encode_wide()
                .chain(Some(0))
                .collect();
            unsafe {
                let handle = CreateMutexW(std::ptr::null(), 1, wide.as_ptr());
                if handle.is_null() || GetLastError() == ERROR_ALREADY_EXISTS {
                    if !handle.is_null() {
                        let _ = CloseHandle(handle);
                    }
                    return None;
                }
                Some(handle)
            }
        }

        pub fn release(handle: Handle) {
            unsafe {
                let _ = CloseHandle(handle);
            }
        }
    }

    #[cfg(not(windows))]
    mod os {
        pub type Handle = ();

        pub fn acquire(_name: &str) -> Option<Handle> {
            Some(())
        }

        pub fn release(_handle: Handle) {}
    }

    /// RAII guard held for the whole lifetime of one mount process.
    pub struct Guard {
        handle: os::Handle,
    }

    impl Guard {
        pub fn acquire(profile_id: &str) -> Option<Self> {
            let handle = os::acquire(&mutex_name(profile_id))?;
            Some(Self { handle })
        }
    }

    impl Drop for Guard {
        fn drop(&mut self) {
            os::release(self.handle);
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn mutex_name_is_profile_specific() {
            assert_eq!(mutex_name("svc_a"), r"Local\RustWebDavClient-Mount-svc_a");
            assert_ne!(mutex_name("svc_a"), mutex_name("svc_b"));
        }

        #[cfg(windows)]
        #[test]
        fn only_one_guard_can_be_held_per_profile() {
            let first = Guard::acquire("svc_a").expect("first guard");
            assert!(Guard::acquire("svc_a").is_none());
            let other = Guard::acquire("svc_b").expect("other profile");
            drop(first);
            drop(other);
            assert!(Guard::acquire("svc_a").is_some());
        }
    }
}

/// Create or refresh the cache directory owned by one service.
///
/// The GUI calls this after saving a profile so a service has a predictable
/// directory before its first mount. Errors are logged, never surfaced as a
/// save failure: the mount path retries and reports them with a real error.
#[cfg(feature = "winfsp")]
pub fn prepare_service_cache(profile: &ConnectionProfile) {
    let root = spool::service_root();
    if let Err(error) = spool::prepare_service_dir(&root, profile) {
        crate::diag::log_line(
            &serde_json::json!({
                "event": "spool_prepare_failed",
                "id": profile.id,
                "error": error.to_string(),
            })
            .to_string(),
        );
    }
}

#[cfg(not(feature = "winfsp"))]
pub fn prepare_service_cache(_profile: &ConnectionProfile) {}

/// Delete the cache directory when the user deletes the service.
#[cfg(feature = "winfsp")]
pub fn remove_service_cache(profile_id: &str) {
    if let Err(error) = spool::remove_service_dir(&spool::service_root(), profile_id) {
        crate::diag::log_line(
            &serde_json::json!({
                "event": "spool_remove_failed",
                "id": profile_id,
                "error": error.to_string(),
            })
            .to_string(),
        );
    }
}

#[cfg(not(feature = "winfsp"))]
pub fn remove_service_cache(_profile_id: &str) {}

/// Remove service directories whose id is no longer in the configuration.
#[cfg(feature = "winfsp")]
pub fn sweep_service_caches(profiles: &[ConnectionProfile]) {
    let keep: std::collections::HashSet<String> = profiles
        .iter()
        .map(|profile| status::sanitize_id(&profile.id))
        .collect();
    let removed = spool::sweep_unconfigured(&spool::service_root(), &keep);
    if removed > 0 {
        crate::diag::log_line(
            &serde_json::json!({"event": "spool_sweep", "removed": removed}).to_string(),
        );
    }
}

#[cfg(not(feature = "winfsp"))]
pub fn sweep_service_caches(_profiles: &[ConnectionProfile]) {}

/// Number of uploads a service still has queued. The GUI uses this to warn
/// before switching away from a write-caching mode, and to apply a postponed
/// switch once the queue drains.
#[cfg(feature = "winfsp")]
pub fn service_pending_count(profile: &ConnectionProfile) -> usize {
    let dir = spool::service_dir(&spool::service_root(), &profile.id);
    spool::pending_count(&dir)
}

#[cfg(not(feature = "winfsp"))]
pub fn service_pending_count(_profile: &ConnectionProfile) -> usize {
    0
}

/// Ask the process that mounts `profile_id` to drop its cached directory
/// listings. The GUI only posts the request; the mount process picks it up on
/// its next tick, so browsing again re-reads from the server.
///
/// Without the winfsp feature nothing can be mounted, so this is a no-op.
#[cfg(feature = "winfsp")]
pub fn request_cache_refresh(profile_id: &str) -> std::io::Result<()> {
    status::request_refresh(profile_id)
}

#[cfg(not(feature = "winfsp"))]
pub fn request_cache_refresh(_profile_id: &str) -> std::io::Result<()> {
    Ok(())
}

/// What one service has staged on disk, for the card and the edit form.
///
/// `files` counts spool files (queued uploads and direct-write buffers), not
/// the queue metadata, so a service with nothing staged reads as zero.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CacheUsage {
    pub files: usize,
    pub bytes: u64,
}

/// Read the staged size of one service.
///
/// The GUI calls this on a slow tick, never per frame: it walks two small
/// directories per service.
#[cfg(feature = "winfsp")]
pub fn service_cache_usage(profile: &ConnectionProfile) -> CacheUsage {
    let dir = spool::service_dir(&spool::service_root(), &profile.id);
    let usage = spool::usage(&dir);
    CacheUsage {
        files: usage.files,
        bytes: usage.bytes,
    }
}

#[cfg(not(feature = "winfsp"))]
pub fn service_cache_usage(_profile: &ConnectionProfile) -> CacheUsage {
    CacheUsage::default()
}

/// Reclaim what an unmount leaves behind.
///
/// A mount process sweeps its own leftovers on the next start, so a service
/// that stays unmounted for weeks would keep them indefinitely. The GUI calls
/// this once the status file is gone — that is the only moment the process is
/// certainly dead — and only unreferenced files older than the orphan window
/// are removed, so a queue entry that is still owed to the server always
/// survives.
#[cfg(feature = "winfsp")]
pub fn sweep_after_unmount(
    profile: &ConnectionProfile,
    policy: &crate::config::CachePolicy,
) -> usize {
    let dir = spool::service_dir(&spool::service_root(), &profile.id);
    if !dir.is_dir() {
        return 0;
    }
    let Some(keep) = spool::pending_names(&dir) else {
        crate::diag::log_line(
            &serde_json::json!({
                "event": "spool_gc_skipped",
                "id": profile.id,
                "reason": "unreadable_queue",
            })
            .to_string(),
        );
        return 0;
    };
    let now = SystemTime::now();
    let main = spool::sweep_orphans(&dir, &keep, policy, now);
    // Direct-mode buffers are never queued, so nothing there is referenced.
    let txn = spool::sweep_orphans(
        &spool::txn_dir(&dir),
        &std::collections::HashSet::new(),
        policy,
        now,
    );
    let removed = main.removed + txn.removed;
    let bytes = main.bytes.saturating_add(txn.bytes);
    if removed > 0 {
        crate::diag::log_line(
            &serde_json::json!({
                "event": "spool_gc_unmount",
                "id": profile.id,
                "dir": dir.display().to_string(),
                "removed": removed,
                "bytes": bytes,
            })
            .to_string(),
        );
    }
    removed
}

#[cfg(not(feature = "winfsp"))]
pub fn sweep_after_unmount(
    _profile: &ConnectionProfile,
    _policy: &crate::config::CachePolicy,
) -> usize {
    0
}

/// Start a detached, console-free mount subprocess for one service.
/// The child writes its own status file and heartbeat; the GUI only reads it.
///
/// The `Child` handle is dropped on purpose: on Windows dropping a `Child`
/// does not terminate the process, so the mount keeps running independently of
/// the GUI. Supervisors that need crash detection use [`spawn_mount_child`].
pub fn spawn_mount(profile_id: &str, drive: &str) -> Result<u32, String> {
    Ok(spawn_mount_child(profile_id, drive)?.id())
}

/// Same as [`spawn_mount`], but returns the live `Child` so a supervisor can
/// `wait()` on it and distinguish a crash from an intentional unmount.
/// Dropping this handle later has the same detached behaviour as
/// [`spawn_mount`].
pub fn spawn_mount_child(profile_id: &str, drive: &str) -> Result<Child, String> {
    let exe = std::env::current_exe()
        .map_err(|e| t!("err-locate-exe", error = e.to_string()).to_string())?;
    let mut command = Command::new(exe);
    command.args(["--mount", drive, "--profile", profile_id]);
    // The supervisor is a GUI process with no console. Detach the standard
    // handles so the child's C runtime never inherits an unusable console
    // handle during startup.
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    command
        .spawn()
        .map_err(|e| t!("err-spawn-mount", error = e.to_string()).to_string())
}

/// Terminate a mount process and remove its status file immediately, so the
/// UI does not wait for the heartbeat window to notice the unmount.
///
/// An intentional stop is also marked before termination: a supervisor that
/// was waiting on this child consumes the marker and does not mistake the
/// exit for a crash. Writing the marker is best-effort — a diagnostics
/// failure must never block the user from unmounting.
pub fn unmount(profile_id: &str, pid: u32) -> Result<(), String> {
    if let Err(error) = status::write_suppression(profile_id, pid) {
        crate::diag::log_line(
            &serde_json::json!({
                "event": "suppress_write_failed",
                "id": profile_id,
                "pid": pid,
                "message": error.to_string(),
            })
            .to_string(),
        );
    }
    terminate_process(pid)?;
    remove_status(profile_id).map_err(|e| t!("err-clear-status", error = e.to_string()).to_string())
}

#[cfg(windows)]
fn terminate_process(pid: u32) -> Result<(), String> {
    use std::ffi::c_void;

    const PROCESS_TERMINATE: u32 = 0x0001;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn OpenProcess(access: u32, inherit: i32, pid: u32) -> *mut c_void;
        fn TerminateProcess(handle: *mut c_void, exit_code: u32) -> i32;
        fn CloseHandle(handle: *mut c_void) -> i32;
    }

    unsafe {
        let handle = OpenProcess(PROCESS_TERMINATE, 0, pid);
        if handle.is_null() {
            return Err(t!("err-process-not-found", pid = pid).to_string());
        }
        let terminated = TerminateProcess(handle, 1) != 0;
        CloseHandle(handle);
        if !terminated {
            return Err(t!("err-terminate-process", pid = pid).to_string());
        }
    }
    Ok(())
}

#[cfg(not(windows))]
fn terminate_process(_pid: u32) -> Result<(), String> {
    Err(t!("err-unmount-unsupported").to_string())
}

/// Mount `profile` as `drive` for a specific service and own its status file
/// for the lifetime of this process.
///
/// State transitions: `starting` (written here) → `mounted` (once the backend
/// confirms the filesystem started) or `failed`. On failure the file is left
/// on disk with the error so the GUI can report it; a stale heartbeat makes
/// the scanner drop it later. A normal unmount is initiated by the GUI, which
/// terminates this process and removes the file itself.
pub fn run_mount(
    profile_id: &str,
    profile: &ConnectionProfile,
    drive: &str,
) -> Result<(), MountFailure> {
    let started = MountStatus::new(profile_id, drive, std::process::id());
    let heartbeat = Heartbeat::start(started).map_err(|e| {
        MountFailure::other(t!("err-write-status", error = e.to_string()).to_string())
    })?;

    let result = mount_backend(profile, drive, || {
        heartbeat.set_state(status::MountState::Mounted, None)
    });
    if let Err(failure) = &result {
        heartbeat.set_failed(failure.message.clone(), failure.category);
    }
    result
}

#[cfg(feature = "winfsp")]
fn mount_backend(
    profile: &ConnectionProfile,
    drive: &str,
    on_mounted: impl FnOnce(),
) -> Result<(), MountFailure> {
    winfsp::mount(profile, drive, on_mounted)
}

#[cfg(not(feature = "winfsp"))]
fn mount_backend(
    _profile: &ConnectionProfile,
    _drive: &str,
    _on_mounted: impl FnOnce(),
) -> Result<(), MountFailure> {
    Err(MountFailure::other(t!("err-no-winfsp-build").to_string()))
}

/// Mount without owning a status file. Kept as a thin public entry point;
/// the binary uses `run_mount`.
#[allow(dead_code)]
pub fn mount(profile: &ConnectionProfile, drive: &str) -> Result<(), MountFailure> {
    mount_backend(profile, drive, || {})
}

#[cfg(test)]
mod tests {
    use super::{status, unmount};

    #[test]
    fn unmount_marks_suppression_before_terminating() {
        // PID 0 is never a live process, so termination is certain to fail
        // while the marker must already have been written.
        let id = "svc_unmount_marker";
        let _ = status::take_suppression(id, 0);
        assert!(unmount(id, 0).is_err());
        let path = status::suppress_dir().join(format!("{id}.json"));
        let text = std::fs::read_to_string(&path).expect("marker written before terminate");
        let marker: status::Suppression = serde_json::from_str(&text).expect("parse marker");
        assert_eq!(marker.pid, 0);
        let _ = std::fs::remove_file(path);
    }
}
