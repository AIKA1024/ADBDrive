//! ADB sync 协议的客户端实现（目录枚举、属性、流式收发）。
//!
//! 字节布局按 adb 实测结果实现（见 docs/PROTOCOL.md）：
//! - v2 stat:   id("LST2") + 68 字节 struct（error/dev/ino/mode/nlink/uid/gid/size/atime/mtime/ctime）
//! - v2 目录项: id("DNT2") + 68 字节 struct + namelen + name
//! - v1 stat:   id("STAT") + mode + size + time（共 12 字节）
//! - v1 目录项: id("DENT") + mode + size + time + namelen + name

use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::{SystemTime, UNIX_EPOCH};

use super::wire::{self, AdbError, AdbErrorKind};
use super::AdbEntry;

const V2_STAT_SIZE: usize = 68;
const V1_STAT_SIZE: usize = 12;
const MAX_NAME_LENGTH: usize = 4096;
const MAX_FRAME_SIZE: usize = 4 * 1024 * 1024;

pub struct AdbSyncer {
    stream: TcpStream,
    use_v2: bool,
}

impl AdbSyncer {
    pub(crate) fn new(stream: TcpStream, use_v2: bool) -> Self {
        Self { stream, use_v2 }
    }

    pub fn supports_v2(&self) -> bool {
        self.use_v2
    }

    /// 查询路径属性。路径不存在时返回 None（权限不足则抛错）。
    pub fn stat(&mut self, path: &str) -> Result<Option<AdbEntry>, AdbError> {
        let payload = encode_path(path);
        if self.use_v2 {
            self.send_request(b"LST2", &payload)?;
            let mut header = [0u8; 4 + V2_STAT_SIZE];
            self.stream.read_exact(&mut header).map_err(AdbError::from)?;
            let id = &header[0..4];
            if id == b"FAIL" {
                let message = self.read_failure_message()?;
                return Err(AdbError::from_device_message(&message, None));
            }
            if id != b"LST2" {
                return Err(AdbError::new(
                    AdbErrorKind::ProtocolError,
                    format!("LST2 应答异常: {}", String::from_utf8_lossy(id)),
                ));
            }
            parse_stat_v2(&header[4..4 + V2_STAT_SIZE], path)
        } else {
            self.send_request(b"STAT", &payload)?;
            let mut legacy = [0u8; 4 + V1_STAT_SIZE];
            self.stream.read_exact(&mut legacy).map_err(AdbError::from)?;
            let id = &legacy[0..4];
            if id != b"STAT" {
                return Err(AdbError::new(
                    AdbErrorKind::ProtocolError,
                    format!("STAT 应答异常: {}", String::from_utf8_lossy(id)),
                ));
            }
            Ok(parse_stat_v1(&legacy[4..4 + V1_STAT_SIZE], path))
        }
    }

    /// 枚举目录。目录不存在 / 无权限时抛错。
    pub fn list(&mut self, path: &str) -> Result<Vec<AdbEntry>, AdbError> {
        let mut entries = Vec::new();
        let payload = encode_path(path);
        self.send_request(if self.use_v2 { b"LIS2" } else { b"LIST" }, &payload)?;

        loop {
            let mut id_buffer = [0u8; 4];
            self.stream.read_exact(&mut id_buffer).map_err(AdbError::from)?;
            let id = &id_buffer;

            if id == b"DONE" {
                let mut len = [0u8; 4];
                self.stream.read_exact(&mut len).map_err(AdbError::from)?;
                break;
            }

            if id == b"FAIL" {
                let mut len = [0u8; 4];
                self.stream.read_exact(&mut len).map_err(AdbError::from)?;
                let length = wire::read_i32_le(&len);
                let message = self.read_text(length)?;
                return Err(AdbError::from_device_message(
                    &message,
                    Some(&format!("列出目录 {path} 失败")),
                ));
            }

            if self.use_v2 {
                if id != b"DNT2" {
                    return Err(AdbError::new(
                        AdbErrorKind::ProtocolError,
                        format!("LIS2 应答异常: {}", String::from_utf8_lossy(id)),
                    ));
                }
                let mut stat = [0u8; V2_STAT_SIZE];
                self.stream.read_exact(&mut stat).map_err(AdbError::from)?;
                let mut len = [0u8; 4];
                self.stream.read_exact(&mut len).map_err(AdbError::from)?;
                let name_length = wire::read_i32_le(&len);
                let name = self.read_text(name_length)?;
                append_entry_v2(&mut entries, &stat, &name, path);
            } else {
                if id != b"DENT" {
                    return Err(AdbError::new(
                        AdbErrorKind::ProtocolError,
                        format!("LIST 应答异常: {}", String::from_utf8_lossy(id)),
                    ));
                }
                let mut stat = [0u8; V1_STAT_SIZE];
                self.stream.read_exact(&mut stat).map_err(AdbError::from)?;
                let mut len = [0u8; 4];
                self.stream.read_exact(&mut len).map_err(AdbError::from)?;
                let name_length = wire::read_i32_le(&len);
                let name = self.read_text(name_length)?;
                append_entry_v1(&mut entries, &stat, &name, path);
            }
        }

        Ok(entries)
    }

    /// 打开一个只读数据流（RECV）。返回的流持有本连接，读完后一并释放。
    pub fn open_read(mut self, path: &str, size_hint: i64) -> Result<RecvStream, AdbError> {
        let payload = encode_path(path);
        self.send_request(b"RECV", &payload)?;
        Ok(RecvStream::new(self.stream, size_hint))
    }

    /// 把本地数据流推送为远端文件（SEND）。
    pub fn push(&mut self, remote_path: &str, source: &mut dyn Read, modified: Option<i64>) -> Result<(), AdbError> {
        let payload = encode_path_with_mode(remote_path, 420);
        self.send_request(b"SEND", &payload)?;

        let mut buffer = vec![0u8; 64 * 1024];
        loop {
            let read = source.read(&mut buffer).map_err(AdbError::from)?;
            if read == 0 {
                break;
            }
            self.write_frame_header(b"DATA", read)?;
            self.stream.write_all(&buffer[..read]).map_err(AdbError::from)?;
        }

        // 结束包：DONE + 4 字节修改时间（0 会被设备当成 1970，必须给真实时间）。
        let seconds = modified.unwrap_or_else(|| {
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_secs() as i64)
                .unwrap_or(1)
        });
        let seconds = seconds.clamp(1, u32::MAX as i64) as u32;
        let mut done = [0u8; 8];
        done[0..4].copy_from_slice(b"DONE");
        done[4..8].copy_from_slice(&seconds.to_le_bytes());
        self.stream.write_all(&done).map_err(AdbError::from)?;
        self.stream.flush().map_err(AdbError::from)?;

        let mut header = [0u8; 8];
        self.stream.read_exact(&mut header).map_err(AdbError::from)?;
        if &header[0..4] == b"FAIL" {
            let length = wire::read_i32_le(&header[4..8]);
            let message = self.read_text(length)?;
            return Err(AdbError::from_device_message(
                &message,
                Some(&format!("写入 {remote_path} 失败")),
            ));
        }
        Ok(())
    }

    /// 发送 QUIT，让设备端优雅结束 sync 会话。
    pub fn quit(&mut self) {
        let _ = self.send_request(b"QUIT", &[]);
    }

    fn send_request(&mut self, id: &[u8; 4], payload: &[u8]) -> Result<(), AdbError> {
        let mut frame = Vec::with_capacity(8 + payload.len());
        frame.extend_from_slice(id);
        frame.extend_from_slice(&(payload.len() as i32).to_le_bytes());
        frame.extend_from_slice(payload);
        self.stream.write_all(&frame).map_err(AdbError::from)?;
        self.stream.flush().map_err(AdbError::from)
    }

    fn write_frame_header(&mut self, id: &[u8; 4], length: usize) -> Result<(), AdbError> {
        let mut header = [0u8; 8];
        header[0..4].copy_from_slice(id);
        header[4..8].copy_from_slice(&(length as i32).to_le_bytes());
        self.stream.write_all(&header).map_err(AdbError::from)
    }

    fn read_text(&mut self, length: i32) -> Result<String, AdbError> {
        if length <= 0 {
            return Ok(String::new());
        }
        let length = length as usize;
        if length > MAX_NAME_LENGTH * 16 {
            return Err(AdbError::new(
                AdbErrorKind::ProtocolError,
                format!("sync 报文长度异常: {length}"),
            ));
        }
        let mut buffer = vec![0u8; length];
        self.stream.read_exact(&mut buffer).map_err(AdbError::from)?;
        Ok(String::from_utf8_lossy(&buffer).into_owned())
    }

    fn read_failure_message(&mut self) -> Result<String, AdbError> {
        let mut len = [0u8; 4];
        self.stream.read_exact(&mut len).map_err(AdbError::from)?;
        let length = wire::read_i32_le(&len);
        self.read_text(length)
    }
}

fn encode_path(path: &str) -> Vec<u8> {
    let mut bytes = path.as_bytes().to_vec();
    bytes.push(0);
    bytes
}

fn encode_path_with_mode(path: &str, mode: u32) -> Vec<u8> {
    // v1 SEND 的负载是 "path,mode\0"（mode 为十进制，例如 420 = 0644）。
    format!("{path},{mode}\0").into_bytes()
}

fn append_entry_v2(entries: &mut Vec<AdbEntry>, stat: &[u8], name: &str, parent: &str) {
    let error = wire::read_u32_le(&stat[0..4]);
    if error != 0 {
        return;
    }
    let mode = wire::read_u32_le(&stat[20..24]);
    let size = wire::read_u64_le(&stat[36..44]) as i64;
    // 注意字段顺序：size 之后是 atime、mtime、ctime（实测 adbd 就是按这个顺序序列化的）。
    let mtime = wire::read_u64_le(&stat[52..60]) as i64;
    entries.push(create_entry(name, parent, mode, size, mtime));
}

fn append_entry_v1(entries: &mut Vec<AdbEntry>, stat: &[u8], name: &str, parent: &str) {
    let mode = wire::read_u32_le(&stat[0..4]);
    let size = wire::read_u32_le(&stat[4..8]) as i64;
    let mtime = wire::read_u32_le(&stat[8..12]) as i64;
    entries.push(create_entry(name, parent, mode, size, mtime));
}

fn parse_stat_v2(stat: &[u8], path: &str) -> Result<Option<AdbEntry>, AdbError> {
    let error = wire::read_u32_le(&stat[0..4]) as i32;
    if error != 0 {
        if error == 2 || error == 20 {
            return Ok(None);
        }
        return Err(AdbError::new(
            errno_to_kind(error),
            format!("查询 {path} 失败: {}", errno_message(error)),
        ));
    }
    let mode = wire::read_u32_le(&stat[20..24]);
    let size = wire::read_u64_le(&stat[36..44]) as i64;
    let mtime = wire::read_u64_le(&stat[52..60]) as i64;
    Ok(Some(create_entry(
        &leaf_name(path),
        &parent_path(path),
        mode,
        size,
        mtime,
    )))
}

fn parse_stat_v1(stat: &[u8], path: &str) -> Option<AdbEntry> {
    let mode = wire::read_u32_le(&stat[0..4]);
    if mode == 0 {
        return None;
    }
    let size = wire::read_u32_le(&stat[4..8]) as i64;
    let mtime = wire::read_u32_le(&stat[8..12]) as i64;
    Some(create_entry(
        &leaf_name(path),
        &parent_path(path),
        mode,
        size,
        mtime,
    ))
}

fn create_entry(name: &str, parent: &str, mode: u32, size: i64, mtime: i64) -> AdbEntry {
    const TYPE_MASK: u32 = 0xF000;
    const TYPE_DIR: u32 = 0x4000;
    const TYPE_LNK: u32 = 0xA000;
    let kind = mode & TYPE_MASK;
    let modified = if mtime > 0 && mtime < 253_402_300_799 {
        mtime
    } else {
        0
    };
    let full_path = if parent.ends_with('/') {
        format!("{parent}{name}")
    } else {
        format!("{parent}/{name}")
    };
    AdbEntry {
        name: name.to_string(),
        full_path,
        is_directory: kind == TYPE_DIR,
        is_symlink: kind == TYPE_LNK,
        size,
        modified,
        mode,
    }
}

pub fn leaf_name(path: &str) -> String {
    if path.is_empty() {
        return String::new();
    }
    let trimmed = path.trim_end_matches('/');
    if trimmed.is_empty() {
        return "/".to_string();
    }
    match trimmed.rfind('/') {
        Some(index) => trimmed[index + 1..].to_string(),
        None => trimmed.to_string(),
    }
}

pub fn parent_path(path: &str) -> String {
    let trimmed = path.trim_end_matches('/');
    if trimmed.is_empty() {
        return "/".to_string();
    }
    match trimmed.rfind('/') {
        Some(0) | None => "/".to_string(),
        Some(index) => trimmed[..index].to_string(),
    }
}

fn errno_to_kind(errno: i32) -> AdbErrorKind {
    match errno {
        2 => AdbErrorKind::PathNotFound,          // ENOENT
        13 | 1 => AdbErrorKind::PermissionDenied, // EACCES / EPERM
        20 => AdbErrorKind::NotADirectory,        // ENOTDIR
        17 => AdbErrorKind::AlreadyExists,        // EEXIST
        39 => AdbErrorKind::DirectoryNotEmpty,    // ENOTEMPTY
        28 => AdbErrorKind::DiskFull,             // ENOSPC
        30 => AdbErrorKind::ReadOnly,             // EROFS
        _ => AdbErrorKind::IoError,
    }
}

fn errno_message(errno: i32) -> String {
    match errno {
        2 => "文件或目录不存在".to_string(),
        13 => "权限不足".to_string(),
        1 => "操作不被允许".to_string(),
        20 => "路径中包含非目录项".to_string(),
        21 => "目标是目录".to_string(),
        17 => "目标已存在".to_string(),
        39 => "目录非空".to_string(),
        28 => "设备空间不足".to_string(),
        30 => "只读文件系统".to_string(),
        16 => "设备忙".to_string(),
        5 => "I/O 错误".to_string(),
        other => format!("错误码 {other}"),
    }
}

/// 把 ADB sync 的 DATA 帧包装成只读流：全程流式，不会把整个文件读进内存。
pub struct RecvStream {
    stream: TcpStream,
    length: i64,
    payload: Vec<u8>,
    payload_offset: usize,
    payload_count: usize,
    eof: bool,
    position: i64,
}

impl RecvStream {
    fn new(stream: TcpStream, length: i64) -> Self {
        Self {
            stream,
            length: length.max(0),
            payload: Vec::new(),
            payload_offset: 0,
            payload_count: 0,
            eof: false,
            position: 0,
        }
    }

    pub fn len_hint(&self) -> i64 {
        self.length
    }

    pub fn position(&self) -> i64 {
        self.position
    }

    /// 关闭底层连接（丢弃剩余数据）。
    pub fn close(self) {
        drop(self.stream);
    }
}

impl Read for RecvStream {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        if buffer.is_empty() {
            return Ok(0);
        }
        loop {
            if self.payload_offset < self.payload_count {
                let available = self.payload_count - self.payload_offset;
                let take = available.min(buffer.len());
                buffer[..take].copy_from_slice(&self.payload[self.payload_offset..self.payload_offset + take]);
                self.payload_offset += take;
                self.position += take as i64;
                return Ok(take);
            }

            if self.eof {
                return Ok(0);
            }

            let mut header = [0u8; 8];
            let mut filled = 0usize;
            while filled < 8 {
                match self.stream.read(&mut header[filled..]) {
                    Ok(0) => {
                        if filled == 0 {
                            self.eof = true;
                            return Ok(0);
                        }
                        self.eof = true;
                        return Ok(0);
                    }
                    Ok(n) => filled += n,
                    Err(e) => return Err(e),
                }
            }

            let id = &header[0..4];
            let length = wire::read_i32_le(&header[4..8]);

            if id == b"DONE" {
                self.eof = true;
                return Ok(0);
            }

            if id == b"FAIL" {
                let mut message = String::new();
                if length > 0 && length < 64 * 1024 {
                    let mut buf = vec![0u8; length as usize];
                    if self.stream.read_exact(&mut buf).is_ok() {
                        message = String::from_utf8_lossy(&buf).trim_end_matches('\0').to_string();
                    }
                }
                let err = AdbError::from_device_message(&message, Some("读取文件失败"));
                return Err(std::io::Error::other(err));
            }

            if id != b"DATA" {
                let err = AdbError::new(
                    AdbErrorKind::ProtocolError,
                    format!("RECV 应答异常: {}", String::from_utf8_lossy(id)),
                );
                return Err(std::io::Error::other(err.message));
            }

            if length < 0 || length as usize > MAX_FRAME_SIZE {
                let err = AdbError::new(
                    AdbErrorKind::ProtocolError,
                    format!("RECV 帧长度异常: {length}"),
                );
                return Err(std::io::Error::other(err.message));
            }

            if length == 0 {
                self.eof = true;
                return Ok(0);
            }

            self.payload.resize(length as usize, 0);
            self.stream.read_exact(&mut self.payload)?;
            self.payload_offset = 0;
            self.payload_count = length as usize;
        }
    }
}
