//! ADB 线路协议（smart-socket 层）的编解码与错误分类。

use std::fmt;
use std::io::{self, Read, Write};

/// ADB 设备在 server 中的状态。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum AdbDeviceState {
    Unknown,
    Offline,
    Unauthorized,
    Device,
    Recovery,
    Bootloader,
    Sideload,
    NoPermissions,
}

impl AdbDeviceState {
    pub fn parse(value: &str) -> AdbDeviceState {
        match value {
            "device" => AdbDeviceState::Device,
            "offline" => AdbDeviceState::Offline,
            "unauthorized" | "authorizing" => AdbDeviceState::Unauthorized,
            "recovery" => AdbDeviceState::Recovery,
            "bootloader" => AdbDeviceState::Bootloader,
            "sideload" => AdbDeviceState::Sideload,
            "no permissions" => AdbDeviceState::NoPermissions,
            _ => AdbDeviceState::Unknown,
        }
    }
}

/// adb devices -l 中的一条设备记录。
#[derive(Clone, Debug)]
pub struct AdbDeviceInfo {
    pub serial: String,
    pub state: AdbDeviceState,
    pub product: Option<String>,
    pub model: Option<String>,
    pub device: Option<String>,
    pub transport_id: Option<i32>,
}

impl AdbDeviceInfo {
    pub fn is_online(&self) -> bool {
        self.state == AdbDeviceState::Device
    }

    pub fn is_tcp_endpoint(&self) -> bool {
        self.serial.contains(':')
    }

    /// 用于界面显示的友好名称。
    pub fn display_name(&self) -> String {
        let name = self.model.as_deref().or(self.device.as_deref()).or(self.product.as_deref());
        match name {
            Some(n) if !n.trim().is_empty() => format!("{n} ({})", self.serial),
            _ => self.serial.clone(),
        }
    }
}

/// ADB 交互错误分类，最终会映射成 Windows 错误码。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum AdbErrorKind {
    Unknown,
    /// 连不上本机 adb server，或 adb.exe 不存在。
    ServerUnavailable,
    /// 连不上远端设备（网络不通 / 端口未开）。
    ConnectionFailed,
    /// 设备存在但未授权。
    Unauthorized,
    /// 设备离线。
    Offline,
    /// server 里没有这个 serial。
    DeviceNotFound,
    PathNotFound,
    PermissionDenied,
    /// 文件系统只读（rootfs、未 remount 的 /system）。
    ReadOnly,
    NotADirectory,
    AlreadyExists,
    DirectoryNotEmpty,
    DiskFull,
    IoError,
    ProtocolError,
    Timeout,
    /// 操作被主动取消。
    Cancelled,
}

/// ADB 层统一错误。
#[derive(Clone, Debug)]
pub struct AdbError {
    pub kind: AdbErrorKind,
    pub message: String,
}

impl AdbError {
    pub fn new(kind: AdbErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }

    /// 从设备返回的错误文本推断错误类型。
    pub fn from_device_message(message: &str, context: Option<&str>) -> Self {
        let kind = Self::classify_device_message(message);
        let text = match context {
            Some(c) => format!("{c}: {message}"),
            None => message.to_string(),
        };
        Self { kind, message: text }
    }

    pub fn classify_device_message(message: &str) -> AdbErrorKind {
        if message.is_empty() {
            return AdbErrorKind::Unknown;
        }
        let m = message.to_lowercase();

        // 只读文件系统要排在 permission denied 之前：
        // rootfs / 未 remount 的 /system 返回的是 EROFS，语义是"介质写保护"而不是权限不足。
        if m.contains("read-only file system") || m.contains("read only file system") {
            return AdbErrorKind::ReadOnly;
        }
        if m.contains("permission denied") || m.contains("operation not permitted") {
            return AdbErrorKind::PermissionDenied;
        }
        // 设备级错误要先于通用 "not found" 判断，否则会被误判成路径不存在。
        if m.contains("device not found") || m.contains("no devices") || m.contains("device offline") {
            return AdbErrorKind::Offline;
        }
        if m.contains("unauthorized") || m.contains("authentication required") {
            return AdbErrorKind::Unauthorized;
        }
        if m.contains("no such file or directory") || m.contains("does not exist") || m.contains("not found") {
            return AdbErrorKind::PathNotFound;
        }
        if m.contains("not a directory") {
            return AdbErrorKind::NotADirectory;
        }
        if m.contains("is a directory") {
            return AdbErrorKind::NotADirectory;
        }
        if m.contains("directory not empty") {
            return AdbErrorKind::DirectoryNotEmpty;
        }
        if m.contains("file exists") || m.contains("already exists") {
            return AdbErrorKind::AlreadyExists;
        }
        if m.contains("no space left") || m.contains("disk full") {
            return AdbErrorKind::DiskFull;
        }
        if m.contains("connection reset") || m.contains("broken pipe") {
            return AdbErrorKind::IoError;
        }
        AdbErrorKind::Unknown
    }
}

impl fmt::Display for AdbError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for AdbError {}

impl From<io::Error> for AdbError {
    fn from(error: io::Error) -> Self {
        use io::ErrorKind::*;
        match error.kind() {
            TimedOut | WouldBlock => AdbError::new(AdbErrorKind::Timeout, format!("I/O 超时: {error}")),
            UnexpectedEof => AdbError::new(AdbErrorKind::IoError, "连接被对端关闭".to_string()),
            _ => AdbError::new(AdbErrorKind::IoError, error.to_string()),
        }
    }
}

pub const OKAY: &str = "OKAY";
pub const FAIL: &str = "FAIL";

/// 4 位十六进制长度 + 负载。
pub fn build_request(text: &str) -> Result<Vec<u8>, AdbError> {
    let payload = text.as_bytes();
    if payload.len() > 0xFFFF {
        return Err(AdbError::new(
            AdbErrorKind::ProtocolError,
            format!("请求长度过大: {}", payload.len()),
        ));
    }
    let mut buffer = Vec::with_capacity(4 + payload.len());
    buffer.extend_from_slice(format!("{:04x}", payload.len()).as_bytes());
    buffer.extend_from_slice(payload);
    Ok(buffer)
}

pub fn write_request(stream: &mut impl Write, text: &str) -> Result<(), AdbError> {
    let buffer = build_request(text)?;
    stream.write_all(&buffer).map_err(AdbError::from)?;
    stream.flush().map_err(AdbError::from)
}

/// 读取 4 字节状态字（OKAY / FAIL）。连接被关闭时返回 IoError。
pub fn read_status(stream: &mut impl Read) -> Result<String, AdbError> {
    let mut buffer = [0u8; 4];
    stream.read_exact(&mut buffer).map_err(AdbError::from)?;
    Ok(String::from_utf8_lossy(&buffer).into_owned())
}

/// 读取 "4 位十六进制长度 + 文本" 的消息体。
pub fn read_message(stream: &mut impl Read) -> Result<String, AdbError> {
    let mut header = [0u8; 4];
    stream.read_exact(&mut header).map_err(AdbError::from)?;
    let length = parse_hex_length(&header);
    if length == 0 {
        return Ok(String::new());
    }
    let mut payload = vec![0u8; length];
    stream.read_exact(&mut payload).map_err(AdbError::from)?;
    Ok(String::from_utf8_lossy(&payload).into_owned())
}

pub fn parse_hex_length(header: &[u8; 4]) -> usize {
    let text = String::from_utf8_lossy(header);
    usize::from_str_radix(text.trim(), 16).unwrap_or(0)
}

/// 发送请求并校验应答；FAIL 时返回带设备消息的错误。
pub fn send_request_checked(stream: &mut (impl Read + Write), request: &str) -> Result<(), AdbError> {
    write_request(stream, request)?;
    let status = read_status(stream)?;
    if status == OKAY {
        return Ok(());
    }
    let message = if status == FAIL {
        read_message(stream).unwrap_or_default()
    } else {
        status.clone()
    };
    Err(map_service_failure(request, &message))
}

pub fn map_service_failure(request: &str, message: &str) -> AdbError {
    let mut kind = AdbError::classify_device_message(message);
    // 没有明确分类时，transport 阶段失败基本等价于设备不在线。
    if kind == AdbErrorKind::Unknown {
        let lower = message.to_lowercase();
        if lower.contains("offline") {
            kind = AdbErrorKind::Offline;
        } else if lower.contains("not found") || lower.contains("no devices") {
            kind = AdbErrorKind::DeviceNotFound;
        }
    }
    let text = if message.is_empty() {
        format!("ADB 请求失败: {request}")
    } else {
        message.to_string()
    };
    AdbError::new(kind, text)
}

pub fn read_i32_le(buffer: &[u8]) -> i32 {
    i32::from_le_bytes([buffer[0], buffer[1], buffer[2], buffer[3]])
}

pub fn read_u32_le(buffer: &[u8]) -> u32 {
    u32::from_le_bytes([buffer[0], buffer[1], buffer[2], buffer[3]])
}

pub fn read_u64_le(buffer: &[u8]) -> u64 {
    u64::from_le_bytes([
        buffer[0], buffer[1], buffer[2], buffer[3], buffer[4], buffer[5], buffer[6], buffer[7],
    ])
}
