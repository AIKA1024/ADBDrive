//! Dokan 回调实现：把 Windows 文件系统语义翻译成对 Android 设备的 ADB 操作。
//! 所有回调都在 Dokan 的线程池里同步执行，socket 超时保证设备离线时快速返回。

use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use super::dokan::*;
use crate::adb::sync::{parent_path, RecvStream};
use crate::adb::{quote, AdbEntry, AdbError, AdbErrorKind, DiskSpace, WildcardMatcher};
use crate::fs::AdbFileSystem;
use crate::log::AppLog;
use crate::paths;

// ===== NTSTATUS =====

pub const STATUS_SUCCESS: i32 = 0;
pub const STATUS_UNSUCCESSFUL: i32 = 0xC000_0001u32 as i32;
pub const STATUS_NOT_IMPLEMENTED: i32 = 0xC000_0002u32 as i32;
pub const STATUS_INVALID_HANDLE: i32 = 0xC000_0008u32 as i32;
pub const STATUS_ACCESS_DENIED: i32 = 0xC000_0022u32 as i32;
pub const STATUS_OBJECT_NAME_NOT_FOUND: i32 = 0xC000_0034u32 as i32;
pub const STATUS_OBJECT_NAME_COLLISION: i32 = 0xC000_0035u32 as i32;
pub const STATUS_OBJECT_PATH_NOT_FOUND: i32 = 0xC000_003Au32 as i32;
pub const STATUS_DISK_FULL: i32 = 0xC000_007Fu32 as i32;
pub const STATUS_MEDIA_WRITE_PROTECTED: i32 = 0xC000_00A2u32 as i32;
pub const STATUS_DEVICE_NOT_READY: i32 = 0xC000_00A3u32 as i32;
pub const STATUS_IO_TIMEOUT: i32 = 0xC000_00B5u32 as i32;
pub const STATUS_DIRECTORY_NOT_EMPTY: i32 = 0xC000_0101u32 as i32;
pub const STATUS_NOT_A_DIRECTORY: i32 = 0xC000_0103u32 as i32;

const FILE_ATTRIBUTE_READONLY: u32 = 0x1;
const FILE_ATTRIBUTE_HIDDEN: u32 = 0x2;
const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;
const FILE_ATTRIBUTE_NORMAL: u32 = 0x80;

const FILE_WRITE_DATA: u32 = 0x2;
const FILE_APPEND_DATA: u32 = 0x4;
const GENERIC_ALL: u32 = 0x1000_0000;
const GENERIC_WRITE: u32 = 0x4000_0000;

// std::io::FileMode 的数值
const MODE_CREATE_NEW: u32 = 1;
const MODE_CREATE: u32 = 2;
const MODE_OPEN: u32 = 3;
const MODE_TRUNCATE: u32 = 5;
const MODE_APPEND: u32 = 6;

pub fn nt_status_from_kind(kind: AdbErrorKind) -> i32 {
    match kind {
        AdbErrorKind::PathNotFound => STATUS_OBJECT_PATH_NOT_FOUND,
        AdbErrorKind::PermissionDenied => STATUS_ACCESS_DENIED,
        AdbErrorKind::ReadOnly => STATUS_MEDIA_WRITE_PROTECTED,
        AdbErrorKind::Unauthorized => STATUS_ACCESS_DENIED,
        AdbErrorKind::NotADirectory => STATUS_NOT_A_DIRECTORY,
        AdbErrorKind::AlreadyExists => STATUS_OBJECT_NAME_COLLISION,
        AdbErrorKind::DirectoryNotEmpty => STATUS_DIRECTORY_NOT_EMPTY,
        AdbErrorKind::DiskFull => STATUS_DISK_FULL,
        AdbErrorKind::ServerUnavailable
        | AdbErrorKind::ConnectionFailed
        | AdbErrorKind::Offline
        | AdbErrorKind::DeviceNotFound => STATUS_DEVICE_NOT_READY,
        AdbErrorKind::Timeout | AdbErrorKind::Cancelled => STATUS_IO_TIMEOUT,
        AdbErrorKind::ProtocolError | AdbErrorKind::IoError | AdbErrorKind::Unknown => STATUS_UNSUCCESSFUL,
    }
}

// ===== 并发闸门 =====

struct Semaphore {
    state: Mutex<usize>,
    cv: Condvar,
}

impl Semaphore {
    fn new(permits: usize) -> Self {
        Self {
            state: Mutex::new(permits),
            cv: Condvar::new(),
        }
    }

    fn acquire(&self, timeout: Duration) -> bool {
        let mut count = match self.state.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        let deadline = Instant::now() + timeout;
        while *count == 0 {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return false;
            }
            let (guard, result) = match self.cv.wait_timeout(count, remaining) {
                Ok(pair) => pair,
                Err(poison) => poison.into_inner(),
            };
            count = guard;
            if result.timed_out() && *count == 0 {
                return false;
            }
        }
        *count -= 1;
        true
    }

    fn release(&self) {
        let mut count = match self.state.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        *count += 1;
        self.cv.notify_one();
    }
}

// ===== 挂载上下文 =====

pub struct OpsContext {
    fs: Arc<AdbFileSystem>,
    log: Arc<AppLog>,
    label: String,
    concurrency: Semaphore,
    op_count: AtomicU64,
}

impl OpsContext {
    pub fn new(fs: Arc<AdbFileSystem>, log: Arc<AppLog>, label: String) -> Self {
        Self {
            fs,
            log,
            label,
            concurrency: Semaphore::new(16),
            op_count: AtomicU64::new(0),
        }
    }

    pub fn label(&self) -> &str {
        &self.label
    }

    pub fn file_system(&self) -> &Arc<AdbFileSystem> {
        &self.fs
    }

    pub fn operation_count(&self) -> u64 {
        self.op_count.load(Ordering::Relaxed)
    }
}

// ===== 打开的句柄 =====

struct HandleInner {
    base_length: i64,
    base_missing: bool,
    truncated: bool,
    write_to_end: bool,
    temp_path: Option<PathBuf>,
    temp_stream: Option<File>,
    write_length: i64,
    dirty: bool,
    read_stream: Option<RecvStream>,
    read_position: i64,
    materialized: bool,
}

pub struct OpenHandle {
    device_path: String,
    is_directory: bool,
    access: u32,
    inner: Mutex<HandleInner>,
}

impl OpenHandle {
    fn wants_write(&self) -> bool {
        (self.access & (FILE_WRITE_DATA | FILE_APPEND_DATA)) != 0
            || (self.access & GENERIC_WRITE) != 0
            || (self.access & GENERIC_ALL) != 0
    }

    fn needs_base_content(&self, inner: &HandleInner) -> bool {
        !inner.base_missing && !inner.truncated
    }

    /// 确保写缓冲已就绪（必要时先把远端文件下载下来）。调用方需持有 inner 锁。
    fn ensure_writable(&self, inner: &mut HandleInner, fs: &AdbFileSystem) -> Result<(), AdbError> {
        if inner.temp_stream.is_some() {
            return Ok(());
        }

        let temp_path = match &inner.temp_path {
            Some(p) => p.clone(),
            None => {
                let dir = paths::cache_dir().join("write");
                let file = dir.join(format!("{}.tmp", unique_token()));
                inner.temp_path = Some(file.clone());
                file
            }
        };
        if let Some(parent) = temp_path.parent() {
            std::fs::create_dir_all(parent).map_err(AdbError::from)?;
        }
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&temp_path)
            .map_err(AdbError::from)?;
        inner.temp_stream = Some(file);

        if self.needs_base_content(inner) && !inner.materialized && inner.base_length > 0 {
            let mut remote = fs.open_read(&self.device_path, inner.base_length)?;
            let temp = inner.temp_stream.as_mut().unwrap();
            let mut buffer = vec![0u8; 128 * 1024];
            loop {
                let read = remote.read(&mut buffer).map_err(map_read_error)?;
                if read == 0 {
                    break;
                }
                temp.write_all(&buffer[..read]).map_err(AdbError::from)?;
            }
            inner.write_length = temp.metadata().map(|m| m.len() as i64).unwrap_or(0);
        } else {
            inner.write_length = 0;
        }
        inner.materialized = true;
        Ok(())
    }

    fn read_at(
        &self,
        inner: &mut HandleInner,
        fs: &AdbFileSystem,
        offset: i64,
        buffer: &mut [u8],
    ) -> Result<usize, AdbError> {
        if inner.temp_stream.is_some() {
            self.ensure_writable(inner, fs)?;
            let temp = inner.temp_stream.as_mut().unwrap();
            let length = temp.metadata().map(|m| m.len() as i64).unwrap_or(0);
            if offset >= length {
                return Ok(0);
            }
            temp.seek(SeekFrom::Start(offset.max(0) as u64))
                .map_err(AdbError::from)?;
            let n = temp.read(buffer).map_err(AdbError::from)?;
            return Ok(n);
        }

        if inner.read_stream.is_none() || offset < inner.read_position {
            inner.read_stream = None;
            inner.read_stream = Some(fs.open_read(&self.device_path, inner.base_length)?);
            inner.read_position = 0;
        }

        // adb 的 RECV 只能顺序读，需要向前定位时丢弃数据。
        if offset > inner.read_position {
            let mut scratch = vec![0u8; 128 * 1024];
            while inner.read_position < offset {
                let want = ((offset - inner.read_position) as usize).min(scratch.len());
                let read = inner
                    .read_stream
                    .as_mut()
                    .unwrap()
                    .read(&mut scratch[..want])
                    .map_err(map_read_error)?;
                if read == 0 {
                    break;
                }
                inner.read_position += read as i64;
            }
        }

        if offset != inner.read_position {
            return Ok(0);
        }

        let n = inner
            .read_stream
            .as_mut()
            .unwrap()
            .read(buffer)
            .map_err(map_read_error)?;
        inner.read_position += n as i64;
        Ok(n)
    }

    fn write_at(
        &self,
        inner: &mut HandleInner,
        fs: &AdbFileSystem,
        offset: i64,
        data: &[u8],
    ) -> Result<usize, AdbError> {
        self.ensure_writable(inner, fs)?;
        let position = if inner.write_to_end { inner.write_length } else { offset.max(0) };
        let temp = inner.temp_stream.as_mut().unwrap();
        temp.seek(SeekFrom::Start(position as u64))
            .map_err(AdbError::from)?;
        temp.write_all(data).map_err(AdbError::from)?;
        inner.write_length = inner.write_length.max(position + data.len() as i64);
        inner.dirty = true;
        Ok(data.len())
    }
}

impl Drop for OpenHandle {
    fn drop(&mut self) {
        let inner = self.inner.get_mut().unwrap_or_else(|p| p.into_inner());
        inner.read_stream = None;
        inner.temp_stream = None;
        if let Some(path) = inner.temp_path.take() {
            let _ = std::fs::remove_file(path);
        }
    }
}

fn unique_token() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("{:x}-{:x}-{:x}", std::process::id(), nanos, n)
}

fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn map_read_error(e: std::io::Error) -> AdbError {
    if let Some(inner) = e.get_ref() {
        if let Some(adb) = inner.downcast_ref::<AdbError>() {
            return adb.clone();
        }
    }
    AdbError::from(e)
}

// ===== 通用错误 / 并发处理入口 =====

fn run(
    ctx: &OpsContext,
    operation: &str,
    path: &str,
    body: impl FnOnce() -> Result<i32, AdbError>,
) -> i32 {
    ctx.op_count.fetch_add(1, Ordering::Relaxed);
    if !ctx.concurrency.acquire(Duration::from_secs(30)) {
        ctx.log
            .warn("挂载", format!("{operation} 并发过高，主动拒绝: {path}"));
        return STATUS_DEVICE_NOT_READY;
    }

    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(body));
    let status = match result {
        Ok(Ok(status)) => {
            if status != STATUS_SUCCESS && status != STATUS_NOT_IMPLEMENTED {
                ctx.log.debug("挂载", format!("{operation} {path} => 0x{:08X}", status as u32));
            }
            status
        }
        Ok(Err(ex)) => {
            let status = nt_status_from_kind(ex.kind);
            if matches!(
                ex.kind,
                AdbErrorKind::Offline
                    | AdbErrorKind::ServerUnavailable
                    | AdbErrorKind::DeviceNotFound
                    | AdbErrorKind::ConnectionFailed
            ) {
                ctx.log
                    .warn("挂载", format!("{operation} 设备不可用: {path} ({})", ex.message));
            } else {
                ctx.log.debug(
                    "挂载",
                    format!("{operation} 失败: {path} => {:?} {}", ex.kind, ex.message),
                );
            }
            status
        }
        Err(_) => {
            ctx.log.error("挂载", format!("{operation} 异常（panic）: {path}"));
            STATUS_UNSUCCESSFUL
        }
    };

    ctx.concurrency.release();
    status
}

fn push_locked(ctx: &OpsContext, handle: &OpenHandle, inner: &mut HandleInner) -> Result<(), AdbError> {
    if !inner.dirty || inner.temp_stream.is_none() {
        return Ok(());
    }
    let result = (|| -> Result<(), AdbError> {
        let temp = inner.temp_stream.as_mut().unwrap();
        temp.flush().map_err(AdbError::from)?;
        temp.seek(SeekFrom::Start(0)).map_err(AdbError::from)?;
        ctx.fs.push(&handle.device_path, temp, Some(now_unix()))?;
        Ok(())
    })();
    match result {
        Ok(()) => {
            inner.dirty = false;
            inner.base_length = inner.write_length;
            inner.base_missing = false;
            inner.truncated = false;
            Ok(())
        }
        Err(ex) => {
            // 数据已经完整落在本地临时文件里，失败后仍可重试，不能直接丢掉。
            let temp = inner
                .temp_path
                .as_ref()
                .map(|p| p.display().to_string())
                .unwrap_or_default();
            ctx.log.error(
                "挂载",
                format!(
                    "写入设备失败 {}: {}（本地副本: {}）",
                    handle.device_path, ex.message, temp
                ),
            );
            Err(ex)
        }
    }
}

// ===== 指针与字符串辅助 =====

unsafe fn wide_to_string(ptr: *const u16) -> String {
    if ptr.is_null() {
        return String::new();
    }
    let mut len = 0usize;
    while unsafe { *ptr.add(len) } != 0 {
        len += 1;
    }
    String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(ptr, len) })
}

unsafe fn write_wide(buffer: *mut u16, buffer_size_chars: u32, text: &str) {
    if buffer.is_null() || buffer_size_chars == 0 {
        return;
    }
    let wide: Vec<u16> = text.encode_utf16().collect();
    let size = buffer_size_chars as usize;
    let count = wide.len().min(size - 1);
    unsafe {
        std::ptr::copy_nonoverlapping(wide.as_ptr(), buffer, count);
        *buffer.add(count) = 0;
    }
}

unsafe fn context<'a>(info: *mut DokanFileInfo) -> Option<&'a OpsContext> {
    if info.is_null() {
        return None;
    }
    let options = unsafe { (*info).dokan_options };
    if options.is_null() {
        return None;
    }
    let ptr = unsafe { (*options).global_context } as *const OpsContext;
    if ptr.is_null() {
        None
    } else {
        Some(unsafe { &*ptr })
    }
}

unsafe fn take_handle(info: *mut DokanFileInfo) -> Option<Box<OpenHandle>> {
    if info.is_null() {
        return None;
    }
    let ptr = unsafe { (*info).context } as *mut OpenHandle;
    if ptr.is_null() {
        return None;
    }
    unsafe { (*info).context = 0 };
    Some(unsafe { Box::from_raw(ptr) })
}

unsafe fn peek_handle<'a>(info: *mut DokanFileInfo) -> Option<&'a OpenHandle> {
    if info.is_null() {
        return None;
    }
    let ptr = unsafe { (*info).context } as *const OpenHandle;
    if ptr.is_null() {
        None
    } else {
        Some(unsafe { &*ptr })
    }
}

fn attributes_of(entry: &AdbEntry) -> u32 {
    let mut attributes = if entry.is_directory {
        FILE_ATTRIBUTE_DIRECTORY
    } else {
        FILE_ATTRIBUTE_NORMAL
    };
    if entry.is_hidden() {
        attributes |= FILE_ATTRIBUTE_HIDDEN;
    }
    if !entry.is_directory && !entry.is_writable() {
        attributes |= FILE_ATTRIBUTE_READONLY;
    }
    attributes
}

fn to_find_data(entry: &AdbEntry, display_name: &str) -> Win32FindDataW {
    let mut data = Win32FindDataW::default();
    data.dw_file_attributes = attributes_of(entry);
    let time = FileTime::from_unix_seconds(entry.modified);
    data.ft_creation_time = time;
    data.ft_last_access_time = time;
    data.ft_last_write_time = time;
    let size = if entry.is_directory { 0 } else { entry.size.max(0) as u64 };
    data.n_file_size_high = (size >> 32) as u32;
    data.n_file_size_low = (size & 0xFFFF_FFFF) as u32;
    let wide: Vec<u16> = display_name.encode_utf16().take(259).collect();
    data.c_file_name[..wide.len()].copy_from_slice(&wide);
    data
}

fn fill_by_handle(buffer: &mut ByHandleFileInformation, entry: Option<&AdbEntry>, length: i64, modified: i64) {
    if let Some(entry) = entry {
        buffer.dw_file_attributes = attributes_of(entry);
        let time = FileTime::from_unix_seconds(entry.modified);
        buffer.ft_creation_time = time;
        buffer.ft_last_access_time = time;
        buffer.ft_last_write_time = time;
        let size = if entry.is_directory { 0 } else { entry.size.max(0) as u64 };
        buffer.n_file_size_high = (size >> 32) as u32;
        buffer.n_file_size_low = (size & 0xFFFF_FFFF) as u32;
    } else {
        let time = FileTime::from_unix_seconds(modified);
        buffer.dw_file_attributes = FILE_ATTRIBUTE_NORMAL;
        buffer.ft_creation_time = time;
        buffer.ft_last_access_time = time;
        buffer.ft_last_write_time = time;
        let size = length.max(0) as u64;
        buffer.n_file_size_high = (size >> 32) as u32;
        buffer.n_file_size_low = (size & 0xFFFF_FFFF) as u32;
    }
    buffer.n_number_of_links = 1;
}

// ===== 各回调 =====

unsafe extern "system" fn zw_create_file(
    file_name: *const u16,
    _security_context: *mut std::ffi::c_void,
    desired_access: u32,
    file_attributes: u32,
    _share_access: u32,
    create_disposition: u32,
    create_options: u32,
    info: *mut DokanFileInfo,
) -> i32 {
    let name = unsafe { wide_to_string(file_name) };
    let Some(ctx) = (unsafe { context(info) }) else {
        return STATUS_UNSUCCESSFUL;
    };
    run(ctx, "CreateFile", &name, || {
        let (access, _flags, disposition) =
            map_create_flags(desired_access, file_attributes, create_options, create_disposition);
        create_file_core(ctx, &name, access, disposition, info)
    })
}

fn create_file_core(
    ctx: &OpsContext,
    file_name: &str,
    access: u32,
    disposition: u32,
    info: *mut DokanFileInfo,
) -> Result<i32, AdbError> {
    let device_path = ctx.fs.mapper().to_device_path(file_name)?;
    let is_directory_request = unsafe { (*info).is_directory != 0 } || ctx.fs.mapper().is_root_path(file_name);
    if is_directory_request {
        return create_directory_core(ctx, &device_path, disposition, info);
    }

    let entry = ctx.fs.stat(&device_path, false)?;
    if let Some(existing) = &entry {
        if existing.is_directory {
            // 关键：Win32 的权限位对目录有第二套含义 ——
            // FILE_READ_DATA 就是 FILE_LIST_DIRECTORY。资源管理器打开文件夹时发的正是它，
            // 绝不能按"要读写数据"拒绝，否则整个盘符下所有目录都会打不开。
            // 目录的数据通道由句柄的 IsDirectory 在读写回调里拦截，这里一律放行。
            unsafe {
                (*info).is_directory = 1;
            }
            return Ok(STATUS_SUCCESS);
        }
    }

    let exists = entry.is_some();
    if !exists {
        if disposition == MODE_OPEN || disposition == MODE_TRUNCATE {
            return Ok(STATUS_OBJECT_NAME_NOT_FOUND);
        }
        let parent = parent_path(&device_path);
        let parent_entry = ctx.fs.stat(&parent, false)?;
        if !matches!(&parent_entry, Some(p) if p.is_directory) {
            return Ok(STATUS_OBJECT_PATH_NOT_FOUND);
        }
        // 立刻在设备上落一个空文件：
        // 1) 只读文件系统（/、/system、未 remount 的分区）在这里就报错，资源管理器能收到
        //    「介质受写保护」，而不是等句柄关闭写回时才失败；
        // 2) 也符合 Windows「新建即产生空文件」的语义。
        ctx.fs.create_file(&device_path)?;
    } else if disposition == MODE_CREATE_NEW {
        return Ok(STATUS_OBJECT_NAME_COLLISION);
    }

    let base_length = entry.as_ref().map(|e| e.size).unwrap_or(0);
    let write_to_end = unsafe { (*info).write_to_end_of_file != 0 } || disposition == MODE_APPEND;
    let truncated = exists && (disposition == MODE_CREATE || disposition == MODE_TRUNCATE);
    let handle = OpenHandle {
        device_path,
        is_directory: false,
        access,
        inner: Mutex::new(HandleInner {
            base_length,
            base_missing: !exists,
            truncated,
            write_to_end,
            temp_path: None,
            temp_stream: None,
            write_length: base_length,
            dirty: false,
            read_stream: None,
            read_position: 0,
            materialized: false,
        }),
    };
    unsafe {
        (*info).context = Box::into_raw(Box::new(handle)) as u64;
    }
    Ok(STATUS_SUCCESS)
}

fn create_directory_core(
    ctx: &OpsContext,
    device_path: &str,
    disposition: u32,
    info: *mut DokanFileInfo,
) -> Result<i32, AdbError> {
    unsafe {
        (*info).is_directory = 1;
    }
    if ctx.fs.is_root(device_path) {
        return Ok(STATUS_SUCCESS);
    }
    let entry = ctx.fs.stat(device_path, false)?;
    if let Some(existing) = &entry {
        if existing.is_directory {
            return Ok(if disposition == MODE_CREATE_NEW {
                STATUS_OBJECT_NAME_COLLISION
            } else {
                STATUS_SUCCESS
            });
        }
    }
    if entry.is_some() {
        // 目标是文件却要求以目录方式打开。
        return Ok(if disposition == MODE_CREATE_NEW {
            STATUS_OBJECT_NAME_COLLISION
        } else {
            STATUS_NOT_A_DIRECTORY
        });
    }
    if disposition == MODE_OPEN || disposition == MODE_TRUNCATE {
        return Ok(STATUS_OBJECT_PATH_NOT_FOUND);
    }
    let parent = parent_path(device_path);
    if !ctx.fs.is_root(&parent) {
        let parent_entry = ctx.fs.stat(&parent, false)?;
        if !matches!(&parent_entry, Some(p) if p.is_directory) {
            return Ok(STATUS_OBJECT_PATH_NOT_FOUND);
        }
    }
    ctx.fs.create_directory(device_path)?;
    Ok(STATUS_SUCCESS)
}

unsafe extern "system" fn read_file(
    file_name: *const u16,
    buffer: *mut std::ffi::c_void,
    buffer_length: u32,
    read_length: *mut u32,
    offset: i64,
    info: *mut DokanFileInfo,
) -> i32 {
    let name = unsafe { wide_to_string(file_name) };
    if read_length.is_null() {
        return STATUS_UNSUCCESSFUL;
    }
    unsafe {
        *read_length = 0;
    }
    let Some(ctx) = (unsafe { context(info) }) else {
        return STATUS_UNSUCCESSFUL;
    };
    let Some(handle) = (unsafe { peek_handle(info) }) else {
        return STATUS_INVALID_HANDLE;
    };

    let mut transferred: u32 = 0;
    let status = run(ctx, "ReadFile", &name, || {
        let mut inner = match handle.inner.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        let data = if buffer.is_null() || buffer_length == 0 {
            &mut [][..]
        } else {
            unsafe { std::slice::from_raw_parts_mut(buffer as *mut u8, buffer_length as usize) }
        };
        let n = handle.read_at(&mut inner, &ctx.fs, offset, data)?;
        transferred = n as u32;
        Ok(STATUS_SUCCESS)
    });
    if status == STATUS_SUCCESS {
        unsafe {
            *read_length = transferred;
        }
    }
    status
}

unsafe extern "system" fn write_file(
    file_name: *const u16,
    buffer: *const std::ffi::c_void,
    bytes_to_write: u32,
    bytes_written: *mut u32,
    offset: i64,
    info: *mut DokanFileInfo,
) -> i32 {
    let name = unsafe { wide_to_string(file_name) };
    if bytes_written.is_null() {
        return STATUS_UNSUCCESSFUL;
    }
    unsafe {
        *bytes_written = 0;
    }
    let Some(ctx) = (unsafe { context(info) }) else {
        return STATUS_UNSUCCESSFUL;
    };
    let Some(handle) = (unsafe { peek_handle(info) }) else {
        return STATUS_INVALID_HANDLE;
    };
    if !handle.wants_write() && !handle.inner.lock().map(|i| i.write_to_end).unwrap_or(false) {
        return STATUS_ACCESS_DENIED;
    }

    let mut written: u32 = 0;
    let status = run(ctx, "WriteFile", &name, || {
        let mut inner = match handle.inner.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        let data = if buffer.is_null() || bytes_to_write == 0 {
            &[][..]
        } else {
            unsafe { std::slice::from_raw_parts(buffer as *const u8, bytes_to_write as usize) }
        };
        let n = handle.write_at(&mut inner, &ctx.fs, offset, data)?;
        written = n as u32;
        Ok(STATUS_SUCCESS)
    });
    if status == STATUS_SUCCESS {
        unsafe {
            *bytes_written = written;
        }
    }
    status
}

unsafe extern "system" fn flush_file_buffers(file_name: *const u16, info: *mut DokanFileInfo) -> i32 {
    let name = unsafe { wide_to_string(file_name) };
    let Some(ctx) = (unsafe { context(info) }) else {
        return STATUS_UNSUCCESSFUL;
    };
    let Some(handle) = (unsafe { peek_handle(info) }) else {
        return STATUS_SUCCESS;
    };
    let dirty = handle.inner.lock().map(|i| i.dirty).unwrap_or(false);
    if !dirty {
        return STATUS_SUCCESS;
    }
    run(ctx, "Flush", &name, || {
        let mut inner = match handle.inner.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        push_locked(ctx, handle, &mut inner)?;
        Ok(STATUS_SUCCESS)
    })
}

unsafe extern "system" fn set_end_of_file(file_name: *const u16, length: i64, info: *mut DokanFileInfo) -> i32 {
    let name = unsafe { wide_to_string(file_name) };
    let Some(ctx) = (unsafe { context(info) }) else {
        return STATUS_UNSUCCESSFUL;
    };
    let Some(handle) = (unsafe { peek_handle(info) }) else {
        return STATUS_NOT_IMPLEMENTED;
    };
    run(ctx, "SetEndOfFile", &name, || {
        let mut inner = match handle.inner.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        handle.ensure_writable(&mut inner, &ctx.fs)?;
        let temp = inner.temp_stream.as_ref().unwrap();
        temp.set_len(length.max(0) as u64).map_err(AdbError::from)?;
        inner.write_length = length;
        inner.dirty = true;
        Ok(STATUS_SUCCESS)
    })
}

unsafe extern "system" fn set_allocation_size(_file_name: *const u16, _length: i64, _info: *mut DokanFileInfo) -> i32 {
    STATUS_SUCCESS
}

unsafe extern "system" fn get_file_information(
    file_name: *const u16,
    buffer: *mut ByHandleFileInformation,
    info: *mut DokanFileInfo,
) -> i32 {
    let name = unsafe { wide_to_string(file_name) };
    if buffer.is_null() {
        return STATUS_UNSUCCESSFUL;
    }
    unsafe {
        std::ptr::write_bytes(buffer, 0, 1);
    }
    let Some(ctx) = (unsafe { context(info) }) else {
        return STATUS_UNSUCCESSFUL;
    };
    let device_path = match ctx.fs.mapper().to_device_path(&name) {
        Ok(p) => p,
        Err(_) => return STATUS_OBJECT_PATH_NOT_FOUND,
    };
    let mut result = ByHandleFileInformation::default();
    let status = run(ctx, "GetFileInformation", &name, || {
        if let Some(handle) = unsafe { peek_handle(info) } {
            let inner = match handle.inner.lock() {
                Ok(g) => g,
                Err(p) => p.into_inner(),
            };
            if inner.write_length > 0 && inner.dirty {
                fill_by_handle(&mut result, None, inner.write_length, now_unix());
                return Ok(STATUS_SUCCESS);
            }
        }
        let entry = ctx.fs.stat(&device_path, false)?;
        let Some(entry) = entry else {
            return Ok(STATUS_OBJECT_NAME_NOT_FOUND);
        };
        fill_by_handle(&mut result, Some(&entry), entry.size, entry.modified);
        Ok(STATUS_SUCCESS)
    });
    if status == STATUS_SUCCESS {
        unsafe {
            *buffer = result;
        }
    }
    status
}

unsafe extern "system" fn find_files(
    file_name: *const u16,
    fill_find_data: PFillFindData,
    info: *mut DokanFileInfo,
) -> i32 {
    find_files_core(file_name, std::ptr::null(), fill_find_data, info)
}

unsafe extern "system" fn find_files_with_pattern(
    file_name: *const u16,
    search_pattern: *const u16,
    fill_find_data: PFillFindData,
    info: *mut DokanFileInfo,
) -> i32 {
    find_files_core(file_name, search_pattern, fill_find_data, info)
}

fn find_files_core(
    file_name: *const u16,
    search_pattern: *const u16,
    fill_find_data: PFillFindData,
    info: *mut DokanFileInfo,
) -> i32 {
    let name = unsafe { wide_to_string(file_name) };
    let pattern = if search_pattern.is_null() {
        None
    } else {
        Some(unsafe { wide_to_string(search_pattern) })
    };
    let Some(ctx) = (unsafe { context(info) }) else {
        return STATUS_UNSUCCESSFUL;
    };
    let device_path = match ctx.fs.mapper().to_device_path(&name) {
        Ok(p) => p,
        Err(_) => return STATUS_OBJECT_PATH_NOT_FOUND,
    };
    run(ctx, "FindFiles", &name, || {
        let entries = ctx.fs.list(&device_path, false)?;
        // 不能返回 "." 和 ".."：Dokan 驱动按 NT 语义自行填充这两项，
        // 用户态再返回一遍会让资源管理器把它们当成真实子项。
        for entry in &entries {
            // adbd 的 LIS2 会把 "." / ".." 也列出来；Dokan 驱动会按 NT 语义自行填充这两项，
            // 用户态再返回一遍会让资源管理器把它们当成真实子项。
            if entry.name == "." || entry.name == ".." {
                continue;
            }
            if let Some(pattern) = pattern.as_deref() {
                if !WildcardMatcher::is_match(pattern, &entry.name) {
                    continue;
                }
            }
            let mut data = to_find_data(entry, &entry.name);
            let _ = unsafe { fill_find_data(&mut data, info) };
        }
        Ok(STATUS_SUCCESS)
    })
}

unsafe extern "system" fn delete_file(file_name: *const u16, info: *mut DokanFileInfo) -> i32 {
    let name = unsafe { wide_to_string(file_name) };
    let Some(ctx) = (unsafe { context(info) }) else {
        return STATUS_UNSUCCESSFUL;
    };
    let device_path = match ctx.fs.mapper().to_device_path(&name) {
        Ok(p) => p,
        Err(_) => return STATUS_OBJECT_PATH_NOT_FOUND,
    };
    run(ctx, "DeleteFile", &name, || {
        if let Some(handle) = unsafe { take_handle(info) } {
            drop(handle);
        }
        ctx.fs.delete_file(&device_path)?;
        Ok(STATUS_SUCCESS)
    })
}

unsafe extern "system" fn delete_directory(file_name: *const u16, info: *mut DokanFileInfo) -> i32 {
    let name = unsafe { wide_to_string(file_name) };
    let Some(ctx) = (unsafe { context(info) }) else {
        return STATUS_UNSUCCESSFUL;
    };
    let device_path = match ctx.fs.mapper().to_device_path(&name) {
        Ok(p) => p,
        Err(_) => return STATUS_OBJECT_PATH_NOT_FOUND,
    };
    run(ctx, "DeleteDirectory", &name, || {
        ctx.fs.delete_directory(&device_path)?;
        Ok(STATUS_SUCCESS)
    })
}

unsafe extern "system" fn move_file(
    file_name: *const u16,
    new_file_name: *const u16,
    replace_if_existing: i32,
    info: *mut DokanFileInfo,
) -> i32 {
    let from_name = unsafe { wide_to_string(file_name) };
    let to_name = unsafe { wide_to_string(new_file_name) };
    let Some(ctx) = (unsafe { context(info) }) else {
        return STATUS_UNSUCCESSFUL;
    };
    let from = match ctx.fs.mapper().to_device_path(&from_name) {
        Ok(p) => p,
        Err(_) => return STATUS_OBJECT_PATH_NOT_FOUND,
    };
    let to = match ctx.fs.mapper().to_device_path(&to_name) {
        Ok(p) => p,
        Err(_) => return STATUS_OBJECT_PATH_NOT_FOUND,
    };
    run(ctx, "MoveFile", &from_name, || {
        ctx.fs.move_entry(&from, &to, replace_if_existing != 0)?;
        if let Some(handle) = unsafe { peek_handle(info) } {
            if let Ok(mut inner) = handle.inner.lock() {
                inner.base_missing = false;
            }
        }
        Ok(STATUS_SUCCESS)
    })
}

unsafe extern "system" fn set_file_time(
    file_name: *const u16,
    creation_time: *const FileTime,
    last_access_time: *const FileTime,
    last_write_time: *const FileTime,
    info: *mut DokanFileInfo,
) -> i32 {
    let name = unsafe { wide_to_string(file_name) };
    let target = unsafe {
        if !last_write_time.is_null() {
            Some((*last_write_time).to_unix_seconds())
        } else if !last_access_time.is_null() {
            Some((*last_access_time).to_unix_seconds())
        } else if !creation_time.is_null() {
            Some((*creation_time).to_unix_seconds())
        } else {
            None
        }
    };
    let Some(target) = target else {
        return STATUS_SUCCESS;
    };
    let Some(ctx) = (unsafe { context(info) }) else {
        return STATUS_UNSUCCESSFUL;
    };
    let device_path = match ctx.fs.mapper().to_device_path(&name) {
        Ok(p) => p,
        Err(_) => return STATUS_OBJECT_PATH_NOT_FOUND,
    };
    run(ctx, "SetFileTime", &name, || {
        ctx.fs.set_last_write_time(&device_path, target)?;
        Ok(STATUS_SUCCESS)
    })
}

unsafe extern "system" fn set_file_attributes(
    file_name: *const u16,
    attributes: u32,
    info: *mut DokanFileInfo,
) -> i32 {
    let name = unsafe { wide_to_string(file_name) };
    let Some(ctx) = (unsafe { context(info) }) else {
        return STATUS_UNSUCCESSFUL;
    };
    let device_path = match ctx.fs.mapper().to_device_path(&name) {
        Ok(p) => p,
        Err(_) => return STATUS_OBJECT_PATH_NOT_FOUND,
    };
    let read_only = attributes & FILE_ATTRIBUTE_READONLY != 0;
    run(ctx, "SetFileAttributes", &name, || {
        let entry = ctx.fs.stat(&device_path, false)?;
        let Some(entry) = entry else {
            return Ok(STATUS_OBJECT_NAME_NOT_FOUND);
        };
        let mode = match (read_only, entry.is_directory) {
            (true, true) => "0555",
            (true, false) => "0444",
            (false, true) => "0755",
            (false, false) => "0644",
        };
        ctx.fs
            .device()
            .execute(&format!("chmod {mode} {}", quote(&device_path)))?;
        ctx.fs.invalidate(&device_path);
        Ok(STATUS_SUCCESS)
    })
}

unsafe extern "system" fn get_disk_free_space(
    free_bytes_available: *mut u64,
    total_bytes: *mut u64,
    total_free_bytes: *mut u64,
    info: *mut DokanFileInfo,
) -> i32 {
    unsafe {
        if !free_bytes_available.is_null() {
            *free_bytes_available = 0;
        }
        if !total_bytes.is_null() {
            *total_bytes = 0;
        }
        if !total_free_bytes.is_null() {
            *total_free_bytes = 0;
        }
    }
    let Some(ctx) = (unsafe { context(info) }) else {
        return STATUS_UNSUCCESSFUL;
    };
    let mut space = DiskSpace::default();
    let mut filled = false;
    let status = run(ctx, "GetDiskFreeSpace", "\\", || {
        space = ctx.fs.get_disk_space(false)?;
        if space.total_bytes > 0 {
            filled = true;
            Ok(STATUS_SUCCESS)
        } else {
            Ok(STATUS_DEVICE_NOT_READY)
        }
    });
    if status == STATUS_SUCCESS && filled {
        unsafe {
            if !free_bytes_available.is_null() {
                *free_bytes_available = space.free_bytes.max(0) as u64;
            }
            if !total_bytes.is_null() {
                *total_bytes = space.total_bytes.max(0) as u64;
            }
            if !total_free_bytes.is_null() {
                *total_free_bytes = space.free_bytes.max(0) as u64;
            }
        }
    }
    status
}

unsafe extern "system" fn get_volume_information(
    volume_name_buffer: *mut u16,
    volume_name_size: u32,
    volume_serial_number: *mut u32,
    maximum_component_length: *mut u32,
    file_system_flags: *mut u32,
    file_system_name_buffer: *mut u16,
    file_system_name_size: u32,
    info: *mut DokanFileInfo,
) -> i32 {
    let Some(ctx) = (unsafe { context(info) }) else {
        return STATUS_UNSUCCESSFUL;
    };
    unsafe {
        write_wide(volume_name_buffer, volume_name_size, &ctx.label);
        write_wide(file_system_name_buffer, file_system_name_size, "ADBFS");
        if !volume_serial_number.is_null() {
            *volume_serial_number = 0;
        }
        if !maximum_component_length.is_null() {
            *maximum_component_length = 255;
        }
        if !file_system_flags.is_null() {
            // CaseSensitiveSearch | CasePreservedNames | UnicodeOnDisk
            *file_system_flags = 0x1 | 0x2 | 0x4;
        }
    }
    STATUS_SUCCESS
}

unsafe extern "system" fn mounted(mount_point: *const u16, info: *mut DokanFileInfo) -> i32 {
    let point = unsafe { wide_to_string(mount_point) };
    if let Some(ctx) = unsafe { context(info) } {
        ctx.log.info("挂载", format!("卷已就绪: {point}"));
    }
    STATUS_SUCCESS
}

unsafe extern "system" fn unmounted(info: *mut DokanFileInfo) -> i32 {
    if let Some(ctx) = unsafe { context(info) } {
        ctx.log.info("挂载", "卷已卸载");
    }
    STATUS_SUCCESS
}

unsafe extern "system" fn get_file_security(
    _file_name: *const u16,
    _security_information: *const std::ffi::c_void,
    _security_descriptor: *mut std::ffi::c_void,
    _buffer_length: u32,
    _length_needed: *mut u32,
    _info: *mut DokanFileInfo,
) -> i32 {
    STATUS_NOT_IMPLEMENTED
}

unsafe extern "system" fn set_file_security(
    _file_name: *const u16,
    _security_information: *const std::ffi::c_void,
    _security_descriptor: *mut std::ffi::c_void,
    _buffer_length: u32,
    _info: *mut DokanFileInfo,
) -> i32 {
    STATUS_NOT_IMPLEMENTED
}

unsafe extern "system" fn find_streams(
    _file_name: *const u16,
    _fill_find_stream_data: *mut std::ffi::c_void,
    _context: *mut std::ffi::c_void,
    _info: *mut DokanFileInfo,
) -> i32 {
    STATUS_SUCCESS
}

unsafe extern "system" fn lock_file(
    _file_name: *const u16,
    _offset: i64,
    _length: i64,
    _info: *mut DokanFileInfo,
) -> i32 {
    STATUS_SUCCESS
}

unsafe extern "system" fn unlock_file(
    _file_name: *const u16,
    _offset: i64,
    _length: i64,
    _info: *mut DokanFileInfo,
) -> i32 {
    STATUS_SUCCESS
}

unsafe extern "system" fn cleanup(file_name: *const u16, info: *mut DokanFileInfo) {
    let name = unsafe { wide_to_string(file_name) };
    let Some(ctx) = (unsafe { context(info) }) else {
        return;
    };
    let delete_pending = unsafe { (*info).delete_pending != 0 };
    let is_directory = unsafe { (*info).is_directory != 0 };

    let handle = unsafe { peek_handle(info) };
    let Some(handle) = handle else {
        if delete_pending {
            // 目录没有句柄上下文，删除请求直接走一次设备调用。
            if let Ok(device_path) = ctx.fs.mapper().to_device_path(&name) {
                run(ctx, "DeleteOnClose", &name, || {
                    if is_directory {
                        ctx.fs.delete_directory(&device_path)?;
                    } else {
                        ctx.fs.delete_file(&device_path)?;
                    }
                    Ok(STATUS_SUCCESS)
                });
            }
        }
        return;
    };

    let mut inner = match handle.inner.lock() {
        Ok(g) => g,
        Err(p) => p.into_inner(),
    };
    if delete_pending {
        let status = run(ctx, "DeleteOnClose", &name, || {
            if handle.is_directory {
                ctx.fs.delete_directory(&handle.device_path)?;
            } else {
                ctx.fs.delete_file(&handle.device_path)?;
            }
            Ok(STATUS_SUCCESS)
        });
        let _ = status;
    } else if inner.dirty {
        let status = run(ctx, "CleanupFlush", &name, || {
            push_locked(ctx, handle, &mut inner)?;
            Ok(STATUS_SUCCESS)
        });
        if status != STATUS_SUCCESS {
            ctx.log
                .warn("挂载", format!("文件 {} 未能在关闭前写回设备", handle.device_path));
        }
    }
    // 释放读流（写缓冲与临时文件留到 CloseFile 真正释放句柄时再清理）。
    inner.read_stream = None;
}

unsafe extern "system" fn close_file(_file_name: *const u16, info: *mut DokanFileInfo) {
    if let Some(handle) = unsafe { take_handle(info) } {
        drop(handle);
    }
}

/// 构造 Dokan 回调表。
pub fn operations_table() -> DokanOperations {
    DokanOperations {
        zw_create_file: Some(zw_create_file),
        cleanup: Some(cleanup),
        close_file: Some(close_file),
        read_file: Some(read_file),
        write_file: Some(write_file),
        flush_file_buffers: Some(flush_file_buffers),
        get_file_information: Some(get_file_information),
        find_files: Some(find_files),
        find_files_with_pattern: Some(find_files_with_pattern),
        set_file_attributes: Some(set_file_attributes),
        set_file_time: Some(set_file_time),
        delete_file: Some(delete_file),
        delete_directory: Some(delete_directory),
        move_file: Some(move_file),
        set_end_of_file: Some(set_end_of_file),
        set_allocation_size: Some(set_allocation_size),
        lock_file: Some(lock_file),
        unlock_file: Some(unlock_file),
        get_disk_free_space: Some(get_disk_free_space),
        get_volume_information: Some(get_volume_information),
        mounted: Some(mounted),
        unmounted: Some(unmounted),
        get_file_security: Some(get_file_security),
        set_file_security: Some(set_file_security),
        find_streams: Some(find_streams),
    }
}

