//! 设备会话集合：负责配置持久化与会话创建 / 销毁。

use std::sync::{Arc, Mutex};

use crate::adb::AdbServerClient;
use crate::config::{AppConfig, ConfigStore, DeviceConfig};
use crate::i18n;
use crate::log::AppLog;
use crate::paths;
use crate::session::{DeviceSession, SessionState};

type ConfigHandle = Arc<Mutex<AppConfig>>;

pub struct DeviceSessionManager {
    log: Arc<AppLog>,
    config: ConfigHandle,
    server: Arc<AdbServerClient>,
    sessions: Mutex<Vec<Arc<DeviceSession>>>,
    changed: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
}

impl DeviceSessionManager {
    pub fn new(log: Arc<AppLog>, config: ConfigHandle, server: Arc<AdbServerClient>) -> Arc<Self> {
        // adb.exe 路径未配置时自动定位一次。
        if server.adb_exe().is_none() {
            let configured = config.lock().ok().and_then(|c| c.adb_path.clone());
            server.set_adb_exe(paths::find_adb(configured.as_deref()));
        }

        Arc::new(Self {
            log,
            config,
            server,
            sessions: Mutex::new(Vec::new()),
            changed: Mutex::new(None),
        })
    }

    pub fn log(&self) -> &Arc<AppLog> {
        &self.log
    }

    pub fn config(&self) -> &ConfigHandle {
        &self.config
    }

    pub fn server(&self) -> &Arc<AdbServerClient> {
        &self.server
    }

    pub fn set_changed_callback(&self, callback: impl Fn() + Send + Sync + 'static) {
        if let Ok(mut guard) = self.changed.lock() {
            *guard = Some(Arc::new(callback));
        }
    }

    fn notify_changed(&self) {
        let callback = self.changed.lock().ok().and_then(|g| g.clone());
        if let Some(callback) = callback {
            callback();
        }
    }

    pub fn sessions(&self) -> Vec<Arc<DeviceSession>> {
        self.sessions
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default()
    }

    /// 按配置创建设备会话（不自动连接）。
    pub fn load_from_config(self: &Arc<Self>) {
        let devices = self
            .config
            .lock()
            .map(|c| c.devices.clone())
            .unwrap_or_default();
        let mut sessions = self.sessions.lock().unwrap_or_else(|p| p.into_inner());
        for device in devices {
            sessions.push(self.create_session(device));
        }
        drop(sessions);
        self.notify_changed();
    }

    fn create_session(self: &Arc<Self>, config: DeviceConfig) -> Arc<DeviceSession> {
        let manager = Arc::clone(self);
        let callback = move || manager.notify_changed();
        DeviceSession::new(self.server.clone(), config, self.log.clone(), callback)
    }

    pub fn add_device(self: &Arc<Self>, config: DeviceConfig) -> Arc<DeviceSession> {
        let existing = self
            .sessions()
            .into_iter()
            .find(|s| s.endpoint().eq_ignore_ascii_case(&config.endpoint));
        if let Some(existing) = existing {
            existing.update_config(config);
            return existing;
        }

        let session = self.create_session(config.clone());
        self.sessions
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(session.clone());
        if let Ok(mut cfg) = self.config.lock() {
            cfg.devices.push(config);
        }
        self.save_config();
        self.notify_changed();
        session
    }

    pub fn remove_device(&self, session: &Arc<DeviceSession>) {
        session.dispose();
        let endpoint = session.endpoint();
        if let Ok(mut sessions) = self.sessions.lock() {
            sessions.retain(|s| !s.endpoint().eq_ignore_ascii_case(&endpoint));
        }
        if let Ok(mut cfg) = self.config.lock() {
            cfg.devices.retain(|d| !d.endpoint.eq_ignore_ascii_case(&endpoint));
        }
        self.save_config();
        self.notify_changed();
    }

    /// 启动时连接所有标记了自动连接的设备。
    pub fn connect_auto(self: &Arc<Self>) {
        for session in self.sessions() {
            if !session.config().auto_connect {
                continue;
            }
            let endpoint = session.endpoint();
            session.connect();
            if session.config().auto_mount && session.state() == SessionState::Connected {
                if let Err(message) = session.mount() {
                    self.log
                        .warn("会话", format!("自动挂载 {endpoint} 失败: {message}"));
                }
            }
        }
    }

    pub fn save_config(&self) {
        // 会话里的配置（备注、挂载根、盘符、自动连接/挂载等）在运行期可能已经改过，
        // 落盘前把它们同步回 AppConfig，避免界面上的修改在重启后丢失。
        {
            let sessions = self.sessions();
            if let Ok(mut cfg) = self.config.lock() {
                for session in &sessions {
                    let sc = session.config();
                    if let Some(entry) = cfg
                        .devices
                        .iter_mut()
                        .find(|d| d.endpoint.eq_ignore_ascii_case(&sc.endpoint))
                    {
                        *entry = sc;
                    }
                }
            }
        }
        let config = match self.config.lock() {
            Ok(cfg) => cfg.clone(),
            Err(_) => return,
        };
        paths::ensure_created();
        if let Err(ex) = ConfigStore::save(&paths::config_file(), &config) {
            self.log.warn("配置", format!("保存配置失败: {ex}"));
        }
    }

    pub fn dispose(&self) {
        for session in self.sessions() {
            session.dispose();
        }
        self.sessions
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clear();
        self.save_config();
        let _ = i18n::t("app.title");
    }
}
