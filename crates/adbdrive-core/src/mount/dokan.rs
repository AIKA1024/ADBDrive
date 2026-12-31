//! Dokan 2.x 的 FFI 绑定、驱动检测、盘符工具与挂载生命周期。
//!
//! dokan2.dll 在运行时通过 LoadLibrary 加载（而不是静态导入），这样未安装 Dokan 的机器
//! 也能正常启动界面并给出提示，只是无法挂载。

use std::collections::HashSet;
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use windows_sys::Win32::Storage::FileSystem::GetLogicalDrives;

use crate::adb::AdbError;
use crate::log::AppLog;

// ===== Dokan C ABI 结构体（对照 dokan 2.3.1 dokan.h）=====

pub const DOKAN_VERSION: u16 = 231;
const DOKAN_ERROR_DRIVE_LETTER: u16 = 0; // 仅占位说明，实际用 NTSTATUS 返回值
const _: u16 = DOKAN_ERROR_DRIVE_LETTER;

/// BY_HANDLE_FILE_INFORMATION
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct ByHandleFileInformation {
    pub dw_file_attributes: u32,
    pub ft_creation_time: FileTime,
    pub ft_last_access_time: FileTime,
    pub ft_last_write_time: FileTime,
    pub dw_volume_serial_number: u32,
    pub n_file_size_high: u32,
    pub n_file_size_low: u32,
    pub n_number_of_links: u32,
    pub n_file_index_high: u32,
    pub n_file_index_low: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct FileTime {
    pub low: u32,
    pub high: u32,
}

impl FileTime {
    pub fn from_unix_seconds(seconds: i64) -> Self {
        // FILETIME: 自 1601-01-01 起的 100ns 数。
        let ticks = (seconds.max(0) + 11_644_473_600) as u128 * 10_000_000;
        let ticks = ticks.min(u64::MAX as u128) as u64;
        Self {
            low: (ticks & 0xFFFF_FFFF) as u32,
            high: (ticks >> 32) as u32,
        }
    }

    pub fn to_unix_seconds(self) -> i64 {
        let ticks = ((self.high as u64) << 32 | self.low as u64) as i128 / 10_000_000;
        (ticks - 11_644_473_600).max(0) as i64
    }
}

/// WIN32_FIND_DATAW
#[repr(C)]
#[derive(Clone, Copy)]
pub struct Win32FindDataW {
    pub dw_file_attributes: u32,
    pub ft_creation_time: FileTime,
    pub ft_last_access_time: FileTime,
    pub ft_last_write_time: FileTime,
    pub n_file_size_high: u32,
    pub n_file_size_low: u32,
    pub dw_reserved0: u32,
    pub dw_reserved1: u32,
    pub c_file_name: [u16; 260],
    pub c_alternate_file_name: [u16; 14],
}

impl Default for Win32FindDataW {
    fn default() -> Self {
        Self {
            dw_file_attributes: 0,
            ft_creation_time: FileTime::default(),
            ft_last_access_time: FileTime::default(),
            ft_last_write_time: FileTime::default(),
            n_file_size_high: 0,
            n_file_size_low: 0,
            dw_reserved0: 0,
            dw_reserved1: 0,
            c_file_name: [0u16; 260],
            c_alternate_file_name: [0u16; 14],
        }
    }
}

/// DOKAN_FILE_INFO
#[repr(C)]
pub struct DokanFileInfo {
    pub context: u64,
    pub dokan_context: u64,
    pub dokan_options: *mut DokanOptions,
    pub processing_context: *mut c_void,
    pub process_id: u32,
    pub is_directory: u8,
    pub delete_pending: u8,
    pub paging_io: u8,
    pub synchronous_io: u8,
    pub nocache: u8,
    pub write_to_end_of_file: u8,
}

/// DOKAN_OPTIONS
#[repr(C)]
pub struct DokanOptions {
    pub version: u16,
    pub single_thread: u8,
    pub options: u32,
    pub global_context: u64,
    pub mount_point: *const u16,
    pub unc_name: *const u16,
    pub timeout: u32,
    pub allocation_unit_size: u32,
    pub sector_size: u32,
    pub volume_security_descriptor_length: u32,
    pub volume_security_descriptor: [u8; 16384],
}

pub type PFillFindData = unsafe extern "system" fn(*mut Win32FindDataW, *mut DokanFileInfo) -> i32;

/// DOKAN_OPERATIONS：回调表，字段顺序必须与 dokan.h 完全一致。
#[repr(C)]
pub struct DokanOperations {
    pub zw_create_file: Option<
        unsafe extern "system" fn(
            *const u16,
            *mut c_void,
            u32,
            u32,
            u32,
            u32,
            u32,
            *mut DokanFileInfo,
        ) -> i32,
    >,
    pub cleanup: Option<unsafe extern "system" fn(*const u16, *mut DokanFileInfo)>,
    pub close_file: Option<unsafe extern "system" fn(*const u16, *mut DokanFileInfo)>,
    pub read_file: Option<
        unsafe extern "system" fn(*const u16, *mut c_void, u32, *mut u32, i64, *mut DokanFileInfo) -> i32,
    >,
    pub write_file: Option<
        unsafe extern "system" fn(*const u16, *const c_void, u32, *mut u32, i64, *mut DokanFileInfo) -> i32,
    >,
    pub flush_file_buffers: Option<unsafe extern "system" fn(*const u16, *mut DokanFileInfo) -> i32>,
    pub get_file_information: Option<
        unsafe extern "system" fn(*const u16, *mut ByHandleFileInformation, *mut DokanFileInfo) -> i32,
    >,
    pub find_files: Option<
        unsafe extern "system" fn(*const u16, PFillFindData, *mut DokanFileInfo) -> i32,
    >,
    pub find_files_with_pattern: Option<
        unsafe extern "system" fn(*const u16, *const u16, PFillFindData, *mut DokanFileInfo) -> i32,
    >,
    pub set_file_attributes:
        Option<unsafe extern "system" fn(*const u16, u32, *mut DokanFileInfo) -> i32>,
    pub set_file_time: Option<
        unsafe extern "system" fn(
            *const u16,
            *const FileTime,
            *const FileTime,
            *const FileTime,
            *mut DokanFileInfo,
        ) -> i32,
    >,
    pub delete_file: Option<unsafe extern "system" fn(*const u16, *mut DokanFileInfo) -> i32>,
    pub delete_directory: Option<unsafe extern "system" fn(*const u16, *mut DokanFileInfo) -> i32>,
    pub move_file: Option<
        unsafe extern "system" fn(*const u16, *const u16, i32, *mut DokanFileInfo) -> i32,
    >,
    pub set_end_of_file: Option<unsafe extern "system" fn(*const u16, i64, *mut DokanFileInfo) -> i32>,
    pub set_allocation_size:
        Option<unsafe extern "system" fn(*const u16, i64, *mut DokanFileInfo) -> i32>,
    pub lock_file: Option<unsafe extern "system" fn(*const u16, i64, i64, *mut DokanFileInfo) -> i32>,
    pub unlock_file:
        Option<unsafe extern "system" fn(*const u16, i64, i64, *mut DokanFileInfo) -> i32>,
    pub get_disk_free_space: Option<
        unsafe extern "system" fn(*mut u64, *mut u64, *mut u64, *mut DokanFileInfo) -> i32,
    >,
    pub get_volume_information: Option<
        unsafe extern "system" fn(*mut u16, u32, *mut u32, *mut u32, *mut u32, *mut u16, u32, *mut DokanFileInfo) -> i32,
    >,
    pub mounted: Option<unsafe extern "system" fn(*const u16, *mut DokanFileInfo) -> i32>,
    pub unmounted: Option<unsafe extern "system" fn(*mut DokanFileInfo) -> i32>,
    pub get_file_security: Option<
        unsafe extern "system" fn(*const u16, *const c_void, *mut c_void, u32, *mut u32, *mut DokanFileInfo) -> i32,
    >,
    pub set_file_security: Option<
        unsafe extern "system" fn(*const u16, *const c_void, *mut c_void, u32, *mut DokanFileInfo) -> i32,
    >,
    pub find_streams: Option<
        unsafe extern "system" fn(*const u16, *mut c_void, *mut c_void, *mut DokanFileInfo) -> i32,
    >,
}

// ===== 动态加载 dokan2.dll =====

struct DokanApi {
    dokan_version: unsafe extern "system" fn() -> u32,
    dokan_driver_version: unsafe extern "system" fn() -> u32,
    create_file_system: unsafe extern "system" fn(
        *mut DokanOptions,
        *mut DokanOperations,
        *mut *mut c_void,
    ) -> i32,
    close_handle: unsafe extern "system" fn(*mut c_void),
    wait_for_file_system_closed: unsafe extern "system" fn(*mut c_void, u32) -> u32,
    remove_mount_point: unsafe extern "system" fn(*const u16) -> i32,
    map_kernel_to_user_create_file_flags: unsafe extern "system" fn(
        u32,
        u32,
        u32,
        u32,
        *mut u32,
        *mut u32,
        *mut u32,
    ),
}

static API: OnceLock<Result<DokanApi, String>> = OnceLock::new();

fn load_api() -> Result<&'static DokanApi, String> {
    API.get_or_init(load_api_inner).as_ref().map_err(|e| e.clone())
}

fn load_api_inner() -> Result<DokanApi, String> {
    use windows_sys::Win32::System::LibraryLoader::LoadLibraryW;

    let dll: Vec<u16> = "dokan2.dll".encode_utf16().chain(std::iter::once(0)).collect();
    let module = unsafe { LoadLibraryW(dll.as_ptr()) };
    if module.is_null() {
        return Err("未找到 dokan2.dll".to_string());
    }

    unsafe fn resolve<T>(module: windows_sys::Win32::Foundation::HMODULE, name: &str) -> Result<T, String> {
        use windows_sys::Win32::System::LibraryLoader::GetProcAddress;
        let c_name = std::ffi::CString::new(name).unwrap();
        let proc = unsafe { GetProcAddress(module, c_name.as_ptr() as *const u8) };
        let Some(proc) = proc else {
            return Err(format!("dokan2.dll 缺少导出函数 {name}"));
        };
        Ok(unsafe { std::mem::transmute_copy::<_, T>(&proc) })
    }

    let api = unsafe {
        DokanApi {
            dokan_version: resolve(module, "DokanVersion")?,
            dokan_driver_version: resolve(module, "DokanDriverVersion")?,
            create_file_system: resolve(module, "DokanCreateFileSystem")?,
            close_handle: resolve(module, "DokanCloseHandle")?,
            wait_for_file_system_closed: resolve(module, "DokanWaitForFileSystemClosed")?,
            remove_mount_point: resolve(module, "DokanRemoveMountPoint")?,
            map_kernel_to_user_create_file_flags: resolve(module, "DokanMapKernelToUserCreateFileFlags")?,
        }
    };
    // DokanInit: 初始化库内部资源，只调用一次。
    let init: unsafe extern "system" fn() = unsafe { resolve(module, "DokanInit")? };
    unsafe { init() };
    Ok(api)
}

fn format_version(version: u32) -> String {
    format!("{}.{}.{}", version / 100, (version % 100) / 10, version % 10)
}

unsafe impl Send for DokanApi {}
unsafe impl Sync for DokanApi {}

/// Dokan 状态：保留词条 key，界面按当前语言再取文本（切换语言后能跟着变）。
#[derive(Clone, Debug)]
pub struct DokanStatusInfo {
    pub installed: bool,
    pub key: &'static str,
    pub args: Vec<String>,
}

impl DokanStatusInfo {
    pub fn text(&self) -> String {
        crate::i18n::f(self.key, &self.args)
    }
}

pub struct DokanSupport;

impl DokanSupport {
    /// 驱动是否可用（dokan2.dll 已安装且驱动版本 > 0）。
    pub fn check() -> DokanStatusInfo {
        match load_api() {
            Err(message) => {
                if message.contains("未找到 dokan2.dll") {
                    DokanStatusInfo {
                        installed: false,
                        key: "dokan.dllMissing",
                        args: vec![],
                    }
                } else {
                    DokanStatusInfo {
                        installed: false,
                        key: "dokan.unavailable",
                        args: vec![message],
                    }
                }
            }
            Ok(api) => {
                let library_version = unsafe { (api.dokan_version)() };
                let driver_version = unsafe { (api.dokan_driver_version)() };
                if driver_version == 0 {
                    DokanStatusInfo {
                        installed: false,
                        key: "dokan.notStarted",
                        args: vec![library_version.to_string()],
                    }
                } else {
                    DokanStatusInfo {
                        installed: true,
                        key: "dokan.ready",
                        args: vec![
                            format_version(library_version),
                            format_version(driver_version),
                        ],
                    }
                }
            }
        }
    }
}

/// 盘符工具。
pub struct DriveLetters;

impl DriveLetters {
    /// 已占用的盘符（含网络盘 / 光驱）。
    pub fn get_used() -> HashSet<char> {
        let mut used = HashSet::new();
        let mask = unsafe { GetLogicalDrives() };
        for i in 0..26 {
            if mask & (1 << i) != 0 {
                used.insert((b'A' + i as u8) as char);
            }
        }
        used
    }

    pub fn is_free(letter: char) -> bool {
        let letter = letter.to_ascii_uppercase();
        if !('D'..='Z').contains(&letter) {
            return false;
        }
        !Self::get_used().contains(&letter)
    }

    /// 优先返回指定盘符；被占用时按 Z→D 的顺序找一个空闲盘符。
    pub fn find_free(preferred: Option<char>) -> Option<char> {
        let used = Self::get_used();
        if let Some(letter) = preferred {
            let normalized = letter.to_ascii_uppercase();
            if ('D'..='Z').contains(&normalized) && !used.contains(&normalized) {
                return Some(normalized);
            }
        }
        for letter in "ZYXWVUTSRQPONMLKJIHGFED".chars() {
            if !used.contains(&letter) {
                return Some(letter);
            }
        }
        None
    }
}

// ===== 挂载生命周期 =====

struct MountInstance {
    handle: *mut c_void,
    options: *mut DokanOptions,
    operations: *mut DokanOperations,
    context: *mut crate::mount::ops::OpsContext,
    mount_point: Vec<u16>,
}

unsafe impl Send for MountInstance {}

impl Drop for MountInstance {
    fn drop(&mut self) {
        unsafe {
            drop(Box::from_raw(self.options));
            drop(Box::from_raw(self.operations));
            drop(Box::from_raw(self.context));
        }
    }
}

/// 一次 Dokan 挂载的生命周期封装：创建实例 -> 挂载 -> 卸载。
pub struct DokanMountSession {
    drive_letter: char,
    log: Arc<AppLog>,
    instance: Mutex<Option<MountInstance>>,
    disposed: AtomicBool,
}

impl DokanMountSession {
    pub fn new(drive_letter: char, log: Arc<AppLog>) -> Self {
        Self {
            drive_letter: drive_letter.to_ascii_uppercase(),
            log,
            instance: Mutex::new(None),
            disposed: AtomicBool::new(false),
        }
    }

    pub fn drive_letter(&self) -> char {
        self.drive_letter
    }

    pub fn mount_point(&self) -> String {
        format!("{}:", self.drive_letter)
    }

    pub fn is_mounted(&self) -> bool {
        !self.disposed.load(Ordering::Relaxed)
            && self.instance.lock().map(|g| g.is_some()).unwrap_or(false)
    }

    /// 挂载。`context` 会被移交给挂载实例，随卸载一起释放。
    pub fn mount(
        &self,
        context: Box<crate::mount::ops::OpsContext>,
        timeout_seconds: u32,
    ) -> Result<(), AdbError> {
        let api = load_api().map_err(|e| {
            self.log.error("挂载", format!("Dokan 不可用: {e}"));
            AdbError::new(crate::adb::AdbErrorKind::IoError, e)
        })?;

        let lib_version = unsafe { (api.dokan_version)() };
        let driver_version = unsafe { (api.dokan_driver_version)() };
        let mount_point_text = self.mount_point();
        self.log.info(
            "挂载",
            format!(
                "Dokan 库版本 {lib_version}，驱动版本 {driver_version}，挂载点 {mount_point_text}"
            ),
        );

        let wide_mount: Vec<u16> = mount_point_text
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();

        // 上次异常退出（或被强杀）可能残留一个「僵尸盘符」：先尝试清理。
        self.log.info("挂载", "清理残留挂载点…");
        let removed = unsafe { (api.remove_mount_point)(wide_mount.as_ptr()) };
        self.log.info("挂载", format!("清理完成 removed={removed}"));
        if removed != 0 {
            self.log
                .warn("挂载", format!("清理了残留挂载点 {mount_point_text}"));
        }

        let context = Box::into_raw(context);
        let options = Box::into_raw(Box::new(DokanOptions {
            version: lib_version.min(u16::MAX as u32) as u16,
            single_thread: 0,
            options: 0, // 固定磁盘
            global_context: context as u64,
            mount_point: wide_mount.as_ptr(),
            unc_name: std::ptr::null(),
            timeout: timeout_seconds.max(1) * 1000,
            allocation_unit_size: 4096,
            sector_size: 512,
            volume_security_descriptor_length: 0,
            volume_security_descriptor: [0; 16384],
        }));
        let operations = Box::into_raw(Box::new(crate::mount::ops::operations_table()));

        let mut handle: *mut c_void = std::ptr::null_mut();
        self.log.info("挂载", "调用 DokanCreateFileSystem…");
        let status = unsafe { (api.create_file_system)(options, operations, &mut handle) };
        self.log.info("挂载", format!("DokanCreateFileSystem 返回 {status}"));
        if status != 0 || handle.is_null() {
            // 创建失败，回收内存
            unsafe {
                drop(Box::from_raw(options));
                drop(Box::from_raw(operations));
                drop(Box::from_raw(context));
            }
            let message = format!("{mount_point_text} (status=0x{:08X})", status as u32);
            self.log.error("挂载", format!("挂载失败 {message}"));
            return Err(AdbError::new(crate::adb::AdbErrorKind::IoError, message));
        }

        if let Ok(mut guard) = self.instance.lock() {
            *guard = Some(MountInstance {
                handle,
                options,
                operations,
                context,
                mount_point: wide_mount,
            });
        }
        self.log
            .info("挂载", format!("已挂载到 {mount_point_text}，卷标 {}", unsafe {
                (*context).label()
            }));
        Ok(())
    }

    /// 卸载。句柄未释放时会等待一段时间。
    pub fn unmount(&self, timeout: std::time::Duration) -> Result<(), AdbError> {
        let Some(instance) = self.instance.lock().ok().and_then(|mut g| g.take()) else {
            return Ok(());
        };
        let api = match load_api() {
            Ok(api) => api,
            Err(_) => return Ok(()),
        };

        unsafe {
            (api.close_handle)(instance.handle);
        }
        let waited = unsafe {
            (api.wait_for_file_system_closed)(instance.handle, timeout.as_millis().min(u32::MAX as u128) as u32)
        };
        // DokanCloseHandle 之后部分版本会返回 0xFFFFFFFF（句柄已关闭），忽略即可；
        // 真的还有挂起请求时才值得提醒。
        if waited != 0 && waited != u32::MAX {
            self.log
                .warn("挂载", format!("等待文件系统关闭超时（剩余挂起请求 {waited}）"));
        }
        unsafe {
            (api.remove_mount_point)(instance.mount_point.as_ptr());
        }
        drop(instance);
        Ok(())
    }

    pub fn dispose(&self) {
        if self.disposed.swap(true, Ordering::SeqCst) {
            return;
        }
        let _ = self.unmount(std::time::Duration::from_secs(3));
    }
}

impl Drop for DokanMountSession {
    fn drop(&mut self) {
        self.dispose();
    }
}

/// 把内核的 CreateFile 参数映射成用户态的访问掩码 / 属性 / 创建方式。
/// 返回 `(desired_access, file_attributes, creation_disposition)`，其中
/// `creation_disposition` 是 `std::io::FileMode` 的数值（CreateNew=1, Create=2, Open=3, OpenOrCreate=4, Truncate=5, Append=6）。
pub fn map_create_flags(
    desired_access: u32,
    file_attributes: u32,
    create_options: u32,
    create_disposition: u32,
) -> (u32, u32, u32) {
    let mut out_access = desired_access;
    let mut out_flags = file_attributes;
    let mut out_disposition = create_disposition;
    if let Ok(api) = load_api() {
        unsafe {
            (api.map_kernel_to_user_create_file_flags)(
                desired_access,
                file_attributes,
                create_options,
                create_disposition,
                &mut out_access,
                &mut out_flags,
                &mut out_disposition,
            );
        }
    }
    (out_access, out_flags, out_disposition)
}
