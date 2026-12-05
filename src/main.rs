//! WebDAV Client — a desktop WebDAV client built with Rust and cpui.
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
mod logging;
mod message_window;
mod mount;
mod task;
mod ui;
mod webdav;
mod worker;

use cpui::{Appearance, Bitmap, Options};

use crate::app::ClientApp;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    // A standalone cpui window used by headless/GUI-less paths to show a
    // message without a Win32 MessageBox. Highest priority: it is internal
    // and must never be mistaken for a GUI or mount invocation.
    if let Some((kind, title, message)) = notify_args(&args) {
        if let Err(error) = message_window::run(&title, &message, kind) {
            // The window itself failed; falling back to a native box would
            // defeat the point, so keep the diagnostic in the unified log.
            diag::log_info(&format!(
                "ERROR [消息窗口] 无法显示：{error}；标题={title}；内容={message}"
            ));
        }
        return;
    }
    // One-shot maintenance commands: register/remove the logon task. They
    // report via a cpui message window because the binary has no console.
    if args.iter().any(|arg| arg == "--install-task") {
        match task::install() {
            Ok(message) => diag::show_info("WebDAV Client", &message),
            Err(error) => diag::show_error("WebDAV Client", &error),
        }
        return;
    }
    if args.iter().any(|arg| arg == "--uninstall-task") {
        match task::uninstall() {
            Ok(message) => diag::show_info("WebDAV Client", &message),
            Err(error) => diag::show_error("WebDAV Client", &error),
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
                Some(id) => format!("找不到 id 为 {id} 的服务，请检查配置。"),
                None => "没有已保存的连接，请先在图形界面中保存一个连接。".into(),
            };
            diag::show_error("WebDAV Client", &message);
            std::process::exit(1);
        };
        let profile = profile.clone();
        if let Err(error) = mount::run_mount(&profile_id, &profile, &request.drive) {
            let title = mount_error_title(&error);
            diag::show_error(title, &format!("挂载失败：{error}"));
            std::process::exit(1);
        }
        return;
    }

    if let Err(error) = run_gui() {
        diag::show_error("WebDAV Client", &format!("界面启动失败：{error}"));
        std::process::exit(1);
    }
}

/// A precise title for a mount failure. `run_mount` returns a string, but the
/// startup PROPFIND error is generated from `DavError::Http` and always carries
/// the HTTP status, so an auth rejection can be named instead of hiding behind
/// a generic "mount failed".
fn mount_error_title(error: &str) -> &'static str {
    if error.contains("HTTP 401") || error.contains("HTTP 403") {
        "用户名或密码错误"
    } else if error.contains("网络连接失败") || error.contains("连接服务器失败") {
        "服务器不可达"
    } else {
        "挂载失败"
    }
}

/// Parse `--notify <kind> <title> <message>` for the standalone message window.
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
    let (light, dark) = ui::theme::themes();

    let mut options = Options::new("WebDAV Client")
        .size(1040, 680)
        .min_size(760, 480)
        .appearance(Appearance::System)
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
    use super::{MountArgs, autostart_requested, mount_args, mount_error_title, notify_args};
    use crate::{message_window::MessageKind, task};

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
        assert_eq!(task::TASK_NAME, "WebDAV Client AutoMount");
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
        assert_eq!(
            mount_error_title("连接服务器失败：PROPFIND 失败：HTTP 401 Unauthorized"),
            "用户名或密码错误"
        );
        assert_eq!(
            mount_error_title("连接服务器失败：PROPFIND 失败：HTTP 403 Forbidden"),
            "用户名或密码错误"
        );
        assert_eq!(
            mount_error_title("连接服务器失败：网络连接失败：connection refused"),
            "服务器不可达"
        );
        assert_eq!(mount_error_title("WinFsp 初始化失败：xyz"), "挂载失败");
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
