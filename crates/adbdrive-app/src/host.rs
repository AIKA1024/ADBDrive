//! 应用的组合根：日志、配置、ADB server 客户端、会话管理器与到界面的事件通道。

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};

use adbdrive_core::adb::AdbServerClient;
use adbdrive_core::config::{AppConfig, ConfigStore};
use adbdrive_core::i18n;
use adbdrive_core::log::{AppLog, LogEntry};
use adbdrive_core::manager::DeviceSessionManager;
use adbdrive_core::mount::{DokanStatusInfo, DokanSupport};
use adbdrive_core::paths;

use cpui::Waker;

use crate::app::AdbDriveApp;

/// 后台线程投递给界面线程的事件。
pub enum UiEvent {
    /// 新日志。
    Log(LogEntry),
    /// 仅要求重绘（会话状态变化等）。
    Wake,
    /// 托盘 / 单实例请求显示主窗口。
    ShowMain,
    /// 托盘请求退出。
    Exit,
    /// 在界面线程执行的收尾动作。
    Action(Box<dyn FnOnce(&mut AdbDriveApp) + Send>),
}

pub struct Host {
    pub log: Arc<AppLog>,
    pub config: Arc<Mutex<AppConfig>>,
    pub server: Arc<AdbServerClient>,
    pub manager: Arc<DeviceSessionManager>,
    pub adb_path: Option<String>,
    pub dokan_status: DokanStatusInfo,
    pub config_path: PathBuf,
    tx: Sender<UiEvent>,
    waker: Mutex<Option<Waker>>,
    shutdown_done: AtomicBool,
    log_bound: AtomicBool,
}

impl Host {
    pub fn new(tx: Sender<UiEvent>) -> Arc<Self> {
        paths::ensure_created();
        let log = Arc::new(AppLog::new(Some(paths::log_dir()), 4000));
        let config = ConfigStore::load(&paths::config_file());
        // 语言要在创建任何界面之前生效，否则首帧会用默认语言渲染。
        i18n::apply_id(config.language.as_deref());

        let adb_path = paths::find_adb(config.adb_path.as_deref());
        let server = Arc::new(AdbServerClient::new(log.clone(), adb_path.clone()));
        let config_handle = Arc::new(Mutex::new(config));
        let manager = DeviceSessionManager::new(log.clone(), config_handle.clone(), server.clone());
        let dokan_status = DokanSupport::check();

        let host = Arc::new(Self {
            log,
            config: config_handle,
            server,
            manager,
            adb_path,
            dokan_status,
            config_path: paths::config_file(),
            tx,
            waker: Mutex::new(None),
            shutdown_done: AtomicBool::new(false),
            log_bound: AtomicBool::new(false),
        });

        {
            let weak = Arc::downgrade(&host);
            host.manager.set_changed_callback(move || {
                if let Some(host) = weak.upgrade() {
                    host.notify(UiEvent::Wake);
                }
            });
        }

        let config_text = host
            .config
            .lock()
            .ok()
            .and_then(|c| c.language.clone())
            .unwrap_or_else(|| "system".to_string());
        let _ = config_text;

        host.log.info(
            "启动",
            format!(
                "ADBDrive 启动，adb={}，{}",
                host.adb_path.clone().unwrap_or_else(|| "<未找到>".to_string()),
                host.dokan_status.text()
            ),
        );
        host.manager.load_from_config();
        host
    }

    /// 开始把新日志转发给界面事件队列。
    ///
    /// 必须在界面用 `AppLog::snapshot()` 灌好初始日志之后再调用：先转发后快照的话，
    /// 启动阶段产生的同一条日志（快照里有一份 + 事件队列里又有一份）会在界面显示两遍。
    pub fn bind_log_listener(self: &Arc<Self>) {
        if self.log_bound.swap(true, Ordering::SeqCst) {
            return;
        }
        let weak = Arc::downgrade(self);
        self.log.add_listener(move |entry| {
            if let Some(host) = weak.upgrade() {
                host.notify(UiEvent::Log(entry.clone()));
            }
        });
    }

    pub fn set_waker(&self, waker: Waker) {
        if let Ok(mut guard) = self.waker.lock() {
            *guard = Some(waker);
        }
    }

    pub fn notify(&self, event: UiEvent) {
        let _ = self.tx.send(event);
        let waker = self.waker.lock().ok().and_then(|g| g.clone());
        if let Some(waker) = waker {
            waker.wake();
        }
    }

    /// 让界面线程执行一个收尾动作。
    pub fn post(&self, action: impl FnOnce(&mut AdbDriveApp) + Send + 'static) {
        self.notify(UiEvent::Action(Box::new(action)));
    }

    pub fn save_config(&self) {
        self.manager.save_config();
    }

    /// 启动后的后台初始化：确保 adb server 可用并连接自动连接设备。
    pub fn initialize(self: &Arc<Self>) {
        let host = Arc::clone(self);
        std::thread::Builder::new()
            .name("ADBDrive.Init".to_string())
            .spawn(move || {
                if !host.server.ensure_server() {
                    host.log.warn("启动", "adb server 不可用");
                }
                host.manager.connect_auto();
                host.notify(UiEvent::Wake);
            })
            .ok();
    }

    pub fn shutdown(&self) {
        if self.shutdown_done.swap(true, Ordering::SeqCst) {
            return;
        }
        self.manager.dispose();
        self.log.info("退出", "ADBDrive 已退出");
        self.log.dispose();
    }
}
