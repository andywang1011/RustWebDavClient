//! RustWebDavClient — a desktop WebDAV client built with Rust and cpui.
//!
//! It browses collections with PROPFIND, transfers files with streaming
//! GET/PUT, and exposes the common WebDAV verbs (MKCOL / DELETE / COPY / MOVE).
//! WebDAV services can be mounted as Windows network drives through WinFsp.

// A GUI application must not create a console window at startup. Keep the
// console for `cargo test` so test harness output remains visible.
#![cfg_attr(not(test), windows_subsystem = "windows")]

mod app;
mod config;
mod crypto;
mod diag;
mod gui_instance;
mod gui_notice;
mod i18n;
mod logging;
mod message_window;
mod mount;
mod task;
mod ui;
mod update;
mod webdav;
mod worker;

use cpui::{Bitmap, Options, t};

use crate::app::ClientApp;
use crate::diag::Level;
use crate::webdav::{ErrorCategory, mount_failure_text};

fn main() {
    // Every user-facing string comes from the Fluent catalog. Install it
    // before any code path (including `--notify`) renders a message.
    i18n::install();
    let args: Vec<String> = std::env::args().skip(1).collect();
    // Internal channel for headless/GUI-less paths: a detached child posts a
    // Windows notification. Highest priority: it is internal and must never be
    // mistaken for a GUI or mount invocation.
    if let Some((_kind, title, message)) = notify_args(&args) {
        match diag::show_system_notification(&title, &message) {
            Ok(()) => diag::log_info(&format!("NOTIFY toast [{title}]")),
            Err(error) => diag::log_info(&format!(
                "NOTIFY failed: {error}; title=[{title}] message=[{message}]"
            )),
        }
        return;
    }
    // One-shot maintenance commands: register/remove the logon task. They
    // report via a Windows notification because the binary has no console.
    if args.iter().any(|arg| arg == "--install-task") {
        match task::install() {
            Ok(message) => diag::show_info("RustWebDavClient", &message),
            Err(error) => diag::show_error("RustWebDavClient", &error),
        }
        return;
    }
    if args.iter().any(|arg| arg == "--uninstall-task") {
        match task::uninstall() {
            Ok(message) => diag::show_info("RustWebDavClient", &message),
            Err(error) => diag::show_error("RustWebDavClient", &error),
        }
        return;
    }
    // Headless mode takes precedence over the GUI: a scheduled task may
    // inherit extra arguments, and there is no GUI to report a conflict.
    if autostart_requested(&args) {
        // The supervisor owns this process for the rest of the session; it
        // only returns when a second instance was already running.
        mount::autostart::run();
        return;
    }
    if let Some(request) = mount_args(&args) {
        let config = config::load();
        // `--profile` selects a specific service; otherwise keep the legacy
        // behaviour of mounting the last selected connection.
        let resolved = match request.profile_id.as_deref() {
            Some(id) => config
                .find_by_id(id)
                .map(|profile| (id.to_owned(), profile)),
            None => config
                .current()
                .map(|profile| (profile.id.clone(), profile)),
        };
        let Some((profile_id, profile)) = resolved else {
            let message = match request.profile_id.as_deref() {
                Some(id) => t!("cli-profile-not-found", id = id).to_string(),
                None => t!("cli-no-profile").to_string(),
            };
            diag::show_error("RustWebDavClient", &message);
            std::process::exit(1);
        };
        let profile = profile.clone();
        if !mount::winfsp_install::is_installed() {
            diag::show_error(
                &t!("dlg-winfsp-title").to_string(),
                &t!("cli-winfsp-missing").to_string(),
            );
            std::process::exit(1);
        }
        let name = profile.display_name();
        let Some(_mount_guard) = mount::mount_instance::Guard::acquire(&profile_id) else {
            let (title, body) = mount_failure_text(
                ErrorCategory::Other,
                &name,
                &t!("cli-mount-already-running").to_string(),
            );
            diag::show_error(&title, &body);
            std::process::exit(1);
        };
        if let Err(failure) = mount::run_mount(&profile_id, &profile, &request.drive) {
            let (title, body) = mount_failure_text(failure.category, &name, &failure.message);
            // A running GUI already shows this failure as a toast from the
            // status file the child just wrote. Only unauthenticated failures
            // need a separate channel, so the shared router can skip them.
            diag::report(Level::Error, &title, &body, true, true, true);
            std::process::exit(1);
        }
        return;
    }

    // Only one GUI may run at a time. The named-mutex check is atomic, so two
    // simultaneous launches cannot both pass. A duplicate exits quietly: the
    // existing window is the user's focus and a dialog here would be noise.
    let Some(_gui_guard) = gui_instance::Guard::acquire() else {
        diag::log_info(&t!("log-gui-already-running").to_string());
        return;
    };
    if let Err(error) = run_gui() {
        // The GUI never came up, so there is no window to render a queued
        // toast. Release the guard and force a system notification; this is
        // the one error that must bypass the shared routing decision.
        drop(_gui_guard);
        diag::report(
            Level::Error,
            "RustWebDavClient",
            &t!("cli-gui-start-failed", error = &error.to_string()).to_string(),
            true,
            true,
            false,
        );
        std::process::exit(1);
    }
}

/// Parse `--notify <kind> <title> <message>` for the notification child.
/// `kind` is one of `info` / `error` / `warning`. Missing arguments are ignored
/// so a partial invocation falls through to the normal GUI.
fn notify_args(args: &[String]) -> Option<(message_window::MessageKind, String, String)> {
    let index = args.iter().position(|arg| arg == "--notify")?;
    let kind =
        message_window::MessageKind::parse(args.get(index + 1).map(String::as_str).unwrap_or(""));
    let title = args.get(index + 2)?.clone();
    let message = args.get(index + 3)?.clone();
    Some((kind, title, message))
}

/// True when the scheduled-task entry point was requested.
fn autostart_requested(args: &[String]) -> bool {
    args.iter().any(|arg| arg == "--autostart")
}

#[derive(Debug, PartialEq, Eq)]
struct MountArgs {
    drive: String,
    profile_id: Option<String>,
}

/// Parse `--mount <drive> [--profile <id>]`. A bare `--mount` (no drive, or a
/// flag mistaken for a drive) is ignored so the GUI still starts.
fn mount_args(args: &[String]) -> Option<MountArgs> {
    let index = args.iter().position(|arg| arg == "--mount")?;
    let drive = args.get(index + 1)?;
    if drive.starts_with("--") {
        return None;
    }
    let profile_id = args
        .iter()
        .position(|arg| arg == "--profile")
        .and_then(|index| args.get(index + 1))
        .filter(|value| !value.starts_with("--"))
        .cloned();
    Some(MountArgs {
        drive: drive.clone(),
        profile_id,
    })
}

fn run_gui() -> Result<(), cpui::Error> {
    let config = config::load();
    // A service deleted while the GUI was not running cannot clean up after
    // itself; drop any cache directory whose id is no longer configured.
    crate::mount::sweep_service_caches(&config.profiles);
    let (light, dark) = ui::theme::themes();
    // A side picked from the menu bar wins over the system setting; without
    // one the window keeps following Windows.
    let appearance = config.theme.appearance();

    let mut options = Options::new("RustWebDavClient")
        .size(1040, 680)
        .min_size(760, 480)
        .appearance(appearance)
        .themes(light, dark);
    // The PNG is the 48x48 layer of assets/app.ico; a bad asset must not
    // prevent the GUI from starting.
    if let Ok(icon) = Bitmap::from_png(include_bytes!("../assets/app.png")) {
        options = options.icon(icon);
    }

    cpui::run(options, ClientApp::new(config))
}

#[cfg(test)]
mod tests {
    use super::{MountArgs, autostart_requested, mount_args, mount_failure_text, notify_args};
    use crate::{message_window::MessageKind, task, webdav::ErrorCategory};

    #[test]
    fn app_icon_decodes() {
        let icon = cpui::Bitmap::from_png(include_bytes!("../assets/app.png"))
            .expect("assets/app.png should be a valid PNG");
        assert_eq!(icon.size(), (48, 48));
    }

    #[test]
    fn tray_icon_decodes() {
        // Reserved for the system-tray integration in the UI refactor.
        let icon = cpui::Bitmap::from_png(include_bytes!("../assets/tray.png"))
            .expect("assets/tray.png should be a valid PNG");
        assert_eq!(icon.size(), (32, 32));
    }

    #[test]
    fn exe_icon_has_multi_size_layers() {
        // assets/app.ico is embedded into the exe by build.rs; verify it is a
        // well-formed multi-image ICO with the sizes Explorer expects.
        let ico = include_bytes!("../assets/app.ico");
        assert_eq!(&ico[..2], &[0, 0]);
        assert_eq!(u16::from_le_bytes([ico[2], ico[3]]), 1); // type: icon
        let count = u16::from_le_bytes([ico[4], ico[5]]);
        assert_eq!(count, 6);
    }

    fn args(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| value.to_string()).collect()
    }

    #[test]
    fn task_name_is_stable() {
        // The name is the identity of the scheduled task across versions;
        // changing it would leave an orphaned old task behind.
        assert_eq!(task::TASK_NAME, "RustWebDavClient AutoMount");
    }

    #[test]
    fn autostart_flag_is_detected_and_takes_precedence() {
        assert!(autostart_requested(&args(&["--autostart"])));
        assert!(autostart_requested(&args(&[
            "--mount",
            "X:",
            "--autostart"
        ])));
        assert!(!autostart_requested(&args(&["--mount", "X:"])));
        assert!(!autostart_requested(&args(&[])));
    }

    #[test]
    fn mount_error_title_names_auth_and_network_failures() {
        crate::i18n::install();
        let title = |category| mount_failure_text(category, "X", "e").0;
        assert_eq!(title(ErrorCategory::Authentication), "用户名或密码错误");
        assert_eq!(title(ErrorCategory::Network), "服务器不可达");
        assert_eq!(title(ErrorCategory::Other), "挂载失败");
    }

    #[test]
    fn mount_failure_text_pairs_category_title_with_named_body() {
        crate::i18n::install();
        let (title, body) =
            mount_failure_text(ErrorCategory::Authentication, "DSM", "服务器返回 401");
        assert_eq!(title, "用户名或密码错误");
        assert_eq!(body, "无法挂载 DSM：服务器返回 401");
    }

    #[test]
    fn notify_args_parses_kind_title_and_message() {
        let parsed = notify_args(&args(&[
            "--notify",
            "error",
            "挂载失败",
            "HTTP 401 Unauthorized",
        ]));
        assert_eq!(
            parsed,
            Some((
                MessageKind::Error,
                "挂载失败".into(),
                "HTTP 401 Unauthorized".into()
            ))
        );
        assert!(notify_args(&args(&["--notify", "info"])).is_none());
    }

    #[test]
    fn mount_args_drive_only_is_legacy_mode() {
        assert_eq!(
            mount_args(&args(&["--mount", "X:"])),
            Some(MountArgs {
                drive: "X:".into(),
                profile_id: None,
            })
        );
    }

    #[test]
    fn mount_args_with_profile_selects_service() {
        assert_eq!(
            mount_args(&args(&["--mount", "X:", "--profile", "svc_a1b2c3"])),
            Some(MountArgs {
                drive: "X:".into(),
                profile_id: Some("svc_a1b2c3".into()),
            })
        );
        // `--profile` order is irrelevant.
        assert_eq!(
            mount_args(&args(&["--profile", "svc_a1b2c3", "--mount", "Z:"]))
                .unwrap()
                .profile_id,
            Some("svc_a1b2c3".into())
        );
    }

    #[test]
    fn mount_args_ignores_missing_or_flag_values() {
        assert!(mount_args(&args(&[])).is_none());
        assert!(mount_args(&args(&["--mount"])).is_none());
        assert!(mount_args(&args(&["--mount", "--profile", "svc_1"])).is_none());
        assert_eq!(
            mount_args(&args(&["--mount", "X:", "--profile"]))
                .unwrap()
                .profile_id,
            None
        );
    }
}
