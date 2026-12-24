//! User-visible diagnostics for the GUI-subsystem build.
//!
//! The executable is linked as a Windows GUI application, so it has no
//! console and `eprintln!` is not usable. Many code paths run without a main
//! window (one-shot commands, the mount subprocess and WinFsp callbacks), so
//! messages are shown by spawning a second instance of this executable with
//! `--notify`. That child posts a Windows system notification; if the service
//! refuses, the failure is recorded in the same log. Informational details
//! always go through `logging` into the shared date-rotated log next to the
//! executable.

use std::process::Command;

use cpui::t;
use cpui_notify::{Notification, Notifications, Waker};

#[cfg(windows)]
use std::os::windows::process::CommandExt;

use crate::logging::{self, TAG_APP, TAG_AUTOSTART};
use crate::message_window::MessageKind;

/// Which channel carries a diagnostic to the user.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Channel {
    /// Leave a note for the running GUI to show as a toast.
    GuiQueue,
    /// Post a Windows system notification from a detached child.
    SystemToast,
    /// The GUI already shows this event; do not notify again.
    Skip,
}

/// Pick the channel for one diagnostic. Every notification path goes through
/// this function, so the GUI-versus-headless decision lives in one place.
///
/// A running GUI receives in-app notices. An event the GUI already presents
/// through its own state (a failed mount read from the status file) is skipped
/// there to avoid a duplicate; with no GUI, that event still needs a system
/// notification because nothing else can show it.
pub fn choose_channel(gui_running: bool, gui_has_own_channel: bool) -> Channel {
    if !gui_running {
        Channel::SystemToast
    } else if gui_has_own_channel {
        Channel::Skip
    } else {
        Channel::GuiQueue
    }
}

/// Severity of a diagnostic, used as the log prefix.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Level {
    Info,
    /// Only constructed by `show_warning`, used by the winfsp write-back path.
    #[cfg_attr(not(feature = "winfsp"), allow(dead_code))]
    Warning,
    Error,
}

impl Level {
    fn label(self) -> &'static str {
        match self {
            Self::Info => "INFO",
            Self::Warning => "WARNING",
            Self::Error => "ERROR",
        }
    }

    fn kind(self) -> &'static str {
        match self {
            Self::Info => "info",
            Self::Warning => "warning",
            Self::Error => "error",
        }
    }
}

/// Format one APP log line. An empty title keeps the original plain message
/// so informational lines do not change shape after the refactor.
fn format_log_line(level: Level, title: &str, message: &str) -> String {
    if title.is_empty() {
        message.to_owned()
    } else {
        format!("{} [{title}] {message}", level.label())
    }
}

/// Unified diagnostic outlet: `log` writes the shared APP log, `notify` routes
/// a user-visible message through `choose_channel`. The two switches are
/// independent, so a caller can log only, notify only, or do both.
///
/// `gui_has_own_channel` marks failures the GUI already presents from its own
/// state (status files), which are skipped while a GUI runs.
pub fn report(
    level: Level,
    title: &str,
    message: &str,
    log: bool,
    notify: bool,
    gui_has_own_channel: bool,
) {
    if log {
        logging::append(TAG_APP, &format_log_line(level, title, message));
    }
    if notify {
        let channel = choose_channel(
            crate::gui_instance::Guard::is_running(),
            gui_has_own_channel,
        );
        match channel {
            Channel::GuiQueue => {
                if let Err(error) =
                    crate::gui_notice::post(MessageKind::parse(level.kind()), title, message)
                {
                    log_info(&format!(
                        "NOTICE queue failed: {error}; title=[{title}] message=[{message}]"
                    ));
                }
            }
            Channel::SystemToast => spawn_notification(level.kind(), title, message),
            Channel::Skip => {}
        }
    }
}

/// Append an informational line to today's unified log.
/// Failures are deliberately ignored: logging must never break startup.
pub fn log_info(message: &str) {
    report(Level::Info, "", message, true, false, false);
}

/// Append one autostart event to today's unified log.
/// The headless supervisor has no console and must not pop dialogs, so the
/// log is the only way to inspect what happened during boot.
pub fn log_line(json: &str) {
    logging::append(TAG_AUTOSTART, json);
}

/// Build one structured event with the same six-field schema as the
/// `[AUTOSTART]` supervisor events. GUI events have no retry attempt, so
/// `attempt` stays `null` and optional `id` is emitted as `null` when absent.
fn event_json(ts: u64, event: &str, id: Option<&str>, message: &str) -> serde_json::Value {
    serde_json::json!({
        "ts": ts,
        "event": event,
        "id": id,
        "attempt": null,
        "pid": std::process::id(),
        "message": message,
    })
}

/// Append one structured `[APP]` event to today's unified log.
///
/// Keeping the same schema as `[AUTOSTART]` lets both GUI and headless
/// failures be parsed by one reader without tagging GUI errors as autostart.
pub fn log_json(event: &str, id: Option<&str>, message: &str) {
    let json = event_json(crate::mount::status::now_secs(), event, id, message);
    logging::append(TAG_APP, &json.to_string());
}

/// Log and show an informational result (used by `--install-task` /
/// `--uninstall-task`, where the user needs to see success as well as failure).
pub fn show_info(title: &str, message: &str) {
    report(Level::Info, title, message, true, true, false);
}

/// Log and show a fatal error. The notification is posted by a detached child
/// so the user can read it after the calling process exits.
pub fn show_error(title: &str, message: &str) {
    report(Level::Error, title, message, true, true, false);
}

/// Log and show a warning with the same detached notification child.
pub fn show_warning(title: &str, message: &str) {
    report(Level::Warning, title, message, true, true, false);
}

/// Show a message as a Windows system notification from a windowless process.
///
/// This runs in the detached `--notify` child, which has no cpui window and no
/// event loop. `cpui-notify` needs only a `Waker` to post a toast; the empty
/// closure is enough because error notices are read, not clicked. The toast
/// remains visible after this short-lived process exits.
///
/// Returns the service error so the caller can log it when notifications are
/// disabled or unavailable.
pub fn show_system_notification(title: &str, message: &str) -> Result<(), cpui_notify::Error> {
    let notifications = Notifications::new("RustWebDavClient", Waker::new(|| {}))?;
    let notification = Notification::new(title.to_owned())
        .body(message.to_owned())
        .show_in_front(true);
    notifications.send("diagnostic", notification)
}

/// Spawn a detached child that posts the notification.
///
/// Using a separate process keeps WinFsp callback threads free of any GUI or
/// COM setup, and lets the caller return at once even on a filesystem callback
/// path. The child is fire-and-forget.
fn spawn_notification(kind: &str, title: &str, message: &str) {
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
        // any inherited console handles.
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    if let Err(error) = command.spawn() {
        log_info(&format!(
            "NOTIFY failed to spawn child: {error}; title=[{title}] message=[{message}]"
        ));
    }
}

/// Build the exact argument vector passed to the `--notify` child.
fn notify_command_args<'a>(kind: &'a str, title: &'a str, message: &'a str) -> [&'a str; 4] {
    ["--notify", kind, title, message]
}

#[cfg(test)]
mod tests {
    use super::{Channel, Level, choose_channel, event_json, format_log_line, notify_command_args};

    #[test]
    fn no_gui_always_uses_system_notification() {
        // Without a GUI there is no window to render a toast, so every
        // diagnostic must reach the user through the system channel.
        assert_eq!(choose_channel(false, false), Channel::SystemToast);
        assert_eq!(choose_channel(false, true), Channel::SystemToast);
    }

    #[test]
    fn gui_without_own_channel_queues_a_notice() {
        // Headless helpers such as write-back have no GUI representation;
        // a running GUI must turn their message into a toast.
        assert_eq!(choose_channel(true, false), Channel::GuiQueue);
    }

    #[test]
    fn gui_with_own_channel_skips_duplicate() {
        // A failed mount already produces a toast from its status file, so
        // the child must not push a second notification while a GUI runs.
        assert_eq!(choose_channel(true, true), Channel::Skip);
    }

    #[test]
    fn notify_args_keep_message_verbatim() {
        // Newlines, backslashes and non-ASCII text (common in write-back
        // failures) must survive argument construction unchanged.
        let message = "第一行\n第二行：路径 C:\\测试";
        let args = notify_command_args("warning", "测试标题", message);
        assert_eq!(args, ["--notify", "warning", "测试标题", message]);
    }

    #[test]
    fn plain_log_line_keeps_message_without_title() {
        // log_info passes an empty title; its output must stay byte-identical
        // to the pre-refactor plain log line.
        assert_eq!(format_log_line(Level::Info, "", "原始日志"), "原始日志");
    }

    #[test]
    fn titled_log_line_uses_level_prefix() {
        assert_eq!(
            format_log_line(Level::Error, "挂载失败", "HTTP 401"),
            "ERROR [挂载失败] HTTP 401"
        );
        assert_eq!(
            format_log_line(Level::Warning, "写回", "重试"),
            "WARNING [写回] 重试"
        );
        assert_eq!(
            format_log_line(Level::Info, "任务", "已注册"),
            "INFO [任务] 已注册"
        );
    }

    #[test]
    fn level_values_match_log_and_cli_formats() {
        assert_eq!(Level::Info.label(), "INFO");
        assert_eq!(Level::Warning.label(), "WARNING");
        assert_eq!(Level::Error.label(), "ERROR");
        assert_eq!(Level::Info.kind(), "info");
        assert_eq!(Level::Warning.kind(), "warning");
        assert_eq!(Level::Error.kind(), "error");
    }

    #[test]
    fn app_event_json_matches_autostart_schema() {
        let value = event_json(1_700_000_000, "download-error", Some("3"), "HTTP 409");
        assert_eq!(value.as_object().expect("object").len(), 6);
        assert_eq!(value["ts"], 1_700_000_000);
        assert_eq!(value["event"], "download-error");
        assert_eq!(value["id"], "3");
        assert!(value["attempt"].is_null());
        assert_eq!(value["pid"].as_u64(), Some(std::process::id() as u64));
        assert_eq!(value["message"], "HTTP 409");

        let anonymous = event_json(1_700_000_000, "connect-error", None, "timeout");
        assert!(anonymous["id"].is_null());
    }
}
