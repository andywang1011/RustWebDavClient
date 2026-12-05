//! WebDAV Client — a clean desktop client built with cpui.
//!
//! The application is a faithful, Rust-native reimplementation of the
//! protocol features exposed by saguiitay/WebDAVClient: browsing collections
//! with PROPFIND, uploading/downloading files, and the common file-management
//! verbs (MKCOL / DELETE / COPY / MOVE).

mod app;
mod config;
mod mount;
mod ui;
mod webdav;
mod worker;

use cpui::{Appearance, Options};

use crate::app::ClientApp;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Some(drive) = mount_arg(&args) {
        let config = config::load();
        let Some(profile) = config.current() else {
            eprintln!("没有已保存的连接，请先在图形界面中保存一个连接。");
            std::process::exit(1);
        };
        if let Err(error) = mount::mount(profile, &drive) {
            eprintln!("挂载失败：{error}");
            std::process::exit(1);
        }
        return;
    }

    if let Err(error) = run_gui() {
        eprintln!("界面启动失败：{error}");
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

    let options = Options::new("WebDAV Client")
        .size(1040, 680)
        .min_size(760, 480)
        .appearance(Appearance::System)
        .themes(light, dark);

    cpui::run(options, ClientApp::new(config))
}
