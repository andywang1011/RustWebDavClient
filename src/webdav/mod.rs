//! WebDAV protocol engine.
//!
//! Mirrors the observable behaviour of the .NET `DavClient`:
//! `PROPFIND` listing, `GET`/`PUT` transfers, `MKCOL`, `DELETE`, `COPY`
//! and `MOVE`, with Basic / Bearer / anonymous authentication.

mod client;
mod error;
mod model;
mod path;
mod xml;

pub use client::DavClient;
pub use model::{AuthKind, ConnectionProfile, DavItem};
pub use path::{join, parent};

// Used by the optional WinFsp backend only.
#[cfg(feature = "winfsp")]
pub use error::DavError;
#[cfg(feature = "winfsp")]
pub use path::{file_name, normalize};
