//! WinFsp backend. Reads are served from WebDAV directly (or from a local
//! spool while a file is being written); writes are spooled to a temporary
//! file and flushed to the server with PUT on `flush`.

use std::collections::HashMap;
use std::ffi::c_void;
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write as IoWrite};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};

use ::winfsp::FspError;
use ::winfsp::filesystem::{
    DirBuffer, DirInfo, DirMarker, FileInfo, FileSecurity, FileSystemContext, OpenFileInfo,
    VolumeInfo, WideNameInfo,
};
use ::winfsp::host::{CoarseGuard, FileSystemHost, VolumeParams};
use ::winfsp::{Result, U16CStr};
use cpui::t;
use windows::Win32::Foundation::{
    STATUS_ACCESS_DENIED, STATUS_END_OF_FILE, STATUS_INVALID_DEVICE_REQUEST,
    STATUS_IO_DEVICE_ERROR, STATUS_NOT_A_DIRECTORY, STATUS_OBJECT_NAME_NOT_FOUND,
};

use crate::mount::MountFailure;
use crate::mount::writeback::{ItemCache, WritebackManager};
use crate::webdav::{
    ConnectionProfile, DavClient, DavError, DavItem, file_name, normalize, parent, parse_filetime,
};

const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x0000_0010;
const FILE_ATTRIBUTE_ARCHIVE: u32 = 0x0000_0020;
const FILE_DIRECTORY_FILE: u32 = 0x0000_0001;
const FILE_WRITE_BITS: u32 = 0x0000_0002 | 0x0000_0004 | 0x4000_0000;
const CLEANUP_FLAG_DELETE: u32 = 0x0000_0001;

/// Windows volume labels allow at most 32 UTF-16 units and forbid these
/// characters. The service name is sanitized before being used as the label.
const VOLUME_LABEL_MAX_UTF16: usize = 32;
const VOLUME_LABEL_FORBIDDEN: &[char] = &['\\', '/', ':', '*', '?', '"', '<', '>', '|'];
const DEFAULT_VOLUME_LABEL: &str = "WebDAV";

fn sanitize_volume_label(name: &str) -> String {
    let filtered: String = name
        .chars()
        .filter(|c| !VOLUME_LABEL_FORBIDDEN.contains(c) && !c.is_control())
        .collect();
    let mut label = String::new();
    let mut units = 0usize;
    for ch in filtered.trim().chars() {
        let width = ch.len_utf16();
        if units + width > VOLUME_LABEL_MAX_UTF16 {
            break;
        }
        label.push(ch);
        units += width;
    }
    if label.is_empty() {
        DEFAULT_VOLUME_LABEL.to_owned()
    } else {
        label
    }
}

fn ntstatus(status: windows::Win32::Foundation::NTSTATUS) -> FspError {
    FspError::NTSTATUS(status.0)
}

fn io_error(_: std::io::Error) -> FspError {
    ntstatus(STATUS_IO_DEVICE_ERROR)
}

fn map_dav_error(error: DavError) -> FspError {
    match error {
        DavError::Http { status: 404, .. } => ntstatus(STATUS_OBJECT_NAME_NOT_FOUND),
        DavError::Http {
            status: 401 | 403, ..
        } => ntstatus(STATUS_ACCESS_DENIED),
        _ => ntstatus(STATUS_IO_DEVICE_ERROR),
    }
}

/// Convert a WinFsp name (`\dir\file`) into a collection-relative DAV path.
fn win_to_dav(name: &U16CStr) -> String {
    let text = name.to_string_lossy();
    let trimmed = text.trim_start_matches('\\').replace('\\', "/");
    if trimmed.is_empty() {
        "/".into()
    } else {
        normalize(&format!("/{trimmed}"))
    }
}

fn root_item() -> DavItem {
    DavItem {
        path: "/".into(),
        name: "/".into(),
        is_dir: true,
        size: None,
        modified: None,
        content_type: None,
        etag: None,
    }
}

fn hash_path(path: &str) -> u64 {
    let mut value = 0xcbf2_9ce4_8422_2325u64;
    for byte in path.bytes() {
        value ^= byte as u64;
        value = value.wrapping_mul(0x100_0000_01b3);
    }
    value
}

fn file_info_with_size(item: &DavItem, size: u64) -> FileInfo {
    // WebDAV only exposes a modification timestamp (`DAV:getlastmodified`).
    // Populate the Windows timestamps from it so Explorer shows dates; if the
    // server omits or emits an unparseable value, leave them at zero.
    let modified = item.modified.as_deref().and_then(parse_filetime);
    FileInfo {
        file_attributes: if item.is_dir {
            FILE_ATTRIBUTE_DIRECTORY
        } else {
            FILE_ATTRIBUTE_ARCHIVE
        },
        allocation_size: size,
        file_size: size,
        creation_time: modified.unwrap_or(0),
        last_access_time: modified.unwrap_or(0),
        last_write_time: modified.unwrap_or(0),
        change_time: modified.unwrap_or(0),
        index_number: hash_path(&item.path),
        ..Default::default()
    }
}

fn file_info_for(item: &DavItem) -> FileInfo {
    file_info_with_size(
        item,
        if item.is_dir {
            0
        } else {
            item.size.unwrap_or(0)
        },
    )
}

/// WinFsp expects the normalized name to be the full path relative to the
/// volume root (e.g. `\keepass\password.key`), not just the file name. Passing
/// only `item.name` makes Windows return STATUS_OBJECT_NAME_INVALID for any
/// file inside a subdirectory (`ERROR_INVALID_NAME` in Win32).
fn set_open_name(file_info: &mut OpenFileInfo, file_name: &U16CStr, item: &DavItem) {
    if item.is_dir {
        return;
    }
    let wide = file_name.as_slice();
    file_info.set_normalized_name(wide, Some(b'\\' as u16));
}

#[derive(Default)]
struct HandleState {
    spool: Option<PathBuf>,
    dirty: bool,
    delete_on_close: bool,
}

struct Handle {
    path: RwLock<String>,
    is_dir: bool,
    dir_buffer: Option<DirBuffer>,
    state: Mutex<HandleState>,
}

impl Handle {
    fn path(&self) -> String {
        self.path.read().unwrap().clone()
    }
}

struct DavFs {
    client: Arc<DavClient>,
    cache: ItemCache,
    spool_dir: PathBuf,
    writebacks: Arc<WritebackManager>,
    volume_label: String,
}

impl DavFs {
    fn new(
        client: Arc<DavClient>,
        spool_dir: PathBuf,
        cache: ItemCache,
        writebacks: Arc<WritebackManager>,
        volume_label: String,
    ) -> Self {
        Self {
            client,
            cache,
            spool_dir,
            writebacks,
            volume_label,
        }
    }

    fn list(&self, path: &str) -> Result<Vec<DavItem>> {
        if let Some(items) = self.cache.read().unwrap().get(path).cloned() {
            return Ok(items);
        }
        let items = self.client.list(path, 1).map_err(map_dav_error)?;
        self.cache
            .write()
            .unwrap()
            .insert(path.to_owned(), items.clone());
        Ok(items)
    }

    fn lookup(&self, path: &str) -> Result<DavItem> {
        if path == "/" {
            return Ok(root_item());
        }
        let directory = parent(path).unwrap_or_else(|| "/".into());
        let name = file_name(path);
        self.list(&directory)?
            .into_iter()
            .find(|item| item.name == name || normalize(&item.path) == path)
            .ok_or_else(|| ntstatus(STATUS_OBJECT_NAME_NOT_FOUND))
    }

    fn invalidate(&self, path: &str) {
        self.writebacks.invalidate_cache(path);
    }

    fn spool_path(&self, path: &str) -> PathBuf {
        self.spool_dir.join(format!("{:016x}.tmp", hash_path(path)))
    }

    /// Ensure a writable local copy exists. Missing remote files start empty.
    fn ensure_spool(&self, path: &str) -> Result<PathBuf> {
        let spool = self.spool_path(path);
        if spool.exists() {
            return Ok(spool);
        }
        match self.client.download(path, &spool, |_, _| {}) {
            Ok(()) => Ok(spool),
            Err(DavError::Http { status: 404, .. }) => {
                File::create(&spool).map_err(io_error)?;
                Ok(spool)
            }
            Err(error) => Err(map_dav_error(error)),
        }
    }

    fn spool_size(path: &PathBuf) -> Option<u64> {
        std::fs::metadata(path).ok().map(|meta| meta.len())
    }

    /// A newly created file is not on the server yet, so metadata lookups must
    /// fall back to a synthesized item while its spool is still dirty.
    fn item_for_path(&self, path: &str) -> DavItem {
        self.lookup(path).unwrap_or_else(|_| DavItem {
            path: path.to_owned(),
            name: file_name(path).to_owned(),
            is_dir: false,
            size: None,
            modified: None,
            content_type: None,
            etag: None,
        })
    }

    /// Submit through the retry manager: a failed PUT keeps the spool and is
    /// persisted for background retry, so no written bytes are discarded.
    fn commit_spool(&self, path: &str, spool: &Path) -> std::result::Result<(), DavError> {
        self.writebacks.submit(path, spool)
    }

    fn info_for_handle(&self, handle: &Handle) -> Result<FileInfo> {
        let path = handle.path();
        let item = self.item_for_path(&path);
        let size = handle
            .state
            .lock()
            .unwrap()
            .spool
            .as_ref()
            .and_then(Self::spool_size)
            .unwrap_or_else(|| {
                if item.is_dir {
                    0
                } else {
                    item.size.unwrap_or(0)
                }
            });
        Ok(file_info_with_size(&item, size))
    }
}

impl FileSystemContext for DavFs {
    type FileContext = Handle;

    fn get_security_by_name(
        &self,
        file_name: &U16CStr,
        _security_descriptor: Option<&mut [c_void]>,
        _reparse_point_resolver: impl FnOnce(&U16CStr) -> Option<FileSecurity>,
    ) -> Result<FileSecurity> {
        let item = self.lookup(&win_to_dav(file_name))?;
        Ok(FileSecurity {
            reparse: false,
            sz_security_descriptor: 0,
            attributes: file_info_for(&item).file_attributes,
        })
    }

    fn open(
        &self,
        file_name: &U16CStr,
        _create_options: u32,
        granted_access: u32,
        file_info: &mut OpenFileInfo,
    ) -> Result<Self::FileContext> {
        let path = win_to_dav(file_name);
        let item = self.lookup(&path)?;
        let mut state = HandleState::default();
        if !item.is_dir && granted_access & FILE_WRITE_BITS != 0 {
            state.spool = Some(self.ensure_spool(&path)?);
        }
        *file_info.as_mut() = file_info_with_size(
            &item,
            state
                .spool
                .as_ref()
                .and_then(Self::spool_size)
                .unwrap_or_else(|| item.size.unwrap_or(0)),
        );
        set_open_name(file_info, file_name, &item);
        Ok(Handle {
            path: RwLock::new(path),
            is_dir: item.is_dir,
            dir_buffer: item.is_dir.then(DirBuffer::new),
            state: Mutex::new(state),
        })
    }

    fn create(
        &self,
        file_name: &U16CStr,
        create_options: u32,
        _granted_access: u32,
        _file_attributes: u32,
        _security_descriptor: Option<&[c_void]>,
        _allocation_size: u64,
        _extra_buffer: Option<&[u8]>,
        _extra_buffer_is_reparse_point: bool,
        file_info: &mut OpenFileInfo,
    ) -> Result<Self::FileContext> {
        let path = win_to_dav(file_name);
        let is_dir = create_options & FILE_DIRECTORY_FILE != 0;
        let mut state = HandleState::default();

        let item = if is_dir {
            if self.lookup(&path).is_err() {
                self.client.mkdir(&path).map_err(map_dav_error)?;
                self.invalidate(&path);
            }
            root_item()
        } else {
            let spool = self.spool_path(&path);
            File::create(&spool).map_err(io_error)?;
            state.spool = Some(spool);
            state.dirty = true;
            self.lookup(&path).unwrap_or_else(|_| DavItem {
                path: path.clone(),
                name: crate::webdav::file_name(&path).to_owned(),
                is_dir: false,
                size: Some(0),
                modified: None,
                content_type: None,
                etag: None,
            })
        };

        *file_info.as_mut() = file_info_with_size(&item, 0);
        set_open_name(file_info, file_name, &item);
        Ok(Handle {
            path: RwLock::new(path),
            is_dir,
            dir_buffer: is_dir.then(DirBuffer::new),
            state: Mutex::new(state),
        })
    }

    fn close(&self, _context: Self::FileContext) {}

    fn cleanup(&self, context: &Self::FileContext, _file_name: Option<&U16CStr>, flags: u32) {
        let (path, spool, dirty, delete) = {
            let mut state = context.state.lock().unwrap();
            let delete = state.delete_on_close || flags & CLEANUP_FLAG_DELETE != 0;
            state.delete_on_close = false;
            (context.path(), state.spool.take(), state.dirty, delete)
        };
        // WinFsp does not guarantee a flush before close; upload here as a
        // fallback so "open -> write -> close" works like a normal file.
        // On failure the spool is deliberately kept by the retry manager.
        if delete {
            let _ = self.client.delete(&path);
            self.invalidate(&path);
            if let Some(spool) = &spool {
                self.writebacks.cancel(spool);
            }
        } else if dirty && let Some(spool) = &spool {
            match self.commit_spool(&path, spool) {
                Ok(()) => self.invalidate(&path),
                Err(error) => self.writebacks.notify_failure(&path, &error),
            }
        }
    }

    fn flush(&self, context: Option<&Self::FileContext>, _file_info: &mut FileInfo) -> Result<()> {
        let Some(context) = context else {
            return Ok(());
        };
        let (path, spool, dirty) = {
            let state = context.state.lock().unwrap();
            (context.path(), state.spool.clone(), state.dirty)
        };
        if let (Some(spool), true) = (spool, dirty) {
            // The NTSTATUS returned here is the application-visible error
            // report; the retry manager also logs and queues the failure.
            self.commit_spool(&path, &spool).map_err(map_dav_error)?;
            context.state.lock().unwrap().dirty = false;
            self.invalidate(&path);
        }
        Ok(())
    }

    fn get_file_info(&self, context: &Self::FileContext, file_info: &mut FileInfo) -> Result<()> {
        *file_info = self.info_for_handle(context)?;
        Ok(())
    }

    fn read_directory(
        &self,
        context: &Self::FileContext,
        _pattern: Option<&U16CStr>,
        marker: DirMarker,
        buffer: &mut [u8],
    ) -> Result<u32> {
        if !context.is_dir {
            return Err(ntstatus(STATUS_NOT_A_DIRECTORY));
        }
        let items = self.list(&context.path())?;
        let buffer_handle = context
            .dir_buffer
            .as_ref()
            .ok_or_else(|| ntstatus(STATUS_INVALID_DEVICE_REQUEST))?;
        let lock = buffer_handle.acquire(marker.is_none(), Some(items.len() as u32 + 2))?;

        let mut entry: DirInfo<255> = DirInfo::new();
        entry.reset();
        *entry.file_info_mut() = self.info_for_handle(context)?;
        entry.set_name_raw([b'.' as u16].as_slice())?;
        lock.write(&mut entry)?;

        entry.reset();
        *entry.file_info_mut() = file_info_for(&root_item());
        entry.set_name_raw([b'.' as u16, b'.' as u16].as_slice())?;
        lock.write(&mut entry)?;

        for item in &items {
            entry.reset();
            *entry.file_info_mut() = file_info_for(item);
            entry.set_name(&item.name)?;
            lock.write(&mut entry)?;
        }
        drop(lock);
        Ok(buffer_handle.read(marker, buffer))
    }

    fn read(&self, context: &Self::FileContext, buffer: &mut [u8], offset: u64) -> Result<u32> {
        if context.is_dir {
            return Err(ntstatus(STATUS_NOT_A_DIRECTORY));
        }
        if let Some(spool) = context.state.lock().unwrap().spool.clone() {
            let mut file = File::open(spool).map_err(io_error)?;
            file.seek(SeekFrom::Start(offset)).map_err(io_error)?;
            let read = file.read(buffer).map_err(io_error)?;
            return Ok(read as u32);
        }
        let size = self.lookup(&context.path())?.size.unwrap_or(0);
        if offset >= size || buffer.is_empty() {
            return Err(ntstatus(STATUS_END_OF_FILE));
        }
        let len = (buffer.len() as u64).min(size - offset) as usize;
        let mut writer = SliceWriter {
            buffer: &mut buffer[..len],
        };
        let read = self
            .client
            .download_range_to(&context.path(), offset, len as u64, &mut writer)
            .map_err(map_dav_error)?;
        Ok(read as u32)
    }

    fn write(
        &self,
        context: &Self::FileContext,
        buffer: &[u8],
        offset: u64,
        write_to_eof: bool,
        _constrained_io: bool,
        file_info: &mut FileInfo,
    ) -> Result<u32> {
        if context.is_dir {
            return Err(ntstatus(STATUS_NOT_A_DIRECTORY));
        }
        let path = context.path();
        let spool = {
            let mut state = context.state.lock().unwrap();
            let spool = match state.spool.clone() {
                Some(spool) => spool,
                None => self.ensure_spool(&path)?,
            };
            state.spool = Some(spool.clone());
            spool
        };
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&spool)
            .map_err(io_error)?;
        let offset = if write_to_eof {
            file.seek(SeekFrom::End(0)).map_err(io_error)?
        } else {
            offset
        };
        file.seek(SeekFrom::Start(offset)).map_err(io_error)?;
        file.write_all(buffer).map_err(io_error)?;
        file.flush().map_err(io_error)?;
        let size = file.metadata().map_err(io_error)?.len();
        context.state.lock().unwrap().dirty = true;

        let item = self.item_for_path(&path);
        *file_info = file_info_with_size(&item, size);
        Ok(buffer.len() as u32)
    }

    fn set_file_size(
        &self,
        context: &Self::FileContext,
        new_size: u64,
        _set_allocation_size: bool,
        file_info: &mut FileInfo,
    ) -> Result<()> {
        if context.is_dir {
            return Err(ntstatus(STATUS_NOT_A_DIRECTORY));
        }
        let path = context.path();
        let spool = {
            let mut state = context.state.lock().unwrap();
            let spool = match state.spool.clone() {
                Some(spool) => spool,
                None => self.ensure_spool(&path)?,
            };
            state.spool = Some(spool.clone());
            state.dirty = true;
            spool
        };
        let file = OpenOptions::new()
            .write(true)
            .open(&spool)
            .map_err(io_error)?;
        file.set_len(new_size).map_err(io_error)?;
        let item = self.item_for_path(&path);
        *file_info = file_info_with_size(&item, new_size);
        Ok(())
    }

    fn overwrite(
        &self,
        context: &Self::FileContext,
        _file_attributes: u32,
        _replace_file_attributes: bool,
        _allocation_size: u64,
        _extra_buffer: Option<&[u8]>,
        file_info: &mut FileInfo,
    ) -> Result<()> {
        if context.is_dir {
            return Err(ntstatus(STATUS_NOT_A_DIRECTORY));
        }
        let path = context.path();
        let spool = {
            let mut state = context.state.lock().unwrap();
            let spool = match state.spool.clone() {
                Some(spool) => spool,
                None => self.ensure_spool(&path)?,
            };
            state.spool = Some(spool.clone());
            state.dirty = true;
            spool
        };
        File::create(&spool).map_err(io_error)?;
        let item = self.item_for_path(&path);
        *file_info = file_info_with_size(&item, 0);
        Ok(())
    }

    fn set_delete(
        &self,
        context: &Self::FileContext,
        _file_name: &U16CStr,
        delete_file: bool,
    ) -> Result<()> {
        context.state.lock().unwrap().delete_on_close = delete_file;
        Ok(())
    }

    fn rename(
        &self,
        context: &Self::FileContext,
        file_name: &U16CStr,
        new_file_name: &U16CStr,
        replace_if_exists: bool,
    ) -> Result<()> {
        let from = win_to_dav(file_name);
        let to = win_to_dav(new_file_name);
        self.client
            .move_to(&from, &to, replace_if_exists)
            .map_err(map_dav_error)?;
        *context.path.write().unwrap() = to.clone();
        self.invalidate(&from);
        self.invalidate(&to);
        Ok(())
    }

    fn set_basic_info(
        &self,
        context: &Self::FileContext,
        _file_attributes: u32,
        _creation_time: u64,
        _last_access_time: u64,
        _last_write_time: u64,
        _last_change_time: u64,
        file_info: &mut FileInfo,
    ) -> Result<()> {
        *file_info = self.info_for_handle(context)?;
        Ok(())
    }

    fn get_volume_info(&self, out_volume_info: &mut VolumeInfo) -> Result<()> {
        out_volume_info.total_size = 1 << 40;
        out_volume_info.free_size = 1 << 40;
        out_volume_info.set_volume_label(&self.volume_label);
        Ok(())
    }
}

struct SliceWriter<'a> {
    buffer: &'a mut [u8],
}

impl IoWrite for SliceWriter<'_> {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        let len = data.len().min(self.buffer.len());
        let buffer = std::mem::take(&mut self.buffer);
        let (written, rest) = buffer.split_at_mut(len);
        written.copy_from_slice(&data[..len]);
        self.buffer = rest;
        Ok(len)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Mount the saved profile as a drive letter and block forever.
/// `on_mounted` fires once WinFsp has actually started, letting the caller
/// flip the status file from `starting` to `mounted`.
pub fn mount(
    profile: &ConnectionProfile,
    drive: &str,
    on_mounted: impl FnOnce(),
) -> std::result::Result<(), MountFailure> {
    // Must happen before the first WinFsp call: the exe delay-loads this DLL,
    // so the module is only resolved when winfsp_init() runs.
    crate::mount::dll::ensure_dll().map_err(MountFailure::other)?;
    // `winfsp_init_or_die` exits with a bare code and skips our status file;
    // surface the concrete error so the supervisor can report and retry.
    let _init = ::winfsp::winfsp_init().map_err(|error| {
        MountFailure::other(t!("err-winfsp-init", error = format!("{error:?}")).to_string())
    })?;
    let client = Arc::new(DavClient::connect(profile).map_err(|e| {
        let category = e.category();
        MountFailure::new(e.to_string(), category)
    })?);
    client.list("/", 1).map_err(|e| {
        let category = e.category();
        MountFailure::new(
            t!("err-connect-server", error = e.to_string()).to_string(),
            category,
        )
    })?;

    let spool_dir = std::env::temp_dir().join("RustWebDavClient-spool");
    std::fs::create_dir_all(&spool_dir)
        .map_err(|e| MountFailure::other(t!("err-spool-dir", error = e.to_string()).to_string()))?;

    let cache: ItemCache = Arc::new(RwLock::new(HashMap::new()));
    let writebacks = Arc::new(
        WritebackManager::new(client.clone(), spool_dir.clone(), cache.clone()).map_err(|e| {
            MountFailure::other(t!("err-writeback-init", error = e.to_string()).to_string())
        })?,
    );
    writebacks.clone().start();

    let mut params = VolumeParams::new();
    // WebDAV backends such as DSM/FNOS are case-sensitive. Without these
    // flags Windows treats the volume as case-insensitive and upper-cases the
    // parent directory in rename targets (`\sub\file` -> `\SUB\file`). The
    // MOVE Destination then points at a non-existent path on the server and
    // every rename fails. Marking the volume case-sensitive preserves the
    // exact casing WinFsp passes through from the client.
    params
        .filesystem_name("WebDAV")
        .case_sensitive_search(true)
        .case_preserved_names(true)
        .file_info_timeout(1000)
        .dir_info_timeout(1000);

    let volume_label = sanitize_volume_label(&profile.name);
    let mut host: FileSystemHost<DavFs, CoarseGuard> = FileSystemHost::new(
        params,
        DavFs::new(client, spool_dir, cache, writebacks, volume_label),
    )
    .map_err(|e| {
        MountFailure::other(t!("err-create-filesystem", error = format!("{e:?}")).to_string())
    })?;
    host.mount(drive.to_owned()).map_err(|e| {
        MountFailure::other(
            t!("err-mount-drive", drive = drive, error = format!("{e:?}")).to_string(),
        )
    })?;
    FileSystemHost::<DavFs, CoarseGuard>::start(&mut host).map_err(|e| {
        MountFailure::other(t!("err-start-filesystem", error = format!("{e:?}")).to_string())
    })?;

    on_mounted();
    crate::diag::log_info(&t!("log-mounted", drive = drive).to_string());
    loop {
        std::thread::park();
    }
}

#[cfg(test)]
mod tests {
    use super::{DavItem, file_info_with_size, sanitize_volume_label};

    #[test]
    fn volume_label_follows_windows_constraints() {
        assert_eq!(sanitize_volume_label("DSM"), "DSM");
        assert_eq!(sanitize_volume_label("  DSM  "), "DSM");
        assert_eq!(sanitize_volume_label("D:S/M\\*?\"<>|"), "DSM");
        assert_eq!(sanitize_volume_label("a\nb\tc"), "abc");
        assert_eq!(sanitize_volume_label(""), "WebDAV");
        assert_eq!(sanitize_volume_label("  :*?  "), "WebDAV");
    }

    #[test]
    fn volume_label_truncates_by_utf16_units() {
        assert_eq!(sanitize_volume_label(&"A".repeat(40)), "A".repeat(32));
        // One emoji occupies two UTF-16 units; 16 of them fit exactly.
        let label = sanitize_volume_label(&"😀".repeat(20));
        assert_eq!(label.encode_utf16().count(), 32);
        assert_eq!(label.chars().count(), 16);
    }

    #[test]
    fn file_info_populates_timestamps_from_getlastmodified() {
        let item = DavItem {
            path: "/report.txt".into(),
            name: "report.txt".into(),
            is_dir: false,
            size: Some(42),
            modified: Some("Sun, 06 Nov 1994 08:49:37 GMT".into()),
            content_type: None,
            etag: None,
        };
        let info = file_info_with_size(&item, 42);
        // 1994-11-06 08:49:37 UTC in FILETIME (100ns since 1601).
        let expected = 124_285_853_770_000_000;
        assert_eq!(info.creation_time, expected);
        assert_eq!(info.last_access_time, expected);
        assert_eq!(info.last_write_time, expected);
        assert_eq!(info.change_time, expected);
    }

    #[test]
    fn file_info_without_modified_time_keeps_zero_timestamps() {
        let item = DavItem {
            path: "/new.txt".into(),
            name: "new.txt".into(),
            is_dir: false,
            size: Some(0),
            modified: None,
            content_type: None,
            etag: None,
        };
        let info = file_info_with_size(&item, 0);
        assert_eq!(info.creation_time, 0);
        assert_eq!(info.last_write_time, 0);
    }
}
