//! WebDAV Client — a clean desktop client built with cpui.
//!
//! The application is a faithful, Rust-native reimplementation of the
//! protocol features exposed by saguiitay/WebDAVClient: browsing collections
//! with PROPFIND, uploading/downloading files, and the common file-management
//! verbs (MKCOL / DELETE / COPY / MOVE).

// A GUI application must not create a console window at startup. Keep the
// console for `cargo test` so test harness output remains visible.
#![cfg_attr(not(test), windows_subsystem = "windows")]

mod app;
mod config;
mod diag;
mod mount;
mod task;
mod ui;
mod webdav;
mod worker;

use cpui::{Appearance, Bitmap, Options};

use crate::app::ClientApp;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    // One-shot maintenance commands: register/remove the logon task. They
    // report via a message box because the binary has no console.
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
        std::process::exit(mount::autostart::run());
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
            diag::show_error("WebDAV Client", &format!("挂载失败：{error}"));
            std::process::exit(1);
        }
        return;
    }

    if let Err(error) = run_gui() {
        diag::show_error("WebDAV Client", &format!("界面启动失败：{error}"));
        std::process::exit(1);
    }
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
    use super::{MountArgs, autostart_requested, mount_args};
    use crate::task;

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
