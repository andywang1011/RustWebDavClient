//! Resident supervisor for `--autostart`.
//!
//! The Windows Task Scheduler starts this mode at logon. It never creates a
//! window or dialog: its only output is the shared dated log. Unlike a one-shot
//! orchestrator it stays alive for the whole user session, watching every
//! `auto_mount` service. A mount subprocess that dies unexpectedly is restarted
//! with exponential back-off; a stop initiated by the GUI writes a suppression
//! marker first and is never mistaken for a crash.

use std::collections::{HashMap, HashSet};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

#[cfg(windows)]
use std::os::windows::process::CommandExt;

use cpui::t;

use crate::config;
use crate::diag;
use crate::webdav::{ConnectionProfile, DavClient, ErrorCategory};

use super::signal;
use super::spawn_mount_child;
use super::status::{self, MountState, MountStatus};
use super::winfsp_install;

/// Per-probe HTTP timeout. `DavClient::connect` allows 120s; that is far too
/// long to wait for a NAS that is still booting.
const PROBE_TIMEOUT: Duration = Duration::from_secs(6);
/// Exponential back-off, capped at the last entry.
const RETRY_DELAYS: [Duration; 5] = [
    Duration::from_secs(5),
    Duration::from_secs(10),
    Duration::from_secs(20),
    Duration::from_secs(40),
    Duration::from_secs(60),
];
/// A child that dies during startup (before confirming `mounted`) is retried
/// quickly: repeated forced kills leave WinFsp briefly unable to accept a new
/// host, and a multi-minute exponential back-off would stall recovery.
const STARTUP_RETRY_DELAYS: [Duration; 4] = [
    Duration::from_secs(2),
    Duration::from_secs(3),
    Duration::from_secs(5),
    Duration::from_secs(5),
];
/// Give up waiting for the network after ten minutes.
const TOTAL_BUDGET: Duration = Duration::from_secs(600);
/// How long to wait for the spawned mount process to publish its result.
const CONFIRM_TIMEOUT: Duration = Duration::from_secs(30);
const CONFIRM_POLL: Duration = Duration::from_millis(500);
/// How often the supervisor reloads config to add or retire watchers.
const CONFIG_POLL: Duration = Duration::from_secs(5);
/// Poll interval for children we cannot `wait()` on, and for suspended watches.
const WATCH_POLL: Duration = Duration::from_secs(2);
/// Grace period before an all-idle supervisor exits. Long enough to absorb a
/// quick unmount-then-remount, short enough to release the exe for upgrades.
const IDLE_EXIT_DELAY: Duration = Duration::from_secs(30);

type SharedProfiles = Arc<Mutex<Vec<ConnectionProfile>>>;

/// One JSON line per event. `id`, `attempt` and `pid` are optional so every
/// record has the same shape and can be parsed with one schema.
fn log_event(event: &str, id: Option<&str>, message: &str, attempt: Option<u32>, pid: Option<u32>) {
    let value = serde_json::json!({
        "ts": status::now_secs(),
        "event": event,
        "id": id,
        "attempt": attempt,
        "pid": pid,
        "message": message,
    });
    diag::log_line(&value.to_string());
}

fn retry_delay(attempt: u32) -> Duration {
    let index = (attempt.saturating_sub(1) as usize).min(RETRY_DELAYS.len() - 1);
    RETRY_DELAYS[index]
}

/// Sleep in short slices so a stop request does not wait out a 60s back-off.
fn sleep_or_stop(duration: Duration, stop: &AtomicBool) -> bool {
    let deadline = Instant::now() + duration;
    loop {
        if stop.load(Ordering::Relaxed) {
            return false;
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return true;
        }
        thread::sleep(remaining.min(Duration::from_millis(250)));
    }
}

/// Advance the attempt counter and wait before starting again.
fn backoff(id: &str, attempt: &mut u32, stop: &AtomicBool, reason: &str) -> bool {
    *attempt += 1;
    let delay = retry_delay(*attempt);
    log_event(
        "backoff",
        Some(id),
        &t!("log-retry", error = reason, delay = format!("{delay:?}")).to_string(),
        Some(*attempt),
        None,
    );
    sleep_or_stop(delay, stop)
}

/// Retry a process that never reached `mounted`. Kept separate from the
/// long back-off used for network waits and genuine runtime crashes.
fn startup_backoff(id: &str, attempt: &mut u32, stop: &AtomicBool, reason: &str) -> bool {
    *attempt += 1;
    let index = (attempt.saturating_sub(1) as usize).min(STARTUP_RETRY_DELAYS.len() - 1);
    let delay = STARTUP_RETRY_DELAYS[index];
    log_event(
        "backoff",
        Some(id),
        &t!("log-retry", error = reason, delay = format!("{delay:?}")).to_string(),
        Some(*attempt),
        None,
    );
    sleep_or_stop(delay, stop)
}

/// Outcome of the boot-time reachability probe.
#[derive(Debug)]
enum NetworkWait {
    /// Service answered a real WebDAV PROPFIND.
    Ready,
    /// Watch was asked to stop.
    Stopped,
    /// Credentials were rejected (401/403). Retrying would bombard the server
    /// with bad logins and can get our IP blocked, so the caller must suspend
    /// until the credentials change.
    AuthFailed(String),
    /// The configured WebDAV address answered 404. A wrong path cannot heal
    /// itself, so the caller suspends until the configuration changes.
    ConfigFailed(String),
    /// The service stayed unreachable until the total budget ran out.
    Timeout,
}

/// Wait until one service answers a real WebDAV PROPFIND, backing off between
/// attempts. Authentication failures are reported immediately and never
/// retried here: only a network/service problem earns a backoff.
fn wait_for_network(id: &str, profile: &ConnectionProfile, stop: &AtomicBool) -> NetworkWait {
    let started = Instant::now();
    let mut attempt = 0u32;
    loop {
        if stop.load(Ordering::Relaxed) {
            return NetworkWait::Stopped;
        }
        attempt += 1;
        match DavClient::probe(profile, PROBE_TIMEOUT) {
            Ok(()) => {
                log_event(
                    "probe_ok",
                    Some(id),
                    &t!("log-probe-ok").to_string(),
                    Some(attempt),
                    None,
                );
                return NetworkWait::Ready;
            }
            Err(error) if error.is_auth() => {
                log_event(
                    "probe_auth_failed",
                    Some(id),
                    &t!("log-auth-stop", error = error.to_string()).to_string(),
                    Some(attempt),
                    None,
                );
                return NetworkWait::AuthFailed(error.to_string());
            }
            Err(error) if error.is_not_found() => {
                log_event(
                    "probe_path_not_found",
                    Some(id),
                    &t!("log-path-not-found", error = error.to_string()).to_string(),
                    Some(attempt),
                    None,
                );
                return NetworkWait::ConfigFailed(error.to_string());
            }
            Err(error) => {
                if started.elapsed() >= TOTAL_BUDGET {
                    log_event(
                        "probe_timeout",
                        Some(id),
                        &t!("log-network-timeout", error = error.to_string()).to_string(),
                        Some(attempt),
                        None,
                    );
                    return NetworkWait::Timeout;
                }
                let delay = retry_delay(attempt);
                log_event(
                    "probe_retry",
                    Some(id),
                    &t!(
                        "log-retry",
                        error = &error.to_string(),
                        delay = format!("{delay:?}")
                    )
                    .to_string(),
                    Some(attempt),
                    None,
                );
                if !sleep_or_stop(delay, stop) {
                    return NetworkWait::Stopped;
                }
            }
        }
    }
}

/// A fingerprint of the URL and credentials. When it changes, a service
/// suspended by 401/403 or 404 is worth one fresh attempt; until then no bad
/// request is sent again.
fn credential_fingerprint(profile: &ConnectionProfile) -> String {
    format!(
        "{}|{:?}|{}|{}|{}",
        profile.url.trim(),
        profile.auth,
        profile.username,
        profile.password,
        profile.token
    )
}

/// A live `mounted` or `starting` record means another process already owns
/// this service. `failed` is deliberately not treated as in-progress.
fn mount_active(status: &MountStatus, now: u64, probe: status::ProcessProbe) -> bool {
    if !status::is_fresh(status, now) {
        return false;
    }
    match status.state {
        MountState::Mounted | MountState::Starting => probe(status.pid, status.started_at),
        MountState::Failed => false,
    }
}

/// Drive conflict check mirrors the GUI's three-level rule: config, live
/// mount status, then system drives. A service's own drive never conflicts.
fn drive_conflict(
    id: &str,
    profile: &ConnectionProfile,
    profiles: &[ConnectionProfile],
) -> Option<String> {
    let Some(ch) = config::valid_letter(&profile.drive) else {
        return Some(t!("err-drive-invalid").to_string());
    };
    if profiles
        .iter()
        .any(|p| p.id != id && config::valid_letter(&p.drive) == Some(ch))
    {
        return Some(t!("err-drive-config-conflict", drive = &profile.drive).to_string());
    }
    let known: HashSet<String> = profiles.iter().map(|p| p.id.clone()).collect();
    if status::scan_mounts(&known, status::now_secs(), status::process_alive)
        .iter()
        .any(|s| s.profile_id != id && config::valid_letter(&s.drive) == Some(ch))
    {
        return Some(t!("err-drive-mount-conflict", drive = &profile.drive).to_string());
    }
    if config::system_drives().contains(&ch) {
        return Some(t!("err-drive-system-conflict", drive = &profile.drive).to_string());
    }
    None
}

/// Decide whether a status record belongs to the mount process we just
/// spawned. `None` means "not usable yet" — keep polling instead of trusting
/// a leftover record from a previous run. Failed records are accepted without
/// a live-process probe because the child writes `failed` and then exits;
/// `starting`/`mounted` must still have a live PID.
fn confirmation(
    status: &MountStatus,
    expected_pid: u32,
    now: u64,
    probe: status::ProcessProbe,
) -> Option<bool> {
    if status.pid != expected_pid || !status::is_fresh(status, now) {
        return None;
    }
    match status.state {
        MountState::Mounted if probe(status.pid, status.started_at) => Some(true),
        MountState::Failed => Some(false),
        MountState::Mounted | MountState::Starting => None,
    }
}

enum ChildOutcome {
    /// Mount confirmed. The first field is the failure reason when false; the
    /// second is the structured reason from the status file, when available.
    Confirmed(Option<String>, Option<ErrorCategory>),
    Exited(Option<i32>),
    TimedOut,
    Stopped,
}

impl ChildOutcome {
    /// Whether the failure was an auth rejection, which must not be retried.
    /// Structured categories win; the text check only covers status files
    /// written by an older build that had no category field.
    fn is_auth_failure(&self) -> bool {
        match self {
            Self::Confirmed(_, Some(ErrorCategory::Authentication)) => true,
            Self::Confirmed(Some(error), None) => mount_error_is_auth(error),
            _ => false,
        }
    }
}

/// Recognise an HTTP 401/403 in a mount failure message. `run_mount` formats
/// startup PROPFIND errors as `连接服务器失败：PROPFIND 失败：HTTP 401 ...`,
/// so this is the last line of defence for a service whose credentials were
/// rejected after the boot probe succeeded.
fn mount_error_is_auth(error: &str) -> bool {
    error.contains("HTTP 401") || error.contains("HTTP 403")
}

/// Watch the child we spawned: confirm its result from the status file while
/// also noticing an early exit. A crash must not wait out the 30s confirm
/// timeout — `try_wait` detects it on the first poll.
fn wait_for_result(id: &str, child: &mut Child, stop: &AtomicBool) -> ChildOutcome {
    let pid = child.id();
    let deadline = Instant::now() + CONFIRM_TIMEOUT;
    loop {
        if stop.load(Ordering::Relaxed) {
            return ChildOutcome::Stopped;
        }
        if let Ok(Some(exit)) = child.try_wait() {
            return ChildOutcome::Exited(exit.code());
        }
        let now = status::now_secs();
        if let Some(record) = status::read_status(id) {
            match confirmation(&record, pid, now, status::process_alive) {
                Some(true) => return ChildOutcome::Confirmed(None, None),
                Some(false) => {
                    let category = record.category;
                    let error = record
                        .error
                        .unwrap_or_else(|| t!("badge-unknown-error").to_string());
                    log_event("failed", Some(id), &error, None, Some(pid));
                    return ChildOutcome::Confirmed(Some(error), category);
                }
                None => {}
            }
        }
        if Instant::now() >= deadline {
            return ChildOutcome::TimedOut;
        }
        thread::sleep(CONFIRM_POLL);
    }
}

/// Block until our child goes away, waking periodically to honour `stop`.
/// Returning `None` means the watch was stopped; the child is left running
/// because dropping a `Child` on Windows never terminates it.
fn wait_child_exit(child: &mut Child, stop: &AtomicBool) -> Option<i32> {
    loop {
        if let Ok(Some(exit)) = child.try_wait() {
            return exit.code();
        }
        if stop.load(Ordering::Relaxed) {
            return None;
        }
        thread::sleep(WATCH_POLL);
    }
}

enum ExternalExit {
    Stopped,
    Suppressed,
    Crashed,
}

/// Watch a mount we did not spawn ourselves (mounted from the GUI, or left by
/// a previous supervisor). Without a `Child` handle, liveness comes from the
/// status file, so detection is one stale window slower than a child wait.
fn wait_external_exit(id: &str, pid: u32, stop: &AtomicBool) -> ExternalExit {
    loop {
        if stop.load(Ordering::Relaxed) {
            return ExternalExit::Stopped;
        }
        let live = status::read_status(id).is_some_and(|record| {
            record.pid == pid && mount_active(&record, status::now_secs(), status::process_alive)
        });
        if !live {
            return if status::take_suppression(id, pid) {
                ExternalExit::Suppressed
            } else {
                ExternalExit::Crashed
            };
        }
        thread::sleep(WATCH_POLL);
    }
}

/// Per-service supervisor. Owned by one thread for the whole time the service
/// has `auto_mount` enabled.
fn watch_one(id: String, stop: Arc<AtomicBool>, idle: Arc<AtomicBool>, profiles: SharedProfiles) {
    log_event(
        "watch_start",
        Some(&id),
        &t!("log-watch-start").to_string(),
        None,
        None,
    );
    let mut attempt = 0u32;
    // A GUI unmount is a deliberate act: do not start it again on our own.
    // Publish it so the main loop can retire an entirely idle supervisor.
    let mut suspended = false;
    // Authentication failures (401/403) are never retried: repeated bad
    // logins can get the IP blocked. Remember the credential set that failed
    // and only try again after the user changes it.
    let mut auth_blocked: Option<String> = None;
    // A 404 points at a wrong address/path. Like an auth block, it can only
    // heal when the user edits the service, so no back-off is spent on it.
    let mut config_blocked: Option<String> = None;
    idle.store(false, Ordering::Relaxed);

    loop {
        if stop.load(Ordering::Relaxed) {
            log_event(
                "watch_stop",
                Some(&id),
                &t!("log-watch-stop-auto").to_string(),
                None,
                None,
            );
            break;
        }

        // Re-read shared config every pass: a deleted service or a switched-off
        // auto_mount must retire this watcher without restarting the process.
        let profile = {
            let guard = profiles.lock().unwrap();
            guard.iter().find(|p| p.id == id).cloned()
        };
        let Some(profile) = profile else {
            log_event(
                "watch_stop",
                Some(&id),
                &t!("log-watch-stop-deleted").to_string(),
                None,
                None,
            );
            break;
        };

        if suspended {
            // A URL or credential change is an explicit signal to retry a
            // service blocked by 404 or 401/403. The supervisor reloads
            // config every 5s, so this picks up edits made in the GUI.
            let fingerprint = credential_fingerprint(&profile);
            let auth_changed = auth_blocked
                .as_ref()
                .is_some_and(|blocked| fingerprint != *blocked);
            let config_changed = config_blocked
                .as_ref()
                .is_some_and(|blocked| fingerprint != *blocked);
            if auth_changed || config_changed {
                log_event(
                    "config_changed",
                    Some(&id),
                    &t!("log-config-changed").to_string(),
                    None,
                    None,
                );
                auth_blocked = None;
                config_blocked = None;
                suspended = false;
                idle.store(false, Ordering::Relaxed);
                attempt = 0;
            }
            let adopted = status::read_status(&id).and_then(|record| {
                mount_active(&record, status::now_secs(), status::process_alive)
                    .then_some(record.pid)
            });
            if let Some(pid) = adopted {
                log_event(
                    "adopted",
                    Some(&id),
                    &t!("log-adopt-user").to_string(),
                    None,
                    Some(pid),
                );
                suspended = false;
                idle.store(false, Ordering::Relaxed);
                match wait_external_exit(&id, pid, &stop) {
                    ExternalExit::Stopped => break,
                    ExternalExit::Suppressed => {
                        // The user unmounted a process we had adopted. Honour
                        // that intent: suspend instead of remounting at once,
                        // and report idle so an all-idle supervisor can exit.
                        attempt = 0;
                        suspended = true;
                        idle.store(true, Ordering::Relaxed);
                    }
                    ExternalExit::Crashed => {
                        if !backoff(
                            &id,
                            &mut attempt,
                            &stop,
                            &t!("log-adopt-exited").to_string(),
                        ) {
                            break;
                        }
                    }
                }
            } else if !sleep_or_stop(WATCH_POLL, &stop) {
                break;
            }
            continue;
        }

        // An already-live mount belongs to the user or a previous supervisor;
        // never spawn a second process for the same drive.
        if let Some(record) = status::read_status(&id)
            && mount_active(&record, status::now_secs(), status::process_alive)
        {
            log_event(
                "adopted",
                Some(&id),
                &t!("log-adopt-existing").to_string(),
                None,
                Some(record.pid),
            );
            match wait_external_exit(&id, record.pid, &stop) {
                ExternalExit::Stopped => break,
                ExternalExit::Suppressed => {
                    // The user unmounted a mount we adopted at startup. Honour
                    // that intent exactly like the suspended-branch case:
                    // suspend this watch and report idle instead of respawning.
                    attempt = 0;
                    suspended = true;
                    idle.store(true, Ordering::Relaxed);
                }
                ExternalExit::Crashed => {
                    if !backoff(
                        &id,
                        &mut attempt,
                        &stop,
                        &t!("log-adopt-exited").to_string(),
                    ) {
                        break;
                    }
                }
            }
            continue;
        }

        match wait_for_network(&id, &profile, &stop) {
            NetworkWait::Ready => {}
            NetworkWait::Stopped => break,
            NetworkWait::AuthFailed(error) => {
                // Suspend this service indefinitely. Only a credential change
                // (detected in the suspended branch) will try it again.
                log_event(
                    "auth_suspended",
                    Some(&id),
                    &t!("log-auth-suspended", error = &error).to_string(),
                    None,
                    None,
                );
                auth_blocked = Some(credential_fingerprint(&profile));
                suspended = true;
                attempt = 0;
                idle.store(true, Ordering::Relaxed);
                continue;
            }
            NetworkWait::ConfigFailed(error) => {
                // A wrong path is a configuration mistake, not a transient
                // outage. Stop retrying, tell the user once, and wait for an
                // edit to the address or credentials.
                log_event(
                    "path_suspended",
                    Some(&id),
                    &t!("log-path-suspended", error = &error).to_string(),
                    None,
                    None,
                );
                diag::report(
                    diag::Level::Error,
                    &t!("notify-path-title").to_string(),
                    &t!("notify-path-body", name = &profile.name).to_string(),
                    true,
                    true,
                    false,
                );
                config_blocked = Some(credential_fingerprint(&profile));
                suspended = true;
                attempt = 0;
                idle.store(true, Ordering::Relaxed);
                continue;
            }
            NetworkWait::Timeout => {
                if !backoff(
                    &id,
                    &mut attempt,
                    &stop,
                    &t!("log-network-unreachable").to_string(),
                ) {
                    break;
                }
                continue;
            }
        }

        let conflict = {
            let guard = profiles.lock().unwrap();
            drive_conflict(&id, &profile, &guard)
        };
        if let Some(reason) = conflict {
            log_event("conflict", Some(&id), &reason, None, None);
            if !backoff(&id, &mut attempt, &stop, &reason) {
                break;
            }
            continue;
        }

        let mut child = match spawn_mount_child(&id, &profile.drive) {
            Ok(child) => child,
            Err(error) => {
                log_event("spawn_failed", Some(&id), &error, None, None);
                if !backoff(
                    &id,
                    &mut attempt,
                    &stop,
                    &t!("log-spawn-failed").to_string(),
                ) {
                    break;
                }
                continue;
            }
        };
        let pid = child.id();
        log_event(
            "spawned",
            Some(&id),
            &t!("log-spawned", drive = &profile.drive).to_string(),
            None,
            Some(pid),
        );

        let outcome = wait_for_result(&id, &mut child, &stop);
        // The boot probe can succeed while the mount's own PROPFIND is
        // rejected (e.g. credentials changed in between). Never retry an
        // auth failure: bad logins in a loop get the IP blocked.
        if outcome.is_auth_failure() {
            let _ = wait_child_exit(&mut child, &stop);
            log_event(
                "auth_suspended",
                Some(&id),
                &t!("log-auth-mount-suspended").to_string(),
                None,
                Some(pid),
            );
            auth_blocked = Some(credential_fingerprint(&profile));
            suspended = true;
            attempt = 0;
            idle.store(true, Ordering::Relaxed);
            continue;
        }
        let startup_failure = matches!(&outcome, ChildOutcome::Exited(_));
        let exit_code = match outcome {
            ChildOutcome::Confirmed(None, _) => {
                log_event(
                    "mounted",
                    Some(&id),
                    &t!("log-mounted-confirmed").to_string(),
                    None,
                    Some(pid),
                );
                // A healthy mount clears the failure streak; otherwise a
                // service that crashes once an hour would keep climbing to
                // the 60s cap forever.
                attempt = 0;
                wait_child_exit(&mut child, &stop)
            }
            ChildOutcome::Confirmed(Some(_), _) => wait_child_exit(&mut child, &stop),
            ChildOutcome::Exited(code) => {
                log_event(
                    "child_exit_early",
                    Some(&id),
                    &t!("log-child-early-exit").to_string(),
                    None,
                    Some(pid),
                );
                code
            }
            ChildOutcome::TimedOut => {
                log_event(
                    "confirm_timeout",
                    Some(&id),
                    &t!("log-confirm-timeout", pid = pid).to_string(),
                    None,
                    Some(pid),
                );
                wait_child_exit(&mut child, &stop)
            }
            ChildOutcome::Stopped => None,
        };
        let Some(code) = exit_code else {
            break;
        };

        log_event(
            "child_exit",
            Some(&id),
            &t!("log-child-exit", code = format!("{code:?}")).to_string(),
            None,
            Some(pid),
        );
        if status::take_suppression(&id, pid) {
            log_event(
                "suppressed",
                Some(&id),
                &t!("log-suppressed").to_string(),
                None,
                Some(pid),
            );
            suspended = true;
            idle.store(true, Ordering::Relaxed);
            attempt = 0;
            continue;
        }
        let retry = if startup_failure {
            startup_backoff(
                &id,
                &mut attempt,
                &stop,
                &t!("log-mount-start-failed").to_string(),
            )
        } else {
            backoff(
                &id,
                &mut attempt,
                &stop,
                &t!("log-child-crashed").to_string(),
            )
        };
        if !retry {
            break;
        }
    }
    log_event(
        "watch_end",
        Some(&id),
        &t!("log-watch-end").to_string(),
        None,
        None,
    );
}

struct Watcher {
    stop: Arc<AtomicBool>,
    /// True while this watch is suspended after an intentional unmount.
    idle: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

/// Prevent two supervisors (scheduled task + manual launch) from racing to
/// mount the same service. `Local\` works for non-admin users.
#[cfg(windows)]
mod instance {
    use std::ffi::c_void;
    use std::os::windows::ffi::OsStrExt;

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

    pub struct Guard(*mut c_void);

    impl Guard {
        pub fn acquire() -> Option<Self> {
            let name: Vec<u16> = std::ffi::OsStr::new("Local\\RustWebDavClient-AutoStart")
                .encode_wide()
                .chain(Some(0))
                .collect();
            unsafe {
                let handle = CreateMutexW(std::ptr::null(), 1, name.as_ptr());
                if handle.is_null() {
                    return None;
                }
                if GetLastError() == ERROR_ALREADY_EXISTS {
                    CloseHandle(handle);
                    return None;
                }
                Some(Self(handle))
            }
        }
    }

    impl Drop for Guard {
        fn drop(&mut self) {
            unsafe {
                CloseHandle(self.0);
            }
        }
    }
}

#[cfg(not(windows))]
mod instance {
    pub struct Guard;
    impl Guard {
        pub fn acquire() -> Option<Self> {
            Some(Self)
        }
    }
}

/// Ensure a resident supervisor exists. Safe to call from the GUI: when a
/// supervisor already holds the named mutex we do nothing; otherwise a
/// headless `--autostart` process is spawned to own every `auto_mount` service.
///
/// This closes the gap where the GUI spawned mount children directly and
/// nothing watched them after a forced kill. The temporary guard is dropped
/// before spawning so the child can acquire the mutex itself.
pub fn ensure_running() -> Result<bool, String> {
    if !winfsp_install::is_installed() {
        return Ok(false);
    }
    if instance::Guard::acquire().is_none() {
        return Ok(false);
    }
    // The last supervisor exited because the user stopped every mount. Do
    // not resurrect it on a periodic check — that would remount against the
    // user's intent and keep the exe locked again.
    if status::is_idle() {
        return Ok(false);
    }
    let exe = std::env::current_exe()
        .map_err(|error| t!("err-locate-exe", error = error.to_string()).to_string())?;
    let mut command = Command::new(exe);
    command.arg("--autostart");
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
        .map_err(|error| t!("err-autostart-spawn", error = error.to_string()).to_string())?;
    Ok(true)
}

/// Entry point. Runs until the session ends; there is deliberately no return
/// value to report, so failures stay in the log and status files instead of
/// making the scheduled task look like it keeps failing to launch.
pub fn run() {
    let Some(_guard) = instance::Guard::acquire() else {
        log_event(
            "skip",
            None,
            &t!("log-already-running").to_string(),
            None,
            None,
        );
        return;
    };
    if !winfsp_install::is_installed() {
        log_event("skip", None, &t!("log-no-winfsp").to_string(), None, None);
        return;
    }
    log_event(
        "start",
        None,
        &t!("log-autostart-start").to_string(),
        None,
        None,
    );

    let profiles: SharedProfiles = Arc::new(Mutex::new(Vec::new()));
    let mut watchers: HashMap<String, Watcher> = HashMap::new();
    let mut idle_since: Option<Instant> = None;

    // A live supervisor is itself proof of mounting intent. Clear a leftover
    // marker so a manual `--autostart` launch never stays suppressed.
    status::clear_idle();
    // Hold the event open for the whole supervisor lifetime so a GUI switch
    // toggle cannot be lost between two opens. The timer below is only a
    // fallback for a missed or failed notification.
    let change_event = signal::ChangeEvent::open();

    loop {
        let config = config::load();
        let targets: HashSet<String> = config
            .profiles
            .iter()
            .filter(|profile| profile.auto_mount)
            .map(|profile| profile.id.clone())
            .collect();
        {
            let mut guard = profiles.lock().unwrap();
            *guard = config
                .profiles
                .into_iter()
                .filter(|profile| profile.auto_mount)
                .collect();
        }

        // Retire watches whose service was deleted or switched off.
        for (id, watcher) in &watchers {
            if !targets.contains(id) {
                watcher.stop.store(true, Ordering::Relaxed);
            }
        }

        // Reap finished threads before deciding what to start this pass.
        let finished: Vec<String> = watchers
            .iter()
            .filter(|(_, watcher)| {
                watcher
                    .handle
                    .as_ref()
                    .is_some_and(|handle| handle.is_finished())
            })
            .map(|(id, _)| id.clone())
            .collect();
        for id in finished {
            if let Some(watcher) = watchers.remove(&id)
                && let Some(handle) = watcher.handle
            {
                let _ = handle.join();
            }
        }

        for id in targets {
            if watchers.contains_key(&id) {
                continue;
            }
            let stop = Arc::new(AtomicBool::new(false));
            let idle = Arc::new(AtomicBool::new(false));
            let thread_stop = Arc::clone(&stop);
            let thread_idle = Arc::clone(&idle);
            let thread_profiles = Arc::clone(&profiles);
            let thread_id = id.clone();
            let handle = thread::spawn(move || {
                watch_one(thread_id, thread_stop, thread_idle, thread_profiles)
            });
            watchers.insert(
                id.clone(),
                Watcher {
                    stop,
                    idle,
                    handle: Some(handle),
                },
            );
            log_event(
                "watch_started",
                Some(&id),
                &t!("log-watch-started").to_string(),
                None,
                None,
            );
        }

        // Nothing left to watch means every mount was intentionally stopped.
        // Wait a grace period so a quick remount is adopted instead of
        // tearing down the supervisor, then exit and leave a marker so the
        // GUI does not respawn us. This releases the exe for upgrades.
        let all_idle = watchers.values().all(|w| w.idle.load(Ordering::Relaxed));
        if all_idle {
            idle_since.get_or_insert_with(Instant::now);
        } else {
            idle_since = None;
        }
        if idle_since.is_some_and(|since| since.elapsed() >= IDLE_EXIT_DELAY) {
            log_event(
                "idle_exit",
                None,
                &t!("log-idle-exit").to_string(),
                None,
                None,
            );
            for watcher in watchers.values() {
                watcher.stop.store(true, Ordering::Relaxed);
            }
            for (_, watcher) in watchers.drain() {
                if let Some(handle) = watcher.handle {
                    let _ = handle.join();
                }
            }
            let _ = status::write_idle();
            return;
        }

        if let Some(event) = &change_event {
            event.wait(CONFIG_POLL);
        } else {
            thread::sleep(CONFIG_POLL);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicBool;
    use std::time::Duration;

    use crate::webdav::{ConnectionProfile, ErrorCategory};

    use super::{
        ChildOutcome, MountState, NetworkWait, backoff, confirmation, credential_fingerprint,
        mount_active, mount_error_is_auth, retry_delay, sleep_or_stop, status, wait_for_network,
    };

    fn record(state: MountState, heartbeat: u64, pid: u32) -> status::MountStatus {
        status::MountStatus {
            profile_id: "svc_test".into(),
            drive: "X:".into(),
            pid,
            state,
            error: None,
            category: None,
            heartbeat,
            started_at: 900,
            revision: 0,
        }
    }

    #[test]
    fn drive_conflict_rejects_duplicate_configured_letter() {
        crate::i18n::install();
        let a = ConnectionProfile {
            id: "svc_a".into(),
            drive: "X:".into(),
            ..Default::default()
        };
        let b = ConnectionProfile {
            id: "svc_b".into(),
            drive: "x:".into(),
            ..Default::default()
        };
        let conflict = super::drive_conflict("svc_a", &a, &[a.clone(), b]);
        assert_eq!(conflict.as_deref(), Some("盘符 X: 已被其他服务配置"));
    }

    #[test]
    fn retry_delays_back_off_and_cap() {
        assert_eq!(retry_delay(1), Duration::from_secs(5));
        assert_eq!(retry_delay(2), Duration::from_secs(10));
        assert_eq!(retry_delay(3), Duration::from_secs(20));
        assert_eq!(retry_delay(5), Duration::from_secs(60));
        assert_eq!(retry_delay(99), Duration::from_secs(60));
        assert_eq!(retry_delay(0), Duration::from_secs(5));
    }

    #[test]
    fn only_live_mounted_or_starting_counts_as_in_progress() {
        let alive = |_pid: u32, _started: u64| true;
        let dead = |_pid: u32, _started: u64| false;
        assert!(mount_active(
            &record(MountState::Mounted, 100, 42),
            100,
            alive
        ));
        assert!(mount_active(
            &record(MountState::Starting, 100, 42),
            100,
            alive
        ));
        assert!(!mount_active(
            &record(MountState::Failed, 100, 42),
            100,
            alive
        ));
        assert!(!mount_active(
            &record(MountState::Mounted, 100, 42),
            100,
            dead
        ));
        assert!(!mount_active(
            &record(MountState::Mounted, 80, 42),
            100,
            alive
        ));
    }

    #[test]
    fn confirmation_accepts_only_own_fresh_live_mount() {
        let alive = |_pid: u32, _started: u64| true;
        let dead = |_pid: u32, _started: u64| false;
        assert_eq!(
            confirmation(&record(MountState::Mounted, 100, 42), 42, 100, alive),
            Some(true)
        );
        // A leftover record from the previous run must never be confirmed.
        assert_eq!(
            confirmation(&record(MountState::Mounted, 100, 41), 42, 100, alive),
            None
        );
        assert_eq!(
            confirmation(&record(MountState::Mounted, 80, 42), 42, 100, alive),
            None
        );
        assert_eq!(
            confirmation(&record(MountState::Mounted, 100, 42), 42, 100, dead),
            None
        );
        assert_eq!(
            confirmation(&record(MountState::Starting, 100, 42), 42, 100, alive),
            None
        );
    }

    #[test]
    fn confirmation_accepts_fresh_failed_record_after_exit() {
        let dead = |_pid: u32, _started: u64| false;
        let mut failed = record(MountState::Failed, 100, 42);
        failed.error = Some("连接失败".into());
        assert_eq!(confirmation(&failed, 42, 100, dead), Some(false));
        assert_eq!(confirmation(&failed, 41, 100, dead), None);
        assert_eq!(confirmation(&failed, 42, 80, dead), None);
    }

    #[test]
    fn stop_flag_interrupts_sleep_and_network_wait() {
        let stop = AtomicBool::new(true);
        assert!(!sleep_or_stop(Duration::from_secs(60), &stop));
        // No network request is issued once the watch has been stopped.
        assert!(matches!(
            wait_for_network("svc_test", &ConnectionProfile::default(), &stop),
            NetworkWait::Stopped
        ));
    }

    #[test]
    fn mount_error_is_auth_recognises_401_and_403_only() {
        assert!(mount_error_is_auth(
            "连接服务器失败：PROPFIND 失败：HTTP 401 Unauthorized"
        ));
        assert!(mount_error_is_auth("PROPFIND 失败：HTTP 403 Forbidden"));
        assert!(!mount_error_is_auth(
            "连接服务器失败：网络连接失败：connection refused"
        ));
        assert!(!mount_error_is_auth("WinFsp 初始化失败：xyz"));
    }

    #[test]
    fn child_confirmed_auth_failure_is_detected() {
        // Structured category wins even when the message contains no HTTP code.
        let auth = ChildOutcome::Confirmed(None, Some(ErrorCategory::Authentication));
        assert!(auth.is_auth_failure());
        // Older status files have no category; fall back to the HTTP code.
        let legacy =
            ChildOutcome::Confirmed(Some("PROPFIND 失败：HTTP 401 Unauthorized".into()), None);
        assert!(legacy.is_auth_failure());
        let network = ChildOutcome::Confirmed(
            Some("server unreachable".into()),
            Some(ErrorCategory::Network),
        );
        assert!(!network.is_auth_failure());
        assert!(!ChildOutcome::Confirmed(None, None).is_auth_failure());
    }

    #[test]
    fn credential_fingerprint_changes_only_on_auth_relevant_fields() {
        let base = ConnectionProfile {
            url: "https://dav.example/".into(),
            username: "alice".into(),
            password: "secret".into(),
            auth: crate::webdav::AuthKind::Basic,
            ..Default::default()
        };
        let original = credential_fingerprint(&base);
        let mut same = base.clone();
        same.drive = "Y:".into(); // unrelated field
        same.auto_mount = false;
        assert_eq!(credential_fingerprint(&same), original);

        let mut changed = base.clone();
        changed.password = "new-secret".into();
        assert_ne!(credential_fingerprint(&changed), original);

        let mut changed_user = base.clone();
        changed_user.username = "bob".into();
        assert_ne!(credential_fingerprint(&changed_user), original);

        // A 404 block must also lift when the address is corrected.
        let mut changed_url = base.clone();
        changed_url.url = "https://dav.example/correct/".into();
        assert_ne!(credential_fingerprint(&changed_url), original);
    }

    #[test]
    fn backoff_advances_attempt_even_when_stopped() {
        let stop = AtomicBool::new(true);
        let mut attempt = 0;
        assert!(!backoff("svc_test", &mut attempt, &stop, "测试"));
        assert_eq!(attempt, 1);
        assert!(!backoff("svc_test", &mut attempt, &stop, "测试"));
        assert_eq!(attempt, 2);
    }

    #[test]
    fn path_notification_text_renders_with_service_name() {
        use cpui::t;

        crate::i18n::install();
        let title = t!("notify-path-title").to_string();
        let body = t!("notify-path-body", name = "测试服务").to_string();
        assert!(!title.is_empty());
        assert!(body.contains("测试服务"));
    }

    #[test]
    fn probe_404_stops_without_retrying() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        crate::i18n::install();
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback server");
        let port = listener.local_addr().expect("local addr").port();
        let hits = Arc::new(AtomicUsize::new(0));
        let server_hits = Arc::clone(&hits);
        let server = std::thread::spawn(move || {
            // Accept exactly one request. A retry would be refused and would
            // show up as a transport error instead of ConfigFailed.
            if let Ok((mut stream, _)) = listener.accept() {
                server_hits.fetch_add(1, Ordering::Relaxed);
                let mut buffer = [0u8; 1024];
                let _ = stream.read(&mut buffer);
                let response =
                    "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                let _ = stream.write_all(response.as_bytes());
            }
        });

        let profile = ConnectionProfile {
            url: format!("http://127.0.0.1:{port}/wrong/"),
            ..Default::default()
        };
        let stop = Arc::new(AtomicBool::new(false));
        // A watchdog keeps a hypothetical retry bug from hanging the suite.
        let watchdog_stop = Arc::clone(&stop);
        let watchdog = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(500));
            watchdog_stop.store(true, Ordering::Relaxed);
        });

        let outcome = wait_for_network("svc_404", &profile, stop.as_ref());
        stop.store(true, Ordering::Relaxed);
        let _ = watchdog.join();
        server.join().expect("test server thread");

        assert!(
            matches!(outcome, NetworkWait::ConfigFailed(_)),
            "{outcome:?}"
        );
        assert_eq!(hits.load(Ordering::Relaxed), 1);
    }
}
