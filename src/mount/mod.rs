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
pub mod winfsp;

use std::process::{Child, Command, Stdio};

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
