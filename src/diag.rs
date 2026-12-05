//! User-visible diagnostics for the GUI-subsystem build.
//!
//! The executable is linked as a Windows GUI application, so it has no
//! console and `eprintln!` is not usable. Fatal errors are shown in a message
//! box; informational messages are appended to a log file next to the
//! write-back queue so they can still be inspected after the fact.

use std::ffi::OsStr;
use std::fs::OpenOptions;
use std::io::Write as _;
use std::os::windows::ffi::OsStrExt;
use std::path::PathBuf;

use windows::Win32::UI::WindowsAndMessaging::{
    MB_ICONERROR, MB_ICONINFORMATION, MB_OK, MessageBoxW,
};

fn log_path() -> PathBuf {
    std::env::temp_dir()
        .join("webdav-client-spool")
        .join("app.log")
}

/// Append an informational line to `%TEMP%\webdav-client-spool\app.log`.
/// Failures are deliberately ignored: logging must never break startup.
pub fn log_info(message: &str) {
    let path = log_path();
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(file, "{message}");
    }
}

/// Append one JSON line to `%TEMP%\webdav-client-spool\autostart.log`.
/// The headless supervisor has no console and must not pop dialogs, so this
/// file is the only way to inspect what happened during boot.
pub fn log_line(json: &str) {
    let path = std::env::temp_dir()
        .join("webdav-client-spool")
        .join("autostart.log");
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(file, "{json}");
    }
}

/// Log and show an informational result (used by `--install-task` /
/// `--uninstall-task`, where the user needs to see success as well as failure).
pub fn show_info(title: &str, message: &str) {
    log_info(&format!("INFO [{title}] {message}"));
    let text: Vec<u16> = OsStr::new(message).encode_wide().chain(Some(0)).collect();
    let caption: Vec<u16> = OsStr::new(title).encode_wide().chain(Some(0)).collect();
    unsafe {
        let _ = MessageBoxW(
            None,
            windows::core::PCWSTR(text.as_ptr()),
            windows::core::PCWSTR(caption.as_ptr()),
            MB_OK | MB_ICONINFORMATION,
        );
    }
}

/// Log and show a fatal error. The message box is modal so the user can read
/// it before the process exits.
pub fn show_error(title: &str, message: &str) {
    log_info(&format!("ERROR [{title}] {message}"));
    let text: Vec<u16> = OsStr::new(message).encode_wide().chain(Some(0)).collect();
    let caption: Vec<u16> = OsStr::new(title).encode_wide().chain(Some(0)).collect();
    unsafe {
        let _ = MessageBoxW(
            None,
            windows::core::PCWSTR(text.as_ptr()),
            windows::core::PCWSTR(caption.as_ptr()),
            MB_OK | MB_ICONERROR,
        );
    }
}
