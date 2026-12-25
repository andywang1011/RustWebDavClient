//! Blocking WebDAV client. All network work runs on a background thread; the
//! UI only submits jobs and receives typed results.

use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, UNIX_EPOCH};

use cpui::t;
use reqwest::blocking::{Body, Client, RequestBuilder, Response};
use reqwest::{Method, Url};
use sha2::{Digest, Sha256};

use super::error::DavError;
use super::model::{AuthKind, ConnectionProfile, DavItem, WebDavVendor};
use super::path::{decode_href, encode_path, normalize};
use super::xml::{PROPFIND_BODY, parse_multistatus};

/// Chunk size for vendor-specific resumable uploads (10 MiB), matching
/// rclone's Nextcloud default and ownCloud Infinite Scale's fixed tus size.
const CHUNK_SIZE: u64 = 10 * 1024 * 1024;

/// Minimum gap between two streaming PUT progress reports.
const UPLOAD_PROGRESS_INTERVAL: Duration = Duration::from_millis(80);

/// Shared, thread-safe upload progress callback.
pub type ProgressCallback = Arc<dyn Fn(u64, u64) + Send + Sync>;

/// Streams a file to reqwest while reporting the bytes handed to the socket.
/// Reqwest reads this reader on its own thread, so the callback must be
/// `Send + Sync + 'static`; reports are throttled to avoid flooding the UI.
struct ProgressReader<R> {
    inner: R,
    done: u64,
    total: u64,
    last_report: Instant,
    progress: ProgressCallback,
    cancel: Option<Arc<AtomicBool>>,
}

impl<R: Read> Read for ProgressReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self
            .cancel
            .as_ref()
            .is_some_and(|flag| flag.load(Ordering::Relaxed))
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Interrupted,
                "upload cancelled",
            ));
        }
        let read = self.inner.read(buf)?;
        if read > 0 {
            self.done += read as u64;
            let now = Instant::now();
            if now.duration_since(self.last_report) >= UPLOAD_PROGRESS_INTERVAL {
                self.last_report = now;
                (self.progress)(self.done, self.total);
            }
        }
        Ok(read)
    }
}

fn method(name: &[u8]) -> Result<Method, DavError> {
    Method::from_bytes(name).map_err(|_| DavError::Protocol(t!("dav-invalid-method").to_string()))
}

/// Sibling temporary file used while a download is in flight.
fn part_path(local: &Path) -> PathBuf {
    let mut name = local
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "download".into());
    name.push_str(".part");
    local.with_file_name(name)
}

fn write_download_body<F>(
    mut reader: Response,
    part: &Path,
    cancel: &AtomicBool,
    total: u64,
    progress: &mut F,
) -> Result<(), DavError>
where
    F: FnMut(u64, u64),
{
    let mut file = std::fs::File::create(part)?;
    let mut buffer = [0u8; 64 * 1024];
    let mut done = 0u64;
    loop {
        if cancel.load(Ordering::Relaxed) {
            return Err(DavError::Cancelled);
        }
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

        let mut builder = Client::builder()
            .timeout(timeout)
            .connect_timeout(connect_timeout)
            .redirect(reqwest::redirect::Policy::limited(5));
        // The profile switch is exposed in the connection form; forward it to
        // reqwest so self-signed or otherwise invalid certificates are accepted
        // only when the user explicitly opted in.
        if profile.accept_invalid_certs {
            builder = builder.danger_accept_invalid_certs(true);
        }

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
    pub fn download<F>(&self, remote: &str, local: &Path, progress: F) -> Result<(), DavError>
    where
        F: FnMut(u64, u64),
    {
        static NEVER_CANCEL: AtomicBool = AtomicBool::new(false);
        self.download_cancellable(remote, local, &NEVER_CANCEL, progress)
    }

    /// Cancellable download that writes through a `.part` sibling and renames
    /// it into place on success, so a cancelled transfer never leaves a
    /// truncated file that could be mistaken for a completed one.
    pub fn download_cancellable<F>(
        &self,
        remote: &str,
        local: &Path,
        cancel: &AtomicBool,
        mut progress: F,
    ) -> Result<(), DavError>
    where
        F: FnMut(u64, u64),
    {
        if cancel.load(Ordering::Relaxed) {
            return Err(DavError::Cancelled);
        }
        let url = self.url(remote)?;
        let response = self.auth(self.http.get(url)).send()?;
        check_status(&response, "GET")?;

        let total = response.content_length().unwrap_or(0);
        let part = part_path(local);
        let result = write_download_body(response, &part, cancel, total, &mut progress);
        match result {
            Ok(()) => {
                std::fs::rename(&part, local)?;
                Ok(())
            }
            Err(err) => {
                let _ = std::fs::remove_file(&part);
                Err(err)
            }
        }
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

    /// Upload a local file. Files above 10 MiB use the vendor's chunked
    /// protocol when the server type supports one; everything else uses a
    /// single `PUT` streamed from disk with progress reporting.
    pub fn upload(
        &self,
        remote: &str,
        local: &Path,
        progress: ProgressCallback,
    ) -> Result<(), DavError> {
        self.upload_inner(remote, local, None, progress)
    }

    /// Upload a single file with a cancellation flag shared with the UI thread.
    /// Reqwest reads the streaming body on its own thread, so the reader holds
    /// an `Arc<AtomicBool>` and reports cancellation as `DavError::Cancelled`.
    pub fn upload_cancellable(
        &self,
        remote: &str,
        local: &Path,
        cancel: Arc<AtomicBool>,
        progress: ProgressCallback,
    ) -> Result<(), DavError> {
        if cancel.load(Ordering::Relaxed) {
            return Err(DavError::Cancelled);
        }
        self.upload_inner(remote, local, Some(cancel), progress)
    }

    fn upload_inner(
        &self,
        remote: &str,
        local: &Path,
        cancel: Option<Arc<AtomicBool>>,
        progress: ProgressCallback,
    ) -> Result<(), DavError> {
        let metadata = std::fs::metadata(local)?;
        let total = metadata.len();
        if total > CHUNK_SIZE {
            match self.profile.vendor {
                WebDavVendor::Nextcloud => {
                    if let Some(root) = self.nextcloud_chunks_root() {
                        return self.upload_nextcloud(
                            remote,
                            local,
                            &root,
                            cancel.as_deref(),
                            &mut |done, total| progress(done, total),
                        );
                    }
                }
                WebDavVendor::Infinitescale => {
                    return self.upload_tus(
                        remote,
                        local,
                        total,
                        cancel.as_deref(),
                        &mut |done, total| progress(done, total),
                    );
                }
                _ => {}
            }
        }
        let url = self.url(remote)?;
        let content_type = guess_content_type(local);

        let mut request = self
            .auth(self.http.put(url))
            .header("Content-Type", content_type);
        // OwnCloud-family servers (and Fastmail / rclone serve) restore the
        // original modification time when PUT carries X-OC-Mtime in Unix
        // seconds. Only send it for vendors known to honour the header.
        if let Some(mtime) = self.oc_mtime(&metadata) {
            request = request.header("X-OC-Mtime", mtime);
        }
        let file = std::fs::File::open(local)?;
        progress(0, total);
        let reader = ProgressReader {
            inner: file,
            done: 0,
            total,
            last_report: Instant::now(),
            progress: Arc::clone(&progress),
            cancel: cancel.clone(),
        };
        let response = request
            .body(Body::sized(reader, total))
            .send()
            .map_err(|error| {
                if cancel
                    .as_ref()
                    .is_some_and(|flag| flag.load(Ordering::Relaxed))
                {
                    DavError::Cancelled
                } else {
                    DavError::from(error)
                }
            })?;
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

    /// Create a collection if it does not exist yet. RFC 4918 returns 405 when
    /// the target collection already exists, which is the desired state here.
    pub fn ensure_collection(&self, path: &str) -> Result<(), DavError> {
        match self.mkdir(path) {
            Ok(()) => Ok(()),
            Err(DavError::Http { status: 405, .. }) => Ok(()),
            Err(err) => Err(err),
        }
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

    fn auth(&self, mut request: RequestBuilder) -> RequestBuilder {
        request = match self.profile.auth {
            AuthKind::Anonymous => request,
            AuthKind::Basic => {
                request.basic_auth(&self.profile.username, Some(&self.profile.password))
            }
            AuthKind::Bearer => request.bearer_auth(&self.profile.token),
        };
        // Custom headers come last so a gateway can override Authorization or
        // supply a Cookie. Invalid lines are ignored rather than failing I/O.
        for (name, value) in parse_custom_headers(&self.profile.headers) {
            request = request.header(name, value);
        }
        request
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

    /// Unix-second modification time for vendors that honour `X-OC-Mtime`.
    fn oc_mtime(&self, metadata: &std::fs::Metadata) -> Option<String> {
        if !self.profile.vendor.supports_oc_mtime() {
            return None;
        }
        let elapsed = metadata.modified().ok()?.duration_since(UNIX_EPOCH).ok()?;
        Some(elapsed.as_secs().to_string())
    }

    /// Derive `/dav/uploads/<user>/` from a Nextcloud `/dav/files/<user>`
    /// endpoint, mirroring rclone's `nextCloudURLRegex`. Other URL layouts
    /// return `None` so the caller falls back to plain `PUT`.
    fn nextcloud_chunks_root(&self) -> Option<Url> {
        const MARKER: &str = "/dav/files/";
        let path = self.base.path();
        let pos = path.find(MARKER)?;
        let prefix = &path[..pos];
        let user = path[pos + MARKER.len()..].split('/').next()?;
        if user.is_empty() {
            return None;
        }
        let mut url = self.base.clone();
        url.set_path(&format!("{prefix}/dav/uploads/{user}/"));
        url.set_query(None);
        url.set_fragment(None);
        Some(url)
    }

    /// URL of a remote path's parent collection, used as the tus creation target.
    fn parent_url(&self, remote: &str) -> Result<Url, DavError> {
        let normalized = normalize(remote);
        let parent = match normalized.rsplit_once('/') {
            Some((parent, _)) => format!("{parent}/"),
            None => "/".to_owned(),
        };
        self.url(&parent)
    }

    /// Nextcloud chunked upload: MKCOL a temporary directory, PUT numbered
    /// 10 MiB chunks, then MOVE `.file` to the final destination with
    /// `X-OC-Mtime`. The temporary directory is purged before and after.
    fn upload_nextcloud(
        &self,
        remote: &str,
        local: &Path,
        chunks_root: &Url,
        cancel: Option<&AtomicBool>,
        progress: &mut dyn FnMut(u64, u64),
    ) -> Result<(), DavError> {
        if cancel.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
            return Err(DavError::Cancelled);
        }
        let metadata = std::fs::metadata(local)?;
        let upload_dir = nextcloud_upload_dir(remote);
        let dir_url = chunks_root.join(&format!("{upload_dir}/"))?;

        let purge = self
            .auth(self.http.request(method(b"DELETE")?, dir_url.clone()))
            .send()?;
        if purge.status().as_u16() != 404 {
            check_status(&purge, "DELETE")?;
        }
        let mkcol = self
            .auth(self.http.request(method(b"MKCOL")?, dir_url.clone()))
            .send()?;
        check_status(&mkcol, "MKCOL")?;

        let result =
            self.upload_nextcloud_chunks(remote, local, chunks_root, &metadata, cancel, progress);

        // Best-effort cleanup; the result of the upload takes precedence.
        let _ = self
            .auth(self.http.request(method(b"DELETE")?, dir_url))
            .send();
        result
    }

    fn upload_nextcloud_chunks(
        &self,
        remote: &str,
        local: &Path,
        chunks_root: &Url,
        metadata: &std::fs::Metadata,
        cancel: Option<&AtomicBool>,
        progress: &mut dyn FnMut(u64, u64),
    ) -> Result<(), DavError> {
        let total = metadata.len();
        let upload_dir = nextcloud_upload_dir(remote);
        let mut file = std::fs::File::open(local)?;
        let mut offset = 0u64;
        progress(0, total);
        while offset < total {
            if cancel.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
                return Err(DavError::Cancelled);
            }
            let size = (total - offset).min(CHUNK_SIZE) as usize;
            let mut buf = vec![0u8; size];
            file.seek(SeekFrom::Start(offset))?;
            file.read_exact(&mut buf)?;
            let end = offset + size as u64 - 1;
            let chunk_url = chunks_root.join(&format!("{upload_dir}/{offset:015}-{end:015}"))?;
            let response = self
                .auth(self.http.put(chunk_url))
                .header("Content-Type", "application/x-www-form-urlencoded")
                .body(buf)
                .send()?;
            check_status(&response, "PUT")?;
            offset += size as u64;
            progress(offset, total);
        }

        let merge_url = chunks_root.join(&format!("{upload_dir}/.file"))?;
        let destination = self.url(remote)?;
        let mtime = self.oc_mtime(metadata);
        let mut sleep = Duration::from_secs(5);
        let mut was_locked = false;
        let mut attempts = 0u32;
        loop {
            if cancel.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
                return Err(DavError::Cancelled);
            }
            let mut request = self
                .auth(self.http.request(method(b"MOVE")?, merge_url.clone()))
                .header("Destination", destination.as_str());
            if let Some(mtime) = &mtime {
                request = request.header("X-OC-Mtime", mtime);
            }
            let response = request.send()?;
            let status = response.status().as_u16();
            if status == 423 && attempts < 5 {
                was_locked = true;
                attempts += 1;
                std::thread::sleep(sleep);
                sleep = (sleep * 2).min(Duration::from_secs(60));
                continue;
            }
            // Nextcloud may return 404 after a 423 while chunks are still merging.
            if status == 404 && was_locked {
                break;
            }
            check_status(&response, "MOVE")?;
            break;
        }
        progress(total, total);
        Ok(())
    }

    /// tus 1.0.0 upload for ownCloud Infinite Scale: POST creation metadata
    /// to the parent collection, then PATCH 10 MiB chunks at the returned
    /// `Location` until `Upload-Offset` reaches the file size.
    fn upload_tus(
        &self,
        remote: &str,
        local: &Path,
        total: u64,
        cancel: Option<&AtomicBool>,
        progress: &mut dyn FnMut(u64, u64),
    ) -> Result<(), DavError> {
        if cancel.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
            return Err(DavError::Cancelled);
        }
        let metadata = std::fs::metadata(local)?;
        let content_type = guess_content_type(local);
        let filename = Path::new(remote)
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("upload");
        let mtime = self.oc_mtime(&metadata).unwrap_or_default();
        let encoded_metadata = format!(
            "filename {},mtime {},filetype {}",
            base64_encode(filename.as_bytes()),
            base64_encode(mtime.as_bytes()),
            base64_encode(content_type.as_bytes()),
        );
        let create = self
            .auth(
                self.http
                    .request(method(b"POST")?, self.parent_url(remote)?),
            )
            .header("Tus-Resumable", "1.0.0")
            .header("Upload-Length", total.to_string())
            .header("Upload-Metadata", encoded_metadata)
            .header("Content-Length", "0")
            .send()?;
        if create.status().as_u16() != 201 {
            return Err(http_error(&create, "POST"));
        }
        let location = create
            .headers()
            .get("Location")
            .and_then(|value| value.to_str().ok())
            .ok_or_else(|| DavError::Protocol(t!("dav-missing-tus-location").to_string()))?;
        let upload_url = self.base.join(location)?;

        let mut file = std::fs::File::open(local)?;
        let mut offset = 0u64;
        progress(0, total);
        while offset < total {
            if cancel.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
                return Err(DavError::Cancelled);
            }
            let size = (total - offset).min(CHUNK_SIZE) as usize;
            let mut buf = vec![0u8; size];
            file.seek(SeekFrom::Start(offset))?;
            file.read_exact(&mut buf)?;
            let response = self
                .auth(self.http.request(method(b"PATCH")?, upload_url.clone()))
                .header("Tus-Resumable", "1.0.0")
                .header("Upload-Offset", offset.to_string())
                .header("filetype", content_type)
                .header("Content-Type", "application/offset+octet-stream")
                .body(buf)
                .send()?;
            if response.status().as_u16() != 204 {
                return Err(http_error(&response, "PATCH"));
            }
            let next = response
                .headers()
                .get("Upload-Offset")
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.parse::<u64>().ok())
                .unwrap_or(offset + size as u64);
            if next <= offset {
                return Err(DavError::Protocol(t!("dav-tus-offset-stalled").to_string()));
            }
            offset = next;
            progress(offset, total);
        }
        progress(total, total);
        Ok(())
    }
}

fn nextcloud_upload_dir(remote: &str) -> String {
    let digest = Sha256::digest(normalize(remote).as_bytes());
    format!("rwdav-chunked-upload-{digest:x}")
}

fn http_error(response: &Response, method: &'static str) -> DavError {
    DavError::Http {
        status: response.status().as_u16(),
        method,
        detail: response
            .status()
            .canonical_reason()
            .unwrap_or("Unknown")
            .to_owned(),
    }
}

fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = chunk.get(1).copied().unwrap_or(0) as u32;
        let b2 = chunk.get(2).copied().unwrap_or(0) as u32;
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((triple >> 18) & 63) as usize] as char);
        out.push(TABLE[((triple >> 12) & 63) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[((triple >> 6) & 63) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(triple & 63) as usize] as char
        } else {
            '='
        });
    }
    out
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

/// Parse one `Name: Value` header per line, skipping blank lines, comments and
/// malformed entries. Both name and value are validated against http crate
/// rules before they ever reach a request.
fn parse_custom_headers(raw: &str) -> Vec<(String, String)> {
    raw.lines()
        .filter_map(|line| {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                return None;
            }
            let (name, value) = line.split_once(':')?;
            let name = name.trim();
            let value = value.trim();
            if reqwest::header::HeaderName::from_bytes(name.as_bytes()).is_err()
                || reqwest::header::HeaderValue::from_str(value).is_err()
            {
                return None;
            }
            Some((name.to_owned(), value.to_owned()))
        })
        .collect()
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[test]
    fn connect_builds_a_client_for_both_certificate_modes() {
        let mut profile = ConnectionProfile {
            url: "https://dav.example.com/".into(),
            ..ConnectionProfile::default()
        };
        for accept_invalid_certs in [false, true] {
            profile.accept_invalid_certs = accept_invalid_certs;
            let client = DavClient::connect(&profile).expect("client construction");
            assert_eq!(client.profile.accept_invalid_certs, accept_invalid_certs);
            assert_eq!(client.endpoint(), "https://dav.example.com/");
        }
    }

    #[test]
    fn upload_sends_x_oc_mtime_only_for_supporting_vendors() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        use crate::webdav::WebDavVendor;

        let dir = std::env::temp_dir().join(format!("rwdav-oc-mtime-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let local = dir.join("note.txt");
        std::fs::write(&local, b"hello").expect("write local file");
        let expected = std::fs::metadata(&local)
            .expect("metadata")
            .modified()
            .expect("modified")
            .duration_since(UNIX_EPOCH)
            .expect("unix epoch")
            .as_secs()
            .to_string();

        for (vendor, expect_header) in [
            (WebDavVendor::Nextcloud, true),
            (WebDavVendor::Owncloud, true),
            (WebDavVendor::Infinitescale, true),
            (WebDavVendor::Fastmail, true),
            (WebDavVendor::Rclone, true),
            (WebDavVendor::Other, false),
            (WebDavVendor::Sharepoint, false),
            (WebDavVendor::SharepointNtlm, false),
        ] {
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind test server");
            let port = listener.local_addr().expect("local addr").port();
            let server = std::thread::spawn(move || {
                let (mut stream, _) = listener.accept().expect("accept");
                let mut request = Vec::new();
                let mut buf = [0u8; 4096];
                loop {
                    let n = stream.read(&mut buf).expect("read request");
                    if n == 0 {
                        break;
                    }
                    request.extend_from_slice(&buf[..n]);
                    if request.windows(4).any(|w| w == b"\r\n\r\n") {
                        break;
                    }
                }
                stream
                    .write_all(b"HTTP/1.1 201 Created\r\nContent-Length: 0\r\n\r\n")
                    .expect("respond");
                String::from_utf8_lossy(&request).into_owned()
            });

            let profile = ConnectionProfile {
                url: format!("http://127.0.0.1:{port}/"),
                vendor,
                ..ConnectionProfile::default()
            };
            let client = DavClient::connect(&profile).expect("client");
            client
                .upload("/note.txt", &local, Arc::new(|_, _| {}))
                .expect("upload");
            let request = server.join().expect("server thread");
            let header = format!("x-oc-mtime: {expected}\r\n");
            let found = request.to_ascii_lowercase().contains(&header);
            assert_eq!(found, expect_header, "unexpected header for {vendor:?}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn custom_headers_skip_comments_and_invalid_lines() {
        let parsed = parse_custom_headers(
            "# a comment\n\nX-Trace: abc123\nCookie: a=1; b=2\ninvalid line\nBad Name: x\nX-Bad-Value: \u{0001}\n",
        );
        assert_eq!(
            parsed,
            vec![
                ("X-Trace".to_owned(), "abc123".to_owned()),
                ("Cookie".to_owned(), "a=1; b=2".to_owned()),
            ]
        );
    }

    #[test]
    fn custom_headers_reach_the_server_and_override_auth() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind test server");
        let port = listener.local_addr().expect("local addr").port();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            let mut request = Vec::new();
            let mut buf = [0u8; 4096];
            loop {
                let n = stream.read(&mut buf).expect("read request");
                if n == 0 {
                    break;
                }
                request.extend_from_slice(&buf[..n]);
                if request.windows(4).any(|w| w == b"\r\n\r\n") {
                    break;
                }
            }
            let body = b"<?xml version=\"1.0\"?><d:multistatus xmlns:d=\"DAV:\"></d:multistatus>";
            let response = format!(
                "HTTP/1.1 207 Multi-Status\r\nContent-Length: {}\r\n\r\n",
                body.len()
            );
            stream
                .write_all(response.as_bytes())
                .expect("respond headers");
            stream.write_all(body).expect("respond body");
            String::from_utf8_lossy(&request).into_owned()
        });

        let profile = ConnectionProfile {
            url: format!("http://127.0.0.1:{port}/"),
            auth: AuthKind::Basic,
            username: "u".into(),
            password: "p".into(),
            headers: "# comment\nX-Trace: abc123\nAuthorization: Bearer override\n".into(),
            ..Default::default()
        };
        let client = DavClient::connect(&profile).expect("client");
        client.list("/", 1).expect("list");
        let request = server.join().expect("server thread").to_ascii_lowercase();
        assert!(request.contains("x-trace: abc123\r\n"));
        assert!(request.contains("authorization: bearer override\r\n"));
    }

    fn start_mock_server(
        expected: usize,
        handler: impl Fn(&str) -> String + Send + 'static,
    ) -> (u16, std::thread::JoinHandle<Vec<String>>) {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind test server");
        let port = listener.local_addr().expect("local addr").port();
        let server = std::thread::spawn(move || {
            let mut log = Vec::new();
            let mut buf = [0u8; 8192];
            for _ in 0..expected {
                let (mut stream, _) = listener.accept().expect("accept");
                let mut raw = Vec::new();
                let header_end;
                loop {
                    let n = stream.read(&mut buf).expect("read request");
                    assert!(n > 0, "unexpected EOF before headers");
                    raw.extend_from_slice(&buf[..n]);
                    if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                        header_end = pos + 4;
                        break;
                    }
                }
                let head = String::from_utf8_lossy(&raw[..header_end]).into_owned();
                let content_length = head
                    .lines()
                    .find(|line| line.to_ascii_lowercase().starts_with("content-length:"))
                    .and_then(|line| {
                        line.split_once(':')
                            .and_then(|(_, v)| v.trim().parse::<usize>().ok())
                    })
                    .unwrap_or(0);
                while raw.len() < header_end + content_length {
                    let n = stream.read(&mut buf).expect("read body");
                    assert!(n > 0, "unexpected EOF before body");
                    raw.extend_from_slice(&buf[..n]);
                }
                let response = handler(&head);
                stream.write_all(response.as_bytes()).expect("respond");
                log.push(head);
            }
            log
        });
        (port, server)
    }

    fn header_value(head: &str, name: &str) -> Option<String> {
        let prefix = format!("{}:", name.to_ascii_lowercase());
        head.lines()
            .find(|line| line.to_ascii_lowercase().starts_with(&prefix))
            .and_then(|line| line.split_once(':'))
            .map(|(_, value)| value.trim().to_owned())
    }

    fn respond(status: &str) -> String {
        format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
    }

    #[test]
    fn nextcloud_chunks_root_requires_dav_files_user_endpoint() {
        let profile = ConnectionProfile {
            url: "https://nc.example.com/nextcloud/remote.php/dav/files/alice/sub".into(),
            vendor: WebDavVendor::Nextcloud,
            ..Default::default()
        };
        let client = DavClient::connect(&profile).expect("client");
        assert_eq!(
            client
                .nextcloud_chunks_root()
                .expect("chunks root")
                .as_str(),
            "https://nc.example.com/nextcloud/remote.php/dav/uploads/alice/"
        );

        let profile = ConnectionProfile {
            url: "https://nc.example.com/remote.php/webdav/".into(),
            vendor: WebDavVendor::Nextcloud,
            ..Default::default()
        };
        let client = DavClient::connect(&profile).expect("client");
        assert!(client.nextcloud_chunks_root().is_none());
    }

    #[test]
    fn base64_encode_produces_tus_metadata_tokens() {
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(base64_encode(b"big.bin"), "YmlnLmJpbg==");
    }

    #[test]
    fn nextcloud_large_upload_uses_chunked_put_and_move() {
        let dir = std::env::temp_dir().join(format!("rwdav-nc-chunk-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let local = dir.join("big.bin");
        let tail = b"tail-bytes";
        let mut data = vec![0xABu8; CHUNK_SIZE as usize + tail.len()];
        data[CHUNK_SIZE as usize..].copy_from_slice(tail);
        std::fs::write(&local, &data).expect("write local file");
        let mtime = std::fs::metadata(&local)
            .expect("metadata")
            .modified()
            .expect("modified")
            .duration_since(UNIX_EPOCH)
            .expect("unix epoch")
            .as_secs()
            .to_string();

        let (port, server) = start_mock_server(6, |head| {
            let first_line = head.lines().next().unwrap_or("");
            if first_line.starts_with("DELETE") {
                return respond("204 No Content");
            }
            if first_line.starts_with("MKCOL") || first_line.starts_with("PUT") {
                return respond("201 Created");
            }
            if first_line.starts_with("MOVE") {
                return respond("201 Created");
            }
            respond("500 Internal Server Error")
        });

        let profile = ConnectionProfile {
            url: format!("http://127.0.0.1:{port}/remote.php/dav/files/alice/"),
            vendor: WebDavVendor::Nextcloud,
            ..Default::default()
        };
        let client = DavClient::connect(&profile).expect("client");
        let last_progress = Arc::new(Mutex::new((0, 0)));
        let captured = Arc::clone(&last_progress);
        client
            .upload(
                "/big.bin",
                &local,
                Arc::new(move |done, total| *captured.lock().unwrap() = (done, total)),
            )
            .expect("chunked upload");
        let log = server.join().expect("server thread");
        assert_eq!(
            *last_progress.lock().unwrap(),
            (data.len() as u64, data.len() as u64)
        );

        assert!(log[0].starts_with("DELETE /remote.php/dav/uploads/alice/rwdav-chunked-upload-"));
        assert!(log[1].starts_with("MKCOL /remote.php/dav/uploads/alice/rwdav-chunked-upload-"));
        assert!(log[2].contains(&format!("{:015}-{:015}", 0, CHUNK_SIZE - 1)));
        assert!(log[3].contains(&format!("{:015}-{:015}", CHUNK_SIZE, data.len() as u64 - 1)));
        assert_eq!(
            header_value(&log[2], "Content-Type").as_deref(),
            Some("application/x-www-form-urlencoded")
        );
        assert!(log[4].starts_with("MOVE /remote.php/dav/uploads/alice/rwdav-chunked-upload-"));
        assert!(log[4].contains("/.file HTTP/1.1"));
        assert_eq!(
            header_value(&log[4], "Destination").as_deref(),
            Some(format!("http://127.0.0.1:{port}/remote.php/dav/files/alice/big.bin").as_str())
        );
        assert_eq!(
            header_value(&log[4], "X-OC-Mtime").as_deref(),
            Some(mtime.as_str())
        );
        assert!(log[5].starts_with("DELETE /remote.php/dav/uploads/alice/"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn infinitescale_large_upload_uses_tus_post_and_patch() {
        let dir = std::env::temp_dir().join(format!("rwdav-tus-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let local = dir.join("big.bin");
        let data = vec![0xCDu8; CHUNK_SIZE as usize + 8];
        std::fs::write(&local, &data).expect("write local file");
        let mtime = std::fs::metadata(&local)
            .expect("metadata")
            .modified()
            .expect("modified")
            .duration_since(UNIX_EPOCH)
            .expect("unix epoch")
            .as_secs()
            .to_string();

        let (port, server) = start_mock_server(3, |head| {
            let first_line = head.lines().next().unwrap_or("");
            if first_line.starts_with("POST") {
                return "HTTP/1.1 201 Created\r\nLocation: /tus/uploads/12345\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_owned();
            }
            if first_line.starts_with("PATCH") {
                let offset = header_value(head, "Upload-Offset")
                    .and_then(|v| v.parse::<u64>().ok())
                    .unwrap_or(0);
                let size = header_value(head, "Content-Length")
                    .and_then(|v| v.parse::<u64>().ok())
                    .unwrap_or(0);
                return format!(
                    "HTTP/1.1 204 No Content\r\nUpload-Offset: {}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    offset + size
                );
            }
            respond("500 Internal Server Error")
        });

        let profile = ConnectionProfile {
            url: format!("http://127.0.0.1:{port}/dav/"),
            vendor: WebDavVendor::Infinitescale,
            ..Default::default()
        };
        let client = DavClient::connect(&profile).expect("client");
        let last_progress = Arc::new(Mutex::new((0, 0)));
        let captured = Arc::clone(&last_progress);
        client
            .upload(
                "/big.bin",
                &local,
                Arc::new(move |done, total| *captured.lock().unwrap() = (done, total)),
            )
            .expect("tus upload");
        let log = server.join().expect("server thread");
        assert_eq!(
            *last_progress.lock().unwrap(),
            (data.len() as u64, data.len() as u64)
        );

        assert!(log[0].starts_with("POST /dav/ HTTP/1.1"));
        assert_eq!(
            header_value(&log[0], "Tus-Resumable").as_deref(),
            Some("1.0.0")
        );
        assert_eq!(
            header_value(&log[0], "Upload-Length").as_deref(),
            Some(data.len().to_string().as_str())
        );
        assert_eq!(
            header_value(&log[0], "Upload-Metadata").as_deref(),
            Some(
                format!(
                    "filename {},mtime {},filetype {}",
                    base64_encode(b"big.bin"),
                    base64_encode(mtime.as_bytes()),
                    base64_encode(b"application/octet-stream")
                )
                .as_str()
            )
        );
        assert!(log[1].starts_with("PATCH /tus/uploads/12345 HTTP/1.1"));
        assert_eq!(header_value(&log[1], "Upload-Offset").as_deref(), Some("0"));
        assert_eq!(
            header_value(&log[1], "Content-Type").as_deref(),
            Some("application/offset+octet-stream")
        );
        assert_eq!(
            header_value(&log[2], "Upload-Offset").as_deref(),
            Some("10485760")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn put_reports_progress_while_streaming() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let dir = std::env::temp_dir().join(format!("rwdav-put-progress-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let local = dir.join("payload.bin");
        let data = vec![0x5Au8; 2 * 1024 * 1024];
        std::fs::write(&local, &data).expect("write local file");

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind test server");
        let port = listener.local_addr().expect("local addr").port();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            let mut buf = [0u8; 8192];
            let mut raw = Vec::new();
            let header_end = loop {
                let n = stream.read(&mut buf).expect("read headers");
                assert!(n > 0, "unexpected EOF before headers");
                raw.extend_from_slice(&buf[..n]);
                if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                    break pos + 4;
                }
            };
            let head = String::from_utf8_lossy(&raw[..header_end]).into_owned();
            let len = header_value(&head, "Content-Length")
                .and_then(|v| v.parse::<usize>().ok())
                .unwrap_or(0);
            while raw.len() < header_end + len {
                let n = stream.read(&mut buf).expect("read body");
                assert!(n > 0, "unexpected EOF before body");
                raw.extend_from_slice(&buf[..n]);
                std::thread::sleep(Duration::from_millis(4));
            }
            stream
                .write_all(
                    b"HTTP/1.1 201 Created\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                )
                .expect("respond");
        });

        let profile = ConnectionProfile {
            url: format!("http://127.0.0.1:{port}/"),
            ..ConnectionProfile::default()
        };
        let client = DavClient::connect(&profile).expect("client");
        let reports = Arc::new(Mutex::new(Vec::new()));
        let captured = Arc::clone(&reports);
        client
            .upload(
                "/payload.bin",
                &local,
                Arc::new(move |done, total| {
                    captured.lock().unwrap().push((done, total));
                }),
            )
            .expect("streamed upload");
        server.join().expect("server thread");

        let reports = reports.lock().unwrap();
        assert_eq!(reports.first(), Some(&(0, data.len() as u64)));
        assert_eq!(
            reports.last(),
            Some(&(data.len() as u64, data.len() as u64))
        );
        assert!(
            reports
                .iter()
                .any(|(done, total)| *done > 0 && done < total),
            "expected intermediate progress, got {reports:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn put_cancels_while_streaming() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let dir = std::env::temp_dir().join(format!("rwdav-put-cancel-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let local = dir.join("payload.bin");
        std::fs::write(&local, vec![0x5Au8; 4 * 1024 * 1024]).expect("write local file");

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind test server");
        let port = listener.local_addr().expect("local addr").port();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            let mut buf = [0u8; 8192];
            let mut raw = Vec::new();
            loop {
                let n = stream.read(&mut buf).expect("read headers");
                assert!(n > 0, "unexpected EOF before headers");
                raw.extend_from_slice(&buf[..n]);
                if raw.windows(4).any(|w| w == b"\r\n\r\n") {
                    break;
                }
            }
            // Keep the connection open long enough for the throttled progress
            // callback to arm cancellation, then tolerate the client hangup.
            for _ in 0..40 {
                match stream.read(&mut buf) {
                    Ok(0) => break,
                    Ok(_) => std::thread::sleep(Duration::from_millis(10)),
                    Err(_) => break,
                }
            }
            let _ = stream.write_all(
                b"HTTP/1.1 201 Created\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            );
        });

        let profile = ConnectionProfile {
            url: format!("http://127.0.0.1:{port}/"),
            ..ConnectionProfile::default()
        };
        let client = DavClient::connect(&profile).expect("client");
        let cancel = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&cancel);
        let result = client.upload_cancellable(
            "/payload.bin",
            &local,
            cancel,
            Arc::new(move |done, total| {
                if done > 0 && done < total {
                    flag.store(true, Ordering::Relaxed);
                }
            }),
        );
        assert!(matches!(result, Err(DavError::Cancelled)), "got {result:?}");
        server.join().expect("server thread");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
