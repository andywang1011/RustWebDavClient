//! User-visible diagnostics for the GUI-subsystem build.
//!
//! The executable is linked as a Windows GUI application, so it has no
//! console and `eprintln!` is not usable. Many code paths run without a main
//! window (one-shot commands, the mount subprocess, the supervisor and WinFsp
//! callbacks), so messages are shown by spawning a second instance of this
//! executable with `--notify`, which renders a cpui `alert_dialog` using the
//! same theme as the main window. Informational details always go through
//! `logging` into the shared date-rotated log next to the executable.

use std::process::Command;

use cpui::t;

#[cfg(windows)]
use std::os::windows::process::CommandExt;

use crate::logging::{self, TAG_APP, TAG_AUTOSTART};

/// Append an informational line to today's unified log.
/// Failures are deliberately ignored: logging must never break startup.
pub fn log_info(message: &str) {
    logging::append(TAG_APP, message);
}

/// Append one autostart event to today's unified log.
/// The headless supervisor has no console and must not pop dialogs, so the
/// log is the only way to inspect what happened during boot.
pub fn log_line(json: &str) {
    logging::append(TAG_AUTOSTART, json);
}

/// Log and show an informational result (used by `--install-task` /
/// `--uninstall-task`, where the user needs to see success as well as failure).
pub fn show_info(title: &str, message: &str) {
    log_info(&format!("INFO [{title}] {message}"));
    spawn_message_window("info", title, message);
}

/// Log and show a fatal error. The message window is separate so the user can
/// read it before the calling process exits.
pub fn show_error(title: &str, message: &str) {
    log_info(&format!("ERROR [{title}] {message}"));
    spawn_message_window("error", title, message);
}

/// Log and show a warning with the same cpui message window.
pub fn show_warning(title: &str, message: &str) {
    log_info(&format!("WARNING [{title}] {message}"));
    spawn_message_window("warning", title, message);
}

/// Launch a standalone cpui window in a detached process.
///
/// Using a separate process keeps WinFsp callback threads and the headless
/// supervisor free of any GUI event loop, and gives the dialog its own main
/// thread for winit. The child is fire-and-forget: the caller must not block
/// waiting for the user, especially on a filesystem callback path.
fn spawn_message_window(kind: &str, title: &str, message: &str) {
    let exe = match std::env::current_exe() {
        Ok(exe) => exe,
        Err(error) => {
            log_info(&t!("log-notify-no-exe", error = error.to_string()).to_string());
            return;
        }
    };
    let mut command = Command::new(exe);
    command.args(notify_command_args(kind, title, message));
    command.stdin(std::process::Stdio::null());
    #[cfg(windows)]
    {
        // The parent is a GUI process with no console; detach the child from
        // any inherited console handles. CREATE_NO_WINDOW does not suppress
        // the cpui window because that is a real GUI window, not a console.
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    if let Err(error) = command.spawn() {
        log_info(
            &t!(
                "log-notify-failed",
                error = error.to_string(),
                title = title,
                message = message
            )
            .to_string(),
        );
    }
}

/// Build the exact argument vector passed to the `--notify` child.
fn notify_command_args<'a>(kind: &'a str, title: &'a str, message: &'a str) -> [&'a str; 4] {
    ["--notify", kind, title, message]
}

#[cfg(test)]
mod tests {
    use super::notify_command_args;

    #[test]
    fn notify_args_keep_message_verbatim() {
        // Newlines, backslashes and non-ASCII text (common in write-back
        // failures) must survive argument construction unchanged.
        let message = "第一行\n第二行：路径 C:\\测试";
        let args = notify_command_args("warning", "测试标题", message);
        assert_eq!(args, ["--notify", "warning", "测试标题", message]);
    }
}
