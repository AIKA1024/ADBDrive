//! 一条已切到指定设备的 ADB transport。每个 transport 只能承载一个服务（sync / shell / ...），
//! 因此并发操作需要各自开 transport——本机 socket 建连成本极低。

use std::io::Read;
use std::net::TcpStream;

use super::sync::AdbSyncer;
use super::wire::{self, AdbError, AdbErrorKind};

/// shell 命令执行结果。
#[derive(Clone, Debug, Default)]
pub struct AdbShellResult {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
}

impl AdbShellResult {
    pub fn success(&self) -> bool {
        self.exit_code == 0
    }

    pub fn combined(&self) -> String {
        if self.stderr.is_empty() {
            self.stdout.clone()
        } else if self.stdout.is_empty() {
            self.stderr.clone()
        } else {
            format!("{}\n{}", self.stdout, self.stderr)
        }
    }
}

pub struct AdbTransport {
    pub serial: String,
    stream: TcpStream,
    service_opened: bool,
}

impl AdbTransport {
    pub(crate) fn new(serial: &str, stream: TcpStream) -> Self {
        Self {
            serial: serial.to_string(),
            stream,
            service_opened: false,
        }
    }

    /// 在 transport 上打开一个服务（如 "sync:" / "shell,v2,raw:ls"）。
    fn open_service(&mut self, service: &str) -> Result<(), AdbError> {
        if self.service_opened {
            return Err(AdbError::new(
                AdbErrorKind::ProtocolError,
                "该 transport 已经承载了一个服务，请另开一条 transport。",
            ));
        }
        wire::send_request_checked(&mut self.stream, service)?;
        self.service_opened = true;
        Ok(())
    }

    /// 打开 sync 服务，返回持有这条连接的 sync 客户端。
    pub fn open_sync(mut self, use_v2: bool) -> Result<AdbSyncer, AdbError> {
        self.open_service("sync:")?;
        Ok(AdbSyncer::new(self.stream, use_v2))
    }

    /// 执行 shell 命令。
    pub fn shell(mut self, command: &str, use_v2: bool) -> Result<AdbShellResult, AdbError> {
        let service = if use_v2 {
            format!("shell,v2,raw:{command}")
        } else {
            format!("shell:{command}")
        };
        self.open_service(&service)?;
        run_shell(&mut self.stream, use_v2)
    }
}

/// SHELL v2 协议（带 stdout/stderr/退出码分离）与非 v2 的兼容实现。
fn run_shell(stream: &mut TcpStream, use_v2: bool) -> Result<AdbShellResult, AdbError> {
    if !use_v2 {
        let mut text = String::new();
        let mut raw = Vec::new();
        let _ = stream.read_to_end(&mut raw);
        text.push_str(&String::from_utf8_lossy(&raw));
        return Ok(AdbShellResult {
            exit_code: 0,
            stdout: text,
            stderr: String::new(),
        });
    }

    let mut stdout: Vec<u8> = Vec::new();
    let mut stderr: Vec<u8> = Vec::new();
    let mut exit_code = 0i32;
    let mut header = [0u8; 5];

    loop {
        // 先读 5 字节包头；对端关闭时按现有结果收尾。
        let mut filled = 0usize;
        while filled < 5 {
            match stream.read(&mut header[filled..]) {
                Ok(0) => {
                    return Ok(AdbShellResult {
                        exit_code,
                        stdout: String::from_utf8_lossy(&stdout).into_owned(),
                        stderr: String::from_utf8_lossy(&stderr).into_owned(),
                    });
                }
                Ok(n) => filled += n,
                Err(_) => {
                    return Ok(AdbShellResult {
                        exit_code,
                        stdout: String::from_utf8_lossy(&stdout).into_owned(),
                        stderr: String::from_utf8_lossy(&stderr).into_owned(),
                    });
                }
            }
        }

        let id = header[0];
        let length = wire::read_i32_le(&header[1..5]);
        if !(0..=(1 << 20)).contains(&length) {
            break;
        }

        let mut payload = Vec::new();
        if length > 0 {
            payload.resize(length as usize, 0);
            if stream.read_exact(&mut payload).is_err() {
                break;
            }
        }

        match id {
            1 => stdout.extend_from_slice(&payload),  // stdout
            2 => stderr.extend_from_slice(&payload),  // stderr
            3 => {
                // exit
                if let Some(first) = payload.first() {
                    exit_code = i32::from(*first);
                }
                return Ok(AdbShellResult {
                    exit_code,
                    stdout: String::from_utf8_lossy(&stdout).into_owned(),
                    stderr: String::from_utf8_lossy(&stderr).into_owned(),
                });
            }
            _ => {} // 4 = close stdin, 其他忽略
        }
    }

    Ok(AdbShellResult {
        exit_code,
        stdout: String::from_utf8_lossy(&stdout).into_owned(),
        stderr: String::from_utf8_lossy(&stderr).into_owned(),
    })
}

#[allow(dead_code)]
fn _assert_send() {
    fn check<T: Send>() {}
    check::<AdbTransport>();
}
