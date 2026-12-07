//! Unified date-rotated logging shared by every process of the application.
//!
//! All diagnostics — GUI, headless autostart supervisor and mount children —
//! append to `%USERPROFILE%\.RustWebDavClient\logs\YYYYMMDD.log`. Two
//! mechanisms make this safe:
//!
//! * **Date rotation**: the file name is recomputed from the *local* clock on
//!   every write and the file handle is never cached. A long-lived mount
//!   process crossing midnight therefore starts writing the next day's file
//!   without any timer or external rotation step.
//! * **Cross-process serialisation**: a named Win32 mutex guards the whole
//!   "resolve date -> open append -> write" sequence, so concurrent processes
//!   cannot interleave or lose lines. `WAIT_ABANDONED` is treated as acquired
//!   because a previous owner may have been killed (mount processes are
//!   terminated on unmount).
//!
//! Logging failures are deliberately ignored: diagnostics must never break
//! startup, mounting or write-back.

use std::ffi::OsStr;
use std::fs::{OpenOptions, create_dir_all};
use std::io::Write as _;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use windows::Win32::Foundation::{CloseHandle, HANDLE, SYSTEMTIME, WAIT_ABANDONED, WAIT_OBJECT_0};
use windows::Win32::System::SystemInformation::GetLocalTime;
use windows::Win32::System::Threading::{CreateMutexW, ReleaseMutex, WaitForSingleObject};

pub const TAG_APP: &str = "APP";
pub const TAG_AUTOSTART: &str = "AUTOSTART";
#[cfg(feature = "winfsp")]
pub const TAG_WRITEBACK: &str = "WRITEBACK";

const INFINITE: u32 = u32::MAX;

/// FNV-1a over the log directory so every process writing the same log shares
/// one lock. All installations now converge on `%USERPROFILE%`, so keying by
/// exe path would let two copies append to the same file with different locks.
fn mutex_name(dir: &Path) -> Vec<u16> {
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    for byte in dir.to_string_lossy().to_lowercase().bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    let name = format!(r"Local\RustWebDavClient-Log-{hash:016x}");
    OsStr::new(&name).encode_wide().chain(Some(0)).collect()
}

/// RAII wrapper around a named mutex. The lock is held for one log line only.
struct ProcessMutex {
    handle: HANDLE,
}

impl ProcessMutex {
    fn acquire(dir: &Path) -> Option<Self> {
        let name = mutex_name(dir);
        let handle =
            unsafe { CreateMutexW(None, false, windows::core::PCWSTR(name.as_ptr())) }.ok()?;
        let wait = unsafe { WaitForSingleObject(handle, INFINITE) };
        if wait != WAIT_OBJECT_0 && wait != WAIT_ABANDONED {
            unsafe {
                let _ = CloseHandle(handle);
            }
            return None;
        }
        Some(Self { handle })
    }
}

impl Drop for ProcessMutex {
    fn drop(&mut self) {
        unsafe {
            let _ = ReleaseMutex(self.handle);
            let _ = CloseHandle(self.handle);
        }
    }
}

fn exe_path() -> PathBuf {
    std::env::current_exe().unwrap_or_else(|_| PathBuf::from("RustWebDavClient.exe"))
}

/// Resolve the log directory from `%USERPROFILE%`, taking the profile as a
/// parameter so the mapping is testable. Falls back to `<exe dir>\logs` when
/// USERPROFILE is missing, keeping diagnostics available in stripped-down
/// environments (services, tests).
fn log_dir_from(profile: Option<&OsStr>) -> PathBuf {
    match profile.filter(|value| !value.is_empty()) {
        Some(profile) => PathBuf::from(profile)
            .join(".RustWebDavClient")
            .join("logs"),
        None => exe_path()
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join("logs"),
    }
}

fn log_dir() -> PathBuf {
    log_dir_from(std::env::var_os("USERPROFILE").as_deref())
}

/// `2026-12-05 21:06:29.123` in local time, for the line prefix.
fn timestamp(st: &SYSTEMTIME) -> String {
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}.{:03}",
        st.wYear, st.wMonth, st.wDay, st.wHour, st.wMinute, st.wSecond, st.wMilliseconds
    )
}

/// `20260911.log`, computed from the local date on every call.
fn file_name(st: &SYSTEMTIME) -> String {
    format!("{:04}{:02}{:02}.log", st.wYear, st.wMonth, st.wDay)
}

/// Write one line into `dir` for the supplied local time. Callers must hold
/// the process mutex; keeping the time as a parameter makes rotation testable.
fn write_line(dir: &Path, st: &SYSTEMTIME, tag: &str, content: &str) {
    let path = dir.join(file_name(st));
    if let Some(parent) = path.parent() {
        let _ = create_dir_all(parent);
    }
    let Ok(mut file) = OpenOptions::new().create(true).append(true).open(&path) else {
        return;
    };
    let _ = writeln!(
        file,
        "[{}] [pid={}] [{}] {}",
        timestamp(st),
        std::process::id(),
        tag,
        content
    );
}

/// Core writer, overridable `dir` keeps the rotation logic testable without
/// touching the real log directory.
fn append_to(dir: &Path, tag: &str, content: &str) {
    let Some(_guard) = ProcessMutex::acquire(dir) else {
        return;
    };
    // Resolve the date *inside* the lock and after every wait: midnight may
    // have passed while another process held the mutex.
    let st = unsafe { GetLocalTime() };
    write_line(dir, &st, tag, content);
}

/// Append one line to today's log file. Failures are ignored by design.
pub fn append(tag: &str, content: &str) {
    append_to(&log_dir(), tag, content);
}

/// Today's log file path, for user-facing messages that point at diagnostics.
#[cfg(feature = "winfsp")]
pub fn current_log_path() -> PathBuf {
    let st = unsafe { GetLocalTime() };
    logs_dir().join(file_name(&st))
}

/// Log directory exposed for the GUI's "open logs folder" action.
pub fn logs_dir() -> PathBuf {
    log_dir()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn st(year: u16, month: u16, day: u16) -> SYSTEMTIME {
        SYSTEMTIME {
            wYear: year,
            wMonth: month,
            wDayOfWeek: 0,
            wDay: day,
            wHour: 0,
            wMinute: 0,
            wSecond: 0,
            wMilliseconds: 0,
        }
    }

    #[test]
    fn file_name_uses_local_calendar_date() {
        assert_eq!(file_name(&st(2026, 9, 11)), "20260911.log");
        assert_eq!(file_name(&st(2026, 12, 5)), "20261205.log");
    }

    #[test]
    fn date_change_selects_a_different_file() {
        assert_ne!(file_name(&st(2026, 12, 31)), file_name(&st(2027, 1, 1)));
    }

    #[test]
    fn log_dir_uses_profile_when_available() {
        let dir = log_dir_from(Some(OsStr::new(r"C:\Users\Alice")));
        assert_eq!(dir, PathBuf::from(r"C:\Users\Alice\.RustWebDavClient\logs"));
    }

    #[test]
    fn log_dir_falls_back_to_exe_dir_without_profile() {
        let dir = log_dir_from(None);
        assert_eq!(dir.file_name().and_then(OsStr::to_str), Some("logs"));
        assert_eq!(dir.parent(), exe_path().parent());
    }

    #[test]
    fn mutex_name_is_stable_and_dir_specific() {
        let a = mutex_name(Path::new(r"C:\Users\Alice\.RustWebDavClient\logs"));
        let b = mutex_name(Path::new(r"C:\Users\Alice\.RustWebDavClient\logs"));
        let c = mutex_name(Path::new(r"C:\Users\Bob\.RustWebDavClient\logs"));
        assert_eq!(a, b);
        assert_ne!(a, c);
        // Windows paths are case-insensitive.
        assert_eq!(
            a,
            mutex_name(Path::new(r"C:\USERS\ALICE\.RUSTWEBDAVCLIENT\LOGS"))
        );
    }

    #[test]
    fn timestamp_includes_milliseconds() {
        let mut value = st(2026, 9, 11);
        value.wHour = 21;
        value.wMinute = 6;
        value.wSecond = 29;
        value.wMilliseconds = 123;
        assert_eq!(timestamp(&value), "2026-09-11 21:06:29.123");
    }

    #[test]
    fn midnight_rotation_writes_into_two_files() {
        // The writer resolves the file name from the supplied clock on every
        // call, so crossing midnight switches files without a cached handle.
        let dir = std::env::temp_dir().join(format!("webdav-log-rotate-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        write_line(&dir, &st(2026, 12, 31), TAG_APP, "before midnight");
        write_line(&dir, &st(2027, 1, 1), TAG_APP, "after midnight");

        let before = std::fs::read_to_string(dir.join("20261231.log")).expect("previous day");
        let after = std::fs::read_to_string(dir.join("20270101.log")).expect("new day");
        assert!(before.contains("before midnight"));
        assert!(!before.contains("after midnight"));
        assert!(after.contains("after midnight"));
        assert!(!after.contains("before midnight"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn concurrent_appends_keep_every_line_intact() {
        let dir = std::env::temp_dir().join(format!("webdav-log-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let threads = 4;
        let per_thread = 25;
        let handles: Vec<_> = (0..threads)
            .map(|thread| {
                let dir = dir.clone();
                std::thread::spawn(move || {
                    for line in 0..per_thread {
                        append_to(&dir, TAG_APP, &format!("thread-{thread}-line-{line:04}"));
                    }
                })
            })
            .collect();
        for handle in handles {
            handle.join().unwrap();
        }

        let st = unsafe { GetLocalTime() };
        let path = dir.join(file_name(&st));
        let text = std::fs::read_to_string(&path).expect("log file");
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), threads * per_thread);
        for thread in 0..threads {
            for line in 0..per_thread {
                let needle = format!("thread-{thread}-line-{line:04}");
                assert_eq!(
                    lines
                        .iter()
                        .filter(|entry| entry.ends_with(&needle))
                        .count(),
                    1,
                    "missing or duplicated line: {needle}"
                );
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
