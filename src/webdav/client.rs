//! Blocking WebDAV client. All network work runs on a background thread; the
//! UI only submits jobs and receives typed results.

use std::io::{Read, Write};
use std::path::Path;
use std::time::Duration;

use cpui::t;
use reqwest::blocking::{Client, RequestBuilder, Response};
use reqwest::{Method, Url};

use super::error::DavError;
use super::model::{AuthKind, ConnectionProfile, DavItem};
use super::path::{decode_href, encode_path, normalize};
use super::xml::{PROPFIND_BODY, parse_multistatus};

fn method(name: &[u8]) -> Result<Method, DavError> {
    Method::from_bytes(name).map_err(|_| DavError::Protocol(t!("dav-invalid-method").to_string()))
}

/// A connected WebDAV collection. `Clone` is cheap enough (Arc inside reqwest)
/// to share one handle between the UI and background jobs.
#[derive(Clone)]
pub struct DavClient {
    base: Url,
    http: Client,
    profile: ConnectionProfile,
}

impl DavClient {
    /// Build a client for `profile`. Does not perform I/O.
    pub fn connect(profile: &ConnectionProfile) -> Result<Self, DavError> {
        Self::with_timeouts(profile, Duration::from_secs(120), Duration::from_secs(10))
    }

    /// Short-lived reachability check for the headless autostart supervisor.
    /// `connect` allows 120s for large transfers; waiting two minutes on a
    /// dead server would make the boot-time probe useless.
    pub fn probe(profile: &ConnectionProfile, timeout: Duration) -> Result<(), DavError> {
        let client = Self::with_timeouts(profile, timeout, timeout.min(Duration::from_secs(3)))?;
        client.list("/", 1).map(|_| ())
    }

    fn with_timeouts(
        profile: &ConnectionProfile,
        timeout: Duration,
        connect_timeout: Duration,
    ) -> Result<Self, DavError> {
        let mut base = Url::parse(profile.url.trim())?;
        if base.scheme() != "http" && base.scheme() != "https" {
            return Err(DavError::InvalidUrl(t!("dav-url-scheme").to_string()));
        }
        if !base.path().ends_with('/') {
            let mut path = base.path().to_owned();
            path.push('/');
            base.set_path(&path);
        }
        base.set_query(None);
        base.set_fragment(None);

        let builder = Client::builder()
            .timeout(timeout)
            .connect_timeout(connect_timeout)
            .redirect(reqwest::redirect::Policy::limited(5));

        Ok(Self {
            base,
            http: builder.build()?,
            profile: profile.clone(),
        })
    }

    /// The normalized collection URL shown in the UI.
    #[allow(dead_code)]
    pub fn endpoint(&self) -> &str {
        self.base.as_str()
    }

    /// List immediate children of `path`. Depth 1 matches the .NET client's default.
    pub fn list(&self, path: &str, depth: u8) -> Result<Vec<DavItem>, DavError> {
        let url = self.url(path)?;
        let request = self
            .auth(self.http.request(method(b"PROPFIND")?, url))
            .header("Depth", depth.to_string())
            .header("Content-Type", "application/xml; charset=utf-8")
            .body(PROPFIND_BODY);
        let response = request.send()?;
        check_status(&response, "PROPFIND")?;

        let body = response.text()?;
        let mut items = parse_multistatus(&body)?;
        let current = normalize(path);
        for item in &mut items {
            item.path = self.relative_path(&item.path);
            if item.name == "/" {
                item.name = "/".into();
            }
        }
        // The first response is the collection itself; the browser shows children only.
        items.retain(|item| normalize(&item.path) != current);
        // Fold each name to lowercase once instead of on every comparison.
        // `sort_by_cached_key` keeps the sort stable and the key order —
        // directories first, then case-insensitive name — identical.
        items.sort_by_cached_key(|item| {
            (
                if item.is_dir { 0u8 } else { 1u8 },
                item.name.to_lowercase(),
            )
        });
        Ok(items)
    }

    /// Download a remote file, reporting `(done, total)` bytes.
    pub fn download<F>(&self, remote: &str, local: &Path, mut progress: F) -> Result<(), DavError>
    where
        F: FnMut(u64, u64),
    {
        let url = self.url(remote)?;
        let response = self.auth(self.http.get(url)).send()?;
        check_status(&response, "GET")?;

        let total = response.content_length().unwrap_or(0);
        let mut file = std::fs::File::create(local)?;
        let mut reader = response;
        let mut buffer = [0u8; 64 * 1024];
        let mut done = 0u64;
        loop {
            let read = reader.read(&mut buffer)?;
            if read == 0 {
                break;
            }
            file.write_all(&buffer[..read])?;
            done += read as u64;
            progress(done, total);
        }
        file.flush()?;
        Ok(())
    }

    /// Download a byte range into an arbitrary writer. Used by filesystem
    /// backends that must serve `read(offset, len)` without a temp file.
    #[cfg_attr(not(feature = "winfsp"), allow(dead_code))]
    pub fn download_range_to<W>(
        &self,
        remote: &str,
        offset: u64,
        len: u64,
        writer: &mut W,
    ) -> Result<usize, DavError>
    where
        W: Write,
    {
        if len == 0 {
            return Ok(0);
        }
        let url = self.url(remote)?;
        let end = offset.saturating_add(len).saturating_sub(1);
        let response = self
            .auth(
                self.http
                    .get(url)
                    .header("Range", format!("bytes={offset}-{end}")),
            )
            .send()?;
        let status = response.status().as_u16();
        if status != 206 && !response.status().is_success() {
            check_status(&response, "GET range")?;
        }
        let mut reader = response;
        let mut buffer = [0u8; 64 * 1024];
        let mut written = 0usize;
        let mut skip = if status == 200 {
            offset as usize
        } else {
            0usize
        };
        while written < len as usize {
            let read = reader.read(&mut buffer)?;
            if read == 0 {
                break;
            }
            let start = skip.min(read);
            skip -= start;
            let take = (read - start).min(len as usize - written);
            writer.write_all(&buffer[start..start + take])?;
            written += take;
        }
        Ok(written)
    }

    /// Upload a local file with `PUT`. Files above 32 MiB are streamed to keep
    /// memory use bounded; smaller files report byte-accurate progress.
    pub fn upload<F>(&self, remote: &str, local: &Path, mut progress: F) -> Result<(), DavError>
    where
        F: FnMut(u64, u64),
    {
        let metadata = std::fs::metadata(local)?;
        let total = metadata.len();
        let url = self.url(remote)?;
        let content_type = guess_content_type(local);

        let response = if total <= 32 * 1024 * 1024 {
            let data = std::fs::read(local)?;
            progress(0, total);
            self.auth(self.http.put(url))
                .header("Content-Type", content_type)
                .body(data)
                .send()?
        } else {
            let file = std::fs::File::open(local)?;
            progress(0, total);
            self.auth(self.http.put(url))
                .header("Content-Type", content_type)
                .body(file)
                .send()?
        };
        check_status(&response, "PUT")?;
        progress(total, total);
        Ok(())
    }

    /// `MKCOL`. The remote path is normalized and a trailing slash is added.
    pub fn mkdir(&self, path: &str) -> Result<(), DavError> {
        let normalized = normalize(path);
        let url = self.url(&format!("{normalized}/"))?;
        let response = self
            .auth(self.http.request(method(b"MKCOL")?, url))
            .send()?;
        check_status(&response, "MKCOL")
    }

    /// `DELETE` a file or an entire collection.
    pub fn delete(&self, path: &str) -> Result<(), DavError> {
        let url = self.url(path)?;
        let response = self
            .auth(self.http.request(method(b"DELETE")?, url))
            .send()?;
        check_status(&response, "DELETE")
    }

    /// `COPY` with an absolute `Destination` header, like the .NET client.
    #[allow(dead_code)]
    pub fn copy(&self, from: &str, to: &str, overwrite: bool) -> Result<(), DavError> {
        let url = self.url(from)?;
        let destination = self.absolute_url(to)?;
        let response = self
            .auth(self.http.request(method(b"COPY")?, url))
            .header("Destination", destination.as_str())
            .header("Overwrite", if overwrite { "T" } else { "F" })
            .send()?;
        check_status(&response, "COPY")
    }

    /// `MOVE` with an absolute `Destination` header.
    pub fn move_to(&self, from: &str, to: &str, overwrite: bool) -> Result<(), DavError> {
        let url = self.url(from)?;
        let destination = self.absolute_url(to)?;
        let response = self
            .auth(self.http.request(method(b"MOVE")?, url))
            .header("Destination", destination.as_str())
            .header("Overwrite", if overwrite { "T" } else { "F" })
            .send()?;
        check_status(&response, "MOVE")
    }

    /// DAV capability tokens advertised by the server (`OPTIONS`).
    #[allow(dead_code)]
    pub fn capabilities(&self) -> Result<Vec<String>, DavError> {
        let response = self
            .auth(self.http.request(Method::OPTIONS, self.base.clone()))
            .send()?;
        check_status(&response, "OPTIONS")?;
        let header = response
            .headers()
            .get("DAV")
            .and_then(|value| value.to_str().ok())
            .unwrap_or("");
        Ok(header
            .split(',')
            .map(|token| {
                token
                    .trim()
                    .trim_matches(|c| c == '<' || c == '>')
                    .to_owned()
            })
            .filter(|token| !token.is_empty())
            .collect())
    }

    // -- internals ---------------------------------------------------------

    fn auth(&self, request: RequestBuilder) -> RequestBuilder {
        match self.profile.auth {
            AuthKind::Anonymous => request,
            AuthKind::Basic => {
                request.basic_auth(&self.profile.username, Some(&self.profile.password))
            }
            AuthKind::Bearer => request.bearer_auth(&self.profile.token),
        }
    }

    fn url(&self, path: &str) -> Result<Url, DavError> {
        let path = normalize(path);
        let relative = encode_path(&path);
        let relative = relative.trim_start_matches('/');
        let mut url = self.base.clone();
        let mut full = self.base.path().to_owned();
        full.push_str(relative);
        url.set_path(&full);
        Ok(url)
    }

    fn absolute_url(&self, path: &str) -> Result<Url, DavError> {
        self.url(path)
    }

    /// Convert an href from a PROPFIND response into a collection-relative path.
    fn relative_path(&self, href: &str) -> String {
        let path = match Url::parse(href) {
            Ok(url) => url.path().to_owned(),
            Err(_) => href.to_owned(),
        };
        let decoded = decode_href(&path);
        let base_path = self.base.path();
        if let Some(rest) = decoded.strip_prefix(base_path) {
            if rest.is_empty() {
                "/".to_owned()
            } else {
                normalize(&format!("/{rest}"))
            }
        } else {
            normalize(&decoded)
        }
    }
}

fn check_status(response: &Response, method: &'static str) -> Result<(), DavError> {
    let status = response.status();
    if status.is_success() || status.as_u16() == 207 {
        return Ok(());
    }
    let reason = status.canonical_reason().unwrap_or("Unknown").to_owned();
    Err(DavError::Http {
        status: status.as_u16(),
        method,
        detail: reason,
    })
}

fn guess_content_type(path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or("")
        .to_ascii_lowercase()
        .as_str()
    {
        "txt" | "md" | "log" | "csv" => "text/plain; charset=utf-8",
        "html" | "htm" => "text/html; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "js" => "application/javascript",
        "json" => "application/json",
        "xml" => "application/xml",
        "pdf" => "application/pdf",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "svg" => "image/svg+xml",
        "zip" => "application/zip",
        "gz" => "application/gzip",
        "mp4" => "video/mp4",
        _ => "application/octet-stream",
    }
}
