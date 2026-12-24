//! WebDAV protocol engine.
//!
//! Mirrors the observable behaviour of the .NET `DavClient`:
//! `PROPFIND` listing, `GET`/`PUT` transfers, `MKCOL`, `DELETE`, `COPY`
//! and `MOVE`, with Basic / Bearer / anonymous authentication.

mod client;
mod error;
mod http_date;
mod model;
mod path;
mod tree;
mod upload_tree;
mod xml;

pub use client::DavClient;
pub use error::{DavError, ErrorCategory, mount_failure_text};
pub use model::{AuthKind, CacheMode, ConnectionProfile, DavItem, WebDavVendor};
pub use path::{join, parent};
pub use tree::{TreeError, download_tree};
pub use upload_tree::{TreeProgressCallback, upload_tree};

pub(crate) use http_date::format_chinese_datetime;
pub(crate) use tree::safe_segment;

pub use path::{file_name, normalize};

#[cfg(feature = "winfsp")]
pub(crate) use http_date::parse_filetime;
