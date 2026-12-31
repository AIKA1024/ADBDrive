//! 与本机 ADB server（默认 127.0.0.1:5037）通信的客户端。

use std::collections::HashSet;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use super::transport::AdbTransport;
use super::wire::{self, AdbDeviceInfo, AdbDeviceState, AdbError, AdbErrorKind};
use super::AdbConnectResult;
use crate::i18n;
use crate::log::AppLog;

pub const DEFAULT_SERVER_PORT: u16 = 5037;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
/// 控制类操作（devices / features / connect）的读写超时。
pub const CONTROL_TIMEOUT: Duration = Duration::from_secs(15);

pub struct AdbServerClient {
    log: std::sync::Arc<AppLog>,
    host: String,
    port: u16,
    adb_exe: Mutex<Option<String>>,
    /// 串行化「确保 server 在跑」：启动时初始化线程和界面刷新可能同时触发，
    /// 并发 ping 失败会各拉起一个 `adb start-server`（弹两个控制台窗口）。
    start_lock: Mutex<()>,
}

impl AdbServerClient {
    pub fn new(log: std::sync::Arc<AppLog>, adb_exe: Option<String>) -> Self {
        Self {
            log,
            host: "127.0.0.1".to_string(),
            port: DEFAULT_SERVER_PORT,
            adb_exe: Mutex::new(adb_exe),
            start_lock: Mutex::new(()),
        }
    }

    pub fn adb_exe(&self) -> Option<String> {
        self.adb_exe.lock().ok().and_then(|g| g.clone())
    }

    pub fn set_adb_exe(&self, path: Option<String>) {
        if let Ok(mut guard) = self.adb_exe.lock() {
            *guard = path;
        }
    }

    pub fn endpoint(&self) -> String {
        format!("{}:{}", self.host, self.port)
    }

    /// 探测 server 是否在监听。不做重试。
    pub fn ping(&self) -> bool {
        self.open_socket(CONTROL_TIMEOUT).is_ok()
    }

    /// 确保 adb server 在运行；必要时拉起 adb.exe start-server。
    pub fn ensure_server(&self) -> bool {
        // 同一时刻只允许一个线程探测 / 拉起 server；后来者拿到锁后重新 ping 即可复用。
        let _guard = self.start_lock.lock().unwrap_or_else(|poison| poison.into_inner());
        if self.ping() {
            return true;
        }

        let exe = self.adb_exe();
        let Some(exe) = exe.filter(|p| !p.trim().is_empty() && std::path::Path::new(p).is_file()) else {
            self.log.error(
                "ADB",
                format!(
                    "adb server 未运行，且找不到 adb.exe（路径: {}）",
                    self.adb_exe().unwrap_or_else(|| "<空>".to_string())
                ),
            );
            return false;
        };

        self.log.info("ADB", format!("启动 adb server: {exe} start-server"));
        let mut command = Command::new(&exe);
        command
            .arg("start-server")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            // CREATE_NO_WINDOW：GUI 进程拉起控制台程序（adb.exe）时不要弹黑框。
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            command.creation_flags(CREATE_NO_WINDOW);
        }
        let spawned = command.spawn();

        match spawned {
            Ok(mut child) => {
                let deadline = Instant::now() + Duration::from_secs(10);
                loop {
                    match child.try_wait() {
                        Ok(Some(_)) => break,
                        Ok(None) if Instant::now() < deadline => {
                            std::thread::sleep(Duration::from_millis(50));
                        }
                        _ => {
                            let _ = child.kill();
                            break;
                        }
                    }
                }
            }
            Err(ex) => {
                self.log.error("ADB", format!("启动 adb server 失败: {ex}"));
                return false;
            }
        }

        // 端口就绪需要一点时间，最多等 5 秒。
        for _ in 0..25 {
            if self.ping() {
                self.log.info("ADB", "adb server 已就绪");
                return true;
            }
            std::thread::sleep(Duration::from_millis(200));
        }

        false
    }

    pub fn get_server_version(&self) -> Result<String, AdbError> {
        let mut stream = self.open_socket(CONTROL_TIMEOUT)?;
        wire::send_request_checked(&mut stream, "host:version")?;
        wire::read_message(&mut stream)
    }

    /// 读取 adb devices -l 列表。
    pub fn list_devices(&self) -> Result<Vec<AdbDeviceInfo>, AdbError> {
        let mut stream = self.open_socket(CONTROL_TIMEOUT)?;
        wire::send_request_checked(&mut stream, "host:devices-l")?;
        let text = wire::read_message(&mut stream)?;
        Ok(parse_devices(&text))
    }

    /// 读取指定设备的 feature 列表（用于判断 stat_v2 / ls_v2 是否可用）。
    pub fn get_features(&self, serial: &str) -> HashSet<String> {
        let mut result = HashSet::new();
        let attempt = || -> Result<String, AdbError> {
            let mut stream = self.open_socket(CONTROL_TIMEOUT)?;
            wire::send_request_checked(&mut stream, &format!("host-serial:{serial}:features"))?;
            wire::read_message(&mut stream)
        };
        match attempt() {
            Ok(text) => {
                for feature in text.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                    result.insert(feature.to_ascii_lowercase());
                }
            }
            Err(ex) => {
                self.log.debug("ADB", format!("读取设备 {serial} features 失败: {ex}"));
            }
        }
        result
    }

    /// adb connect host:port。返回设备端返回的原始消息。
    pub fn connect(&self, endpoint: &str) -> AdbConnectResult {
        let attempt = || -> Result<String, AdbError> {
            let mut stream = self.open_socket(CONTROL_TIMEOUT)?;
            wire::send_request_checked(&mut stream, &format!("host:connect:{endpoint}"))?;
            wire::read_message(&mut stream)
        };
        match attempt() {
            Ok(message) => {
                let lower = message.to_ascii_lowercase();
                let success = lower.contains("connected to")
                    && !lower.contains("failed")
                    && !lower.contains("cannot");
                self.log.info("ADB", format!("connect {endpoint} => {message}"));
                AdbConnectResult {
                    success,
                    endpoint: endpoint.to_string(),
                    message,
                }
            }
            Err(ex) => {
                self.log.warn("ADB", format!("connect {endpoint} 失败: {ex}"));
                AdbConnectResult {
                    success: false,
                    endpoint: endpoint.to_string(),
                    message: ex.message,
                }
            }
        }
    }

    pub fn disconnect(&self, endpoint: &str) {
        let attempt = || -> Result<String, AdbError> {
            let mut stream = self.open_socket(CONTROL_TIMEOUT)?;
            wire::send_request_checked(&mut stream, &format!("host:disconnect:{endpoint}"))?;
            wire::read_message(&mut stream)
        };
        match attempt() {
            Ok(message) => self.log.info("ADB", format!("disconnect {endpoint} => {message}")),
            Err(ex) => self.log.debug("ADB", format!("disconnect {endpoint} 异常: {ex}")),
        }
    }

    /// 打开一条 transport（等价于把连接切到某个设备）。
    /// `timeout` 是之后读写操作的 socket 超时（元数据 15s / 传输 60s）。
    pub fn open_transport(&self, serial: &str, timeout: Duration) -> Result<AdbTransport, AdbError> {
        let mut stream = self.open_socket(timeout)?;
        wire::send_request_checked(&mut stream, &format!("host:transport:{serial}"))?;
        Ok(AdbTransport::new(serial, stream))
    }

    fn open_socket(&self, timeout: Duration) -> Result<TcpStream, AdbError> {
        let addr: SocketAddr = (self.host.as_str(), self.port)
            .to_socket_addrs()
            .ok()
            .and_then(|mut it| it.next())
            .ok_or_else(|| {
                AdbError::new(
                    AdbErrorKind::ServerUnavailable,
                    format!("连接 adb server {} 失败: 无法解析地址", self.endpoint()),
                )
            })?;

        let stream = TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT).map_err(|ex| {
            let kind = if matches!(ex.kind(), std::io::ErrorKind::TimedOut) {
                AdbErrorKind::ServerUnavailable
            } else {
                AdbErrorKind::ServerUnavailable
            };
            AdbError::new(
                kind,
                format!("连接 adb server {} 失败: {ex}", self.endpoint()),
            )
        })?;
        let _ = stream.set_nodelay(true);
        let _ = stream.set_read_timeout(Some(timeout));
        let _ = stream.set_write_timeout(Some(timeout));
        Ok(stream)
    }
}

/// 解析 adb devices -l 的输出。
pub fn parse_devices(text: &str) -> Vec<AdbDeviceInfo> {
    let mut devices = Vec::new();
    if text.trim().is_empty() {
        return devices;
    }
    for raw_line in text.split('\n') {
        let line = raw_line.trim_end_matches('\r').trim();
        if line.is_empty()
            || line.to_ascii_lowercase().starts_with("list of devices")
            || line.starts_with('*')
        {
            continue;
        }
        // 格式: <serial>\t<state> [key:value ...]
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() < 2 {
            continue;
        }
        let serial = parts[0].to_string();
        let state = AdbDeviceState::parse(parts[1]);
        let (mut product, mut model, mut device) = (None, None, None);
        let mut transport_id = None;
        for token in &parts[2..] {
            let Some((key, value)) = token.split_once(':') else {
                continue;
            };
            if key.is_empty() {
                continue;
            }
            match key {
                "product" => product = Some(value.to_string()),
                "model" => model = Some(value.to_string()),
                "device" => device = Some(value.to_string()),
                "transport_id" => transport_id = value.parse::<i32>().ok(),
                _ => {}
            }
        }
        devices.push(AdbDeviceInfo {
            serial,
            state,
            product,
            model,
            device,
            transport_id,
        });
    }
    devices
}

/// 设备状态在当前语言下的说明文本。
pub fn describe_state(state: AdbDeviceState) -> String {
    match state {
        AdbDeviceState::Device => i18n::t("adbState.online"),
        AdbDeviceState::Offline => i18n::t("adbState.offline"),
        AdbDeviceState::Unauthorized => i18n::t("adbState.unauthorized"),
        AdbDeviceState::Recovery => i18n::t("adbState.recovery"),
        AdbDeviceState::Bootloader => i18n::t("adbState.bootloader"),
        AdbDeviceState::Sideload => i18n::t("adbState.sideload"),
        AdbDeviceState::NoPermissions => i18n::t("adbState.noPermissions"),
        AdbDeviceState::Unknown => i18n::t("adbState.unknown"),
    }
}

/// 打开一条 transport（等价于把 socket 切到某个设备）。
#[allow(dead_code)]
pub fn escape(value: &str) -> String {
    value.replace('\r', " ").replace('\n', " ")
}

#[allow(dead_code)]
fn _assert_send_sync() {
    fn check<T: Send + Sync>() {}
    check::<AdbServerClient>();
}

#[allow(dead_code)]
fn _unused_read_write_bounds<T: Read + Write>() {}
