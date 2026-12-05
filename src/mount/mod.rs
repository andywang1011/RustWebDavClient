//! Optional network-drive backends. The WinFsp implementation is feature-gated
//! because it needs a kernel driver, a native SDK and GPL-3.0 licensed crates.

#[cfg(feature = "winfsp")]
pub(crate) mod writeback;

#[cfg(feature = "winfsp")]
pub mod winfsp;

use crate::webdav::ConnectionProfile;

/// Mount `profile` as a drive letter and block until the process exits.
#[cfg(feature = "winfsp")]
pub fn mount(profile: &ConnectionProfile, drive: &str) -> Result<(), String> {
    winfsp::mount(profile, drive)
}

#[cfg(not(feature = "winfsp"))]
pub fn mount(_profile: &ConnectionProfile, _drive: &str) -> Result<(), String> {
    Err("此构建未启用 WinFsp 后端。请使用 `cargo run --release --features winfsp -- --mount X:` 重新构建。".into())
}
