//! Update notification support.
//!
//! This module only checks whether a newer GitHub release exists. It never
//! downloads, installs, or replaces the running executable: users upgrade by
//! following the releases link in the About dialog.
//!
//! The modules mirror the existing `mount` layout: `version` parses local and
//! remote version strings, `release` models the GitHub response, `check`
//! performs the lightweight HTTP request, and `status` describes the check
//! outcome for the About dialog.

pub mod check;
pub mod release;
pub mod status;
pub mod version;

pub use release::ReleaseInfo;
pub use status::UpdateStatus;
