//! ADB 协议层：与本机 ADB server（默认 127.0.0.1:5037）直接讲 socket 协议，
//! 不逐条启动 adb.exe 进程。

pub mod device;
pub mod path;
pub mod server;
pub mod sync;
pub mod transport;
pub mod wire;

pub use device::AdbDeviceConnection;
pub use path::{quote, DevicePathMapper, WildcardMatcher};
pub use server::AdbServerClient;
pub use sync::{AdbSyncer, RecvStream};
pub use transport::{AdbShellResult, AdbTransport};
pub use wire::{AdbDeviceInfo, AdbDeviceState, AdbError, AdbErrorKind};

/// adb connect 的结果。
#[derive(Clone, Debug)]
pub struct AdbConnectResult {
    pub success: bool,
    pub endpoint: String,
    pub message: String,
}

/// 设备上的一个目录项 / 文件属性。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AdbEntry {
    pub name: String,
    pub full_path: String,
    pub is_directory: bool,
    pub is_symlink: bool,
    pub size: i64,
    /// 修改时间（Unix 秒；0 表示未知）。
    pub modified: i64,
    pub mode: u32,
}

impl AdbEntry {
    pub fn is_file(&self) -> bool {
        !self.is_directory
    }

    /// 是否具有可写位（S_IWUSR）。
    pub fn is_writable(&self) -> bool {
        self.mode == 0 || (self.mode & 0x80) != 0
    }

    pub fn is_hidden(&self) -> bool {
        self.name.starts_with('.') && self.name.chars().count() > 1
    }
}

/// 设备磁盘空间。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DiskSpace {
    pub free_bytes: i64,
    pub total_bytes: i64,
}
