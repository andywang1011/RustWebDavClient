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
mod ui;
mod webdav;
mod worker;

use cpui::{Appearance, Bitmap, Options};

use crate::app::ClientApp;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Some(drive) = mount_arg(&args) {
        let config = config::load();
        let Some(profile) = config.current() else {
            diag::show_error(
                "WebDAV Client",
                "没有已保存的连接，请先在图形界面中保存一个连接。",
            );
            std::process::exit(1);
        };
        if let Err(error) = mount::mount(profile, &drive) {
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

fn mount_arg(args: &[String]) -> Option<String> {
    args.iter()
        .position(|arg| arg == "--mount")
        .and_then(|index| args.get(index + 1))
        .cloned()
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
    #[test]
    fn app_icon_decodes() {
        let icon = cpui::Bitmap::from_png(include_bytes!("../assets/app.png"))
            .expect("assets/app.png should be a valid PNG");
        assert_eq!(icon.size(), (48, 48));
    }
}
