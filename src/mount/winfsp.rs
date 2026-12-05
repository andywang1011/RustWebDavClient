//! Minimal read-only WinFsp backend. Directory metadata comes from PROPFIND
//! and file reads are served with ranged GET requests; no temp files are used.

use std::collections::HashMap;
use std::ffi::{OsStr, c_void};
use std::io::Write;
use std::os::windows::ffi::OsStrExt;
use std::sync::{Arc, RwLock};

use ::winfsp::FspError;
use ::winfsp::filesystem::{
    DirBuffer, DirInfo, DirMarker, FileInfo, FileSecurity, FileSystemContext, OpenFileInfo,
    VolumeInfo, WideNameInfo,
};
use ::winfsp::host::{CoarseGuard, FileSystemHost, VolumeParams};
use ::winfsp::{Result, U16CStr};
use windows::Win32::Foundation::{
    STATUS_ACCESS_DENIED, STATUS_END_OF_FILE, STATUS_INVALID_DEVICE_REQUEST,
    STATUS_IO_DEVICE_ERROR, STATUS_NOT_A_DIRECTORY, STATUS_OBJECT_NAME_NOT_FOUND,
};

use crate::webdav::{
    ConnectionProfile, DavClient, DavError, DavItem, file_name, normalize, parent,
};

const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x0000_0010;
const FILE_ATTRIBUTE_ARCHIVE: u32 = 0x0000_0020;

fn ntstatus(status: windows::Win32::Foundation::NTSTATUS) -> FspError {
    FspError::NTSTATUS(status.0)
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

fn file_info_for(item: &DavItem) -> FileInfo {
    let size = if item.is_dir {
        0
    } else {
        item.size.unwrap_or(0)
    };
    FileInfo {
        file_attributes: if item.is_dir {
            FILE_ATTRIBUTE_DIRECTORY
        } else {
            FILE_ATTRIBUTE_ARCHIVE
        },
        allocation_size: size,
        file_size: size,
        index_number: hash_path(&item.path),
        ..Default::default()
    }
}

struct Handle {
    path: String,
    is_dir: bool,
    dir_buffer: Option<DirBuffer>,
}

struct DavFs {
    client: Arc<DavClient>,
    cache: RwLock<HashMap<String, Vec<DavItem>>>,
}

impl DavFs {
    fn new(client: Arc<DavClient>) -> Self {
        Self {
            client,
            cache: RwLock::new(HashMap::new()),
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
        _granted_access: u32,
        file_info: &mut OpenFileInfo,
    ) -> Result<Self::FileContext> {
        let path = win_to_dav(file_name);
        let item = self.lookup(&path)?;
        *file_info.as_mut() = file_info_for(&item);
        if !item.is_dir {
            let wide: Vec<u16> = OsStr::new(&item.name).encode_wide().collect();
            file_info.set_normalized_name(&wide, Some(b'\\' as u16));
        }
        Ok(Handle {
            path,
            is_dir: item.is_dir,
            dir_buffer: if item.is_dir {
                Some(DirBuffer::new())
            } else {
                None
            },
        })
    }

    fn close(&self, _context: Self::FileContext) {}

    fn get_file_info(&self, context: &Self::FileContext, file_info: &mut FileInfo) -> Result<()> {
        *file_info = file_info_for(&self.lookup(&context.path)?);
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
        let items = self.list(&context.path)?;
        let buffer_handle = context
            .dir_buffer
            .as_ref()
            .ok_or_else(|| ntstatus(STATUS_INVALID_DEVICE_REQUEST))?;
        let lock = buffer_handle.acquire(marker.is_none(), Some(items.len() as u32 + 2))?;

        let mut entry: DirInfo<255> = DirInfo::new();
        entry.reset();
        *entry.file_info_mut() = file_info_for(&self.lookup(&context.path)?);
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
        let size = self.lookup(&context.path)?.size.unwrap_or(0);
        if offset >= size || buffer.is_empty() {
            return Err(ntstatus(STATUS_END_OF_FILE));
        }
        let len = (buffer.len() as u64).min(size - offset) as usize;
        let mut writer = SliceWriter {
            buffer: &mut buffer[..len],
        };
        let read = self
            .client
            .download_range_to(&context.path, offset, len as u64, &mut writer)
            .map_err(map_dav_error)?;
        Ok(read as u32)
    }

    fn get_volume_info(&self, out_volume_info: &mut VolumeInfo) -> Result<()> {
        out_volume_info.total_size = 1 << 40;
        out_volume_info.free_size = 1 << 40;
        out_volume_info.set_volume_label("WebDAV");
        Ok(())
    }
}

struct SliceWriter<'a> {
    buffer: &'a mut [u8],
}

impl Write for SliceWriter<'_> {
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
pub fn mount(profile: &ConnectionProfile, drive: &str) -> std::result::Result<(), String> {
    let _init = ::winfsp::winfsp_init_or_die();
    let client = Arc::new(DavClient::connect(profile).map_err(|e| e.to_string())?);
    client
        .list("/", 1)
        .map_err(|e| format!("连接服务器失败：{e}"))?;

    let mut params = VolumeParams::new();
    params
        .filesystem_name("WebDAV")
        .file_info_timeout(1000)
        .dir_info_timeout(1000);

    let mut host: FileSystemHost<DavFs, CoarseGuard> =
        FileSystemHost::new(params, DavFs::new(client))
            .map_err(|e| format!("创建文件系统失败：{e:?}"))?;
    host.mount(drive.to_owned())
        .map_err(|e| format!("挂载 {drive} 失败：{e:?}"))?;
    FileSystemHost::<DavFs, CoarseGuard>::start(&mut host)
        .map_err(|e| format!("启动文件系统失败：{e:?}"))?;

    eprintln!("WebDAV 已挂载为 {drive}；按 Ctrl+C 或关闭进程即卸载。");
    loop {
        std::thread::park();
    }
}
