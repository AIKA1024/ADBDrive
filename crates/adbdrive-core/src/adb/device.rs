//! 一个已连通的 ADB 设备通道：按需开 transport，屏蔽 v1/v2 差异。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use super::server::AdbServerClient;
use super::sync::AdbSyncer;
use super::transport::AdbShellResult;
use super::wire::{AdbDeviceInfo, AdbError, AdbErrorKind};
use crate::log::AppLog;

/// 元数据类操作（stat / list / shell 小命令）的超时。
pub const METADATA_TIMEOUT: Duration = Duration::from_secs(15);
/// 数据传输类操作（RECV / SEND）的超时。
pub const TRANSFER_TIMEOUT: Duration = Duration::from_secs(60);
/// shell 命令的超时。
pub const SHELL_TIMEOUT: Duration = Duration::from_secs(30);

pub struct AdbDeviceConnection {
    server: Arc<AdbServerClient>,
    log: Arc<AppLog>,
    serial: String,
    info: Mutex<AdbDeviceInfo>,
    supports_sync_v2: AtomicBool,
    supports_shell_v2: AtomicBool,
}

impl AdbDeviceConnection {
    pub fn new(server: Arc<AdbServerClient>, info: AdbDeviceInfo, log: Arc<AppLog>) -> Self {
        Self {
            server,
            log,
            serial: info.serial.clone(),
            info: Mutex::new(info),
            supports_sync_v2: AtomicBool::new(false),
            supports_shell_v2: AtomicBool::new(false),
        }
    }

    pub fn serial(&self) -> &str {
        &self.serial
    }

    pub fn info(&self) -> AdbDeviceInfo {
        self.info.lock().map(|g| g.clone()).unwrap_or_else(|p| p.into_inner().clone())
    }

    pub fn display_name(&self) -> String {
        self.info().display_name()
    }

    pub fn refresh_info(&self, info: AdbDeviceInfo) {
        if let Ok(mut guard) = self.info.lock() {
            *guard = info;
        }
    }

    pub fn supports_sync_v2(&self) -> bool {
        self.supports_sync_v2.load(Ordering::Relaxed)
    }

    pub fn supports_shell_v2(&self) -> bool {
        self.supports_shell_v2.load(Ordering::Relaxed)
    }

    /// 读取设备 feature 列表，决定使用 sync v2 / shell v2。
    pub fn load_features(&self) {
        let features = self.server.get_features(&self.serial);
        let sync_v2 = features.contains("stat_v2") && features.contains("ls_v2");
        let shell_v2 = features.contains("shell_v2");
        self.supports_sync_v2.store(sync_v2, Ordering::Relaxed);
        self.supports_shell_v2.store(shell_v2, Ordering::Relaxed);
        self.log.debug(
            "ADB",
            format!(
                "设备 {} features: sync_v2={sync_v2}, shell_v2={shell_v2}",
                self.serial
            ),
        );
    }

    /// 打开一条 sync 连接。
    pub fn open_sync(&self, timeout: Duration) -> Result<AdbSyncer, AdbError> {
        let transport = self.server.open_transport(&self.serial, timeout)?;
        transport.open_sync(self.supports_sync_v2())
    }

    /// 执行一条 shell 命令。
    pub fn shell(&self, command: &str) -> Result<AdbShellResult, AdbError> {
        let transport = self.server.open_transport(&self.serial, SHELL_TIMEOUT)?;
        match transport.shell(command, self.supports_shell_v2()) {
            Ok(result) => Ok(result),
            Err(ex) if ex.kind == AdbErrorKind::ProtocolError && self.supports_shell_v2() => {
                // 少数设备会谎报 shell_v2，回退一次。
                self.supports_shell_v2.store(false, Ordering::Relaxed);
                self.log.warn(
                    "ADB",
                    format!("设备 {} shell v2 不可用，回退到传统 shell", self.serial),
                );
                let transport = self.server.open_transport(&self.serial, SHELL_TIMEOUT)?;
                transport.shell(command, false)
            }
            Err(ex) => Err(ex),
        }
    }

    /// 执行命令并要求成功，失败时返回带 stderr 的错误。
    pub fn execute(&self, command: &str) -> Result<String, AdbError> {
        let result = self.shell(command)?;
        if !result.success() {
            let message = if result.stderr.trim().is_empty() {
                result.stdout.clone()
            } else {
                result.stderr.clone()
            };
            return Err(AdbError::from_device_message(
                message.trim(),
                Some(&format!("命令失败: {command}")),
            ));
        }
        Ok(result.stdout)
    }
}
