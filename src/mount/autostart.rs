//! Headless startup supervisor for `--autostart`.
//!
//! The Windows Task Scheduler starts this mode at logon. It never creates a
//! window or a dialog: its only output is `autostart.log`. Its job is to wait
//! until the WebDAV servers are actually reachable, then hand each service to
//! the normal `spawn_mount` subprocess. Once every service is handled the
//! supervisor exits; the mount subprocesses keep running on their own.

use std::collections::HashSet;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use crate::config::{self, Config};
use crate::diag;
use crate::webdav::{ConnectionProfile, DavClient};

use super::status::{self, MountState, MountStatus};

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
/// Give up waiting for the network after ten minutes.
const TOTAL_BUDGET: Duration = Duration::from_secs(600);
/// How long to wait for the spawned mount process to publish its result.
const CONFIRM_TIMEOUT: Duration = Duration::from_secs(30);
const CONFIRM_POLL: Duration = Duration::from_millis(500);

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

/// Wait until one service answers a real WebDAV PROPFIND, backing off between
/// attempts. Returns false only after the total budget is exhausted.
fn wait_for_network(id: &str, profile: &ConnectionProfile) -> bool {
    let started = Instant::now();
    let mut attempt = 0u32;
    loop {
        attempt += 1;
        match DavClient::probe(profile, PROBE_TIMEOUT) {
            Ok(()) => {
                log_event("probe_ok", Some(id), "服务可达", Some(attempt), None);
                return true;
            }
            Err(error) => {
                if started.elapsed() >= TOTAL_BUDGET {
                    log_event(
                        "probe_timeout",
                        Some(id),
                        &format!("等待网络超时：{error}"),
                        Some(attempt),
                        None,
                    );
                    return false;
                }
                let delay = retry_delay(attempt);
                log_event(
                    "probe_retry",
                    Some(id),
                    &format!("{error}；{delay:?} 后重试"),
                    Some(attempt),
                    None,
                );
                thread::sleep(delay);
            }
        }
    }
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

fn already_mounted(id: &str) -> bool {
    let Some(status) = status::read_status(id) else {
        return false;
    };
    mount_active(&status, status::now_secs(), status::process_alive)
}

/// Drive conflict check mirrors the GUI's three-level rule: config, live
/// mount status, then system drives. A service's own drive never conflicts.
fn drive_conflict(id: &str, profile: &ConnectionProfile, config: &Config) -> Option<String> {
    let Some(ch) = config::valid_letter(&profile.drive) else {
        return Some("未指定有效盘符".into());
    };
    if config
        .profiles
        .iter()
        .any(|p| p.id != id && config::valid_letter(&p.drive) == Some(ch))
    {
        return Some(format!("盘符 {} 已被其他服务配置", profile.drive));
    }
    let known: HashSet<String> = config.profiles.iter().map(|p| p.id.clone()).collect();
    if status::scan_mounts(&known, status::now_secs(), status::process_alive)
        .iter()
        .any(|s| s.profile_id != id && config::valid_letter(&s.drive) == Some(ch))
    {
        return Some(format!("盘符 {} 已被其他挂载占用", profile.drive));
    }
    if config::system_drives().contains(&ch) {
        return Some(format!("盘符 {} 已被系统占用", profile.drive));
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

/// Poll the status file until our own child reports `mounted` or `failed`.
fn wait_for_mounted(id: &str, expected_pid: u32) -> bool {
    let deadline = Instant::now() + CONFIRM_TIMEOUT;
    loop {
        let now = status::now_secs();
        if let Some(status) = status::read_status(id) {
            match confirmation(&status, expected_pid, now, status::process_alive) {
                Some(true) => {
                    log_event("mounted", Some(id), "挂载已确认", None, Some(expected_pid));
                    return true;
                }
                Some(false) => {
                    let error = status.error.unwrap_or_else(|| "未知错误".into());
                    log_event("failed", Some(id), &error, None, Some(expected_pid));
                    return false;
                }
                None => {}
            }
        }
        if Instant::now() >= deadline {
            log_event(
                "confirm_timeout",
                Some(id),
                &format!("30 秒内未确认挂载结果（期望 PID {expected_pid}）"),
                None,
                Some(expected_pid),
            );
            return false;
        }
        thread::sleep(CONFIRM_POLL);
    }
}

fn mount_one(id: &str, profile: &ConnectionProfile, config: &Config) -> bool {
    if !wait_for_network(id, profile) {
        return false;
    }
    if already_mounted(id) {
        log_event("skip", Some(id), "服务已挂载，跳过", None, None);
        return true;
    }
    if let Some(reason) = drive_conflict(id, profile, config) {
        log_event("conflict", Some(id), &reason, None, None);
        return false;
    }
    let pid = match super::spawn_mount(id, &profile.drive) {
        Ok(pid) => pid,
        Err(error) => {
            log_event("spawn_failed", Some(id), &error, None, None);
            return false;
        }
    };
    log_event(
        "spawned",
        Some(id),
        &format!("已启动挂载进程 → {}", profile.drive),
        None,
        Some(pid),
    );
    wait_for_mounted(id, pid)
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
            let name: Vec<u16> = std::ffi::OsStr::new("Local\\WebDavClient-AutoStart")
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

/// Entry point. Always returns 0: failures are reported through the log and
/// the mount status files, and a nonzero exit code would only make the
/// scheduled task look broken.
pub fn run() -> i32 {
    let started = Instant::now();
    let Some(_guard) = instance::Guard::acquire() else {
        log_event("skip", None, "已有 autostart 实例在运行", None, None);
        return 0;
    };
    log_event("start", None, "自动挂载编排启动", None, None);

    let config = Arc::new(config::load());
    let targets: Vec<(String, ConnectionProfile)> = config
        .profiles
        .iter()
        .filter(|profile| profile.auto_mount)
        .map(|profile| (profile.id.clone(), profile.clone()))
        .collect();

    if targets.is_empty() {
        log_event("skip", None, "没有启用自动挂载的服务", None, None);
        return 0;
    }
    log_event(
        "targets",
        None,
        &format!("待处理 {} 个服务", targets.len()),
        None,
        None,
    );

    // One thread per service: a slow NAS must not hold up the others.
    let handles: Vec<_> = targets
        .into_iter()
        .map(|(id, profile)| {
            let config = Arc::clone(&config);
            thread::spawn(move || mount_one(&id, &profile, &config))
        })
        .collect();

    let mut ok = 0;
    let mut failed = 0;
    for handle in handles {
        match handle.join() {
            Ok(true) => ok += 1,
            Ok(false) | Err(_) => failed += 1,
        }
    }
    log_event(
        "finish",
        None,
        &format!(
            "完成：成功 {ok}，失败 {failed}，耗时 {} 秒",
            started.elapsed().as_secs()
        ),
        None,
        None,
    );
    0
}

#[cfg(test)]
mod tests {
    use super::{MountState, confirmation, mount_active, retry_delay, status};
    use std::time::Duration;

    fn record(state: MountState, heartbeat: u64, pid: u32) -> status::MountStatus {
        status::MountStatus {
            profile_id: "svc_test".into(),
            drive: "X:".into(),
            pid,
            state,
            error: None,
            heartbeat,
            started_at: 900,
        }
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
}
