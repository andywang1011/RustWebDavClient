//! WebDAV Client — a clean desktop client built with cpui.
//!
//! The application is a faithful, Rust-native reimplementation of the
//! protocol features exposed by saguiitay/WebDAVClient: browsing collections
//! with PROPFIND, uploading/downloading files, and the common file-management
//! verbs (MKCOL / DELETE / COPY / MOVE).

mod app;
mod config;
mod ui;
mod webdav;
mod worker;

use cpui::{Appearance, Options};

use crate::app::ClientApp;

fn main() -> Result<(), cpui::Error> {
    let config = config::load();
    let (light, dark) = ui::theme::themes();

    let options = Options::new("WebDAV Client")
        .size(1040, 680)
        .min_size(760, 480)
        .appearance(Appearance::System)
        .themes(light, dark);

    cpui::run(options, ClientApp::new(config))
}
