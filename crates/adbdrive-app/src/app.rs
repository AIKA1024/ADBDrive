//! 应用状态、后台动作与事件处理；界面绘制在 `ui.rs`。

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::mpsc::Receiver;
use std::sync::Arc;
use std::time::Instant;

use adbdrive_core::adb::{AdbDeviceInfo, AdbDeviceState};
use adbdrive_core::config::{CloseAction, DeviceConfig};
use adbdrive_core::i18n::{self, AppLanguage};
use adbdrive_core::log::{LogEntry, LogLevel};
use adbdrive_core::session::{DeviceSession, SessionState};
use cpui::{App, AppControl, Bitmap, Ui, Waker, Window};

use crate::host::{Host, UiEvent};
use crate::win;

pub const MAX_LOG_ITEMS: usize = 900;
pub const MAX_LOG_BUFFER: usize = 3000;

/// 挂在左下角的确认提示等短生命周期文案。
#[derive(Clone)]
pub struct Banner {
    pub message: String,
    pub dokan_actions: bool,
}

#[derive(Default, Clone)]
pub struct DeviceUi {
    pub editing: bool,
    pub root_draft: String,
    pub name_draft: String,
    pub error: Option<String>,
}

#[derive(Clone)]
pub struct Discovered {
    pub serial: String,
    pub name: String,
    pub state: AdbDeviceState,
    pub online: bool,
    pub saved: bool,
}

/// 文本选区端点：日志条目 id + 该行显示文本内的字节偏移。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LogPos {
    pub id: u64,
    pub offset: usize,
}

/// 日志区的拖选选区（Winc 风格：anchor 是起点，head 是光标端）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LogSelection {
    pub anchor: LogPos,
    pub head: LogPos,
}

/// 自绘日志区的一行：`text` 是显示文本（`HH:MM:SS LVL message`），
/// `time_end` / `level_start..level_end` 标出着色区间（字节偏移）。
pub struct LogPaintRow {
    pub id: u64,
    pub level: LogLevel,
    pub text: String,
    pub time_end: usize,
    pub level_start: usize,
    pub level_end: usize,
}

pub struct LogUi {
    pub buffer: VecDeque<(u64, LogEntry)>,
    pub next_id: u64,
    pub search: String,
    pub level: usize,
    pub visible: bool,
    pub selection: Option<LogSelection>,
    pub dragging: bool,
    pub copy_hint: Option<(String, Instant)>,
}

impl Default for LogUi {
    fn default() -> Self {
        Self {
            buffer: VecDeque::new(),
            next_id: 1,
            search: String::new(),
            level: 0,
            visible: true,
            selection: None,
            dragging: false,
            copy_hint: None,
        }
    }
}

impl LogUi {
    pub fn passes_level(&self, level: LogLevel) -> bool {
        passes_level(level, self.level)
    }

    pub fn passes_filter(&self, entry: &LogEntry) -> bool {
        if !self.passes_level(entry.level) {
            return false;
        }
        let term = self.search.trim();
        if term.is_empty() {
            return true;
        }
        let term = term.to_lowercase();
        entry.message.to_lowercase().contains(&term)
            || entry.category.to_lowercase().contains(&term)
            || level_name(entry.level).to_lowercase().contains(&term)
    }

    /// 当前应显示的日志（最多 MAX_LOG_ITEMS 条）。
    pub fn visible_rows(&self) -> Vec<(u64, LogEntry)> {
        let mut rows: Vec<(u64, LogEntry)> = self
            .buffer
            .iter()
            .filter(|(_, e)| self.passes_filter(e))
            .cloned()
            .collect();
        if rows.len() > MAX_LOG_ITEMS {
            rows.drain(..rows.len() - MAX_LOG_ITEMS);
        }
        rows
    }

    /// 通过级别过滤的总数（用于「命中 x / 共 y 条」）。
    pub fn filtered_total(&self) -> usize {
        self.buffer
            .iter()
            .filter(|(_, e)| self.passes_level(e.level))
            .count()
    }
}

pub fn passes_level(level: LogLevel, filter: usize) -> bool {
    match filter {
        1 => true,
        2 => level >= LogLevel::Warn,
        3 => level >= LogLevel::Error,
        _ => level >= LogLevel::Info,
    }
}

pub fn level_name(level: LogLevel) -> String {
    match level {
        LogLevel::Trace => "Trace".to_string(),
        LogLevel::Debug => "Debug".to_string(),
        LogLevel::Info => "Info".to_string(),
        LogLevel::Warn => "Warn".to_string(),
        LogLevel::Error => "Error".to_string(),
    }
}

pub struct AdbDriveApp {
    pub host: Arc<Host>,
    pub rx: Receiver<UiEvent>,
    pub banner: Option<Banner>,
    pub new_endpoint: String,
    pub new_name: String,
    pub new_root: String,
    pub new_drive: String,
    pub new_auto_connect: bool,
    pub new_auto_mount: bool,
    pub discovered: Vec<Discovered>,
    pub discovered_count: String,
    pub is_busy: bool,
    pub log: LogUi,
    pub device_ui: HashMap<String, DeviceUi>,
    pub close_action: CloseAction,
    pub ask_close: bool,
    pub start_minimized: bool,
    pub run_at_startup: bool,
    pub exiting: bool,
    pub pending_hide: bool,
    pub pending_show: bool,
    pub want_wake: bool,
    pub exit_requested: bool,
    pub refresh_requested: bool,
    pub title_language: AppLanguage,
    pub first_update: bool,
    pub hide_at_start: bool,
    pub dokan_missing: bool,
    pub waker: Option<Waker>,
    pub pending_copy: Option<String>,
    pub app_icon: Option<Bitmap>,
    /// 自绘日志区的当前帧行快照与等宽字体度量（paint 里更新、ui 里用于命中）。
    pub log_paint_rows: Vec<LogPaintRow>,
    pub log_cell_w: f32,
    pub log_viewport: cpui::Rect,
}

impl AdbDriveApp {
    pub fn new(host: Arc<Host>, rx: Receiver<UiEvent>, startup_launch: bool) -> Self {
        let (close_action, start_minimized) = host
            .config
            .lock()
            .map(|c| (c.close_action(), c.start_minimized))
            .unwrap_or((CloseAction::Ask, false));
        let dokan_missing = !host.dokan_status.installed;
        let banner = if dokan_missing {
            Some(Banner {
                message: i18n::f("banner.dokanMissing", &[host.dokan_status.text()]),
                dokan_actions: true,
            })
        } else {
            None
        };

        let mut log = LogUi::default();
        for entry in host.log.snapshot() {
            log.buffer.push_back((log.next_id, entry));
            log.next_id += 1;
        }
        while log.buffer.len() > MAX_LOG_BUFFER {
            log.buffer.pop_front();
        }
        // 初始日志已从环形缓冲取完，之后才开始把新日志作为事件转发给界面，
        // 这样启动日志不会「快照一份 + 事件一份」在界面上重复。
        host.bind_log_listener();

        let language = i18n::current();
        Self {
            title_language: language,
            host,
            rx,
            banner,
            new_endpoint: String::new(),
            new_name: String::new(),
            new_root: "/sdcard".to_string(),
            new_drive: String::new(),
            new_auto_connect: true,
            new_auto_mount: true,
            discovered: Vec::new(),
            discovered_count: "—".to_string(),
            is_busy: false,
            log,
            device_ui: HashMap::new(),
            close_action,
            ask_close: false,
            start_minimized,
            run_at_startup: win::startup_is_enabled(),
            exiting: false,
            pending_hide: false,
            pending_show: false,
            want_wake: false,
            exit_requested: false,
            refresh_requested: true,
            first_update: true,
            hide_at_start: start_minimized || startup_launch,
            dokan_missing,
            waker: None,
            pending_copy: None,
            app_icon: Bitmap::from_png(include_bytes!("../assets/app-256.png")).ok(),
            log_paint_rows: Vec::new(),
            log_cell_w: 6.6,
            log_viewport: cpui::Rect::new(0.0, 0.0, 0.0, 0.0),
        }
    }

    // ===== 事件 =====

    pub fn drain_events(&mut self, app: Option<&mut AppControl<'_>>) {
        let mut app = app;
        while let Ok(event) = self.rx.try_recv() {
            match event {
                UiEvent::Log(entry) => self.append_log(entry),
                UiEvent::Wake => {}
                UiEvent::ShowMain => {
                    if let Some(app) = app.as_deref_mut() {
                        app.show_window(Window::MAIN);
                        app.focus_window(Window::MAIN);
                    } else {
                        self.pending_show = true;
                        self.want_wake = true;
                    }
                }
                UiEvent::Exit => {
                    self.exit_requested = true;
                    if app.is_none() {
                        self.want_wake = true;
                    }
                }
                UiEvent::Action(action) => action(self),
            }
        }
    }

    pub fn append_log(&mut self, entry: LogEntry) {
        let id = self.log.next_id;
        self.log.next_id += 1;
        self.log.buffer.push_back((id, entry));
        while self.log.buffer.len() > MAX_LOG_BUFFER {
            self.log.buffer.pop_front();
        }
    }

    pub fn set_banner(&mut self, message: String, dokan_actions: bool) {
        self.banner = Some(Banner {
            message,
            dokan_actions,
        });
    }

    pub fn set_device_error(&mut self, endpoint: &str, message: Option<String>) {
        self.device_ui
            .entry(endpoint.to_string())
            .or_default()
            .error = message;
    }

    // ===== 后台动作 =====

    fn spawn(name: &str, f: impl FnOnce() + Send + 'static) {
        std::thread::Builder::new()
            .name(name.to_string())
            .spawn(f)
            .ok();
    }

    pub fn act_connect(&self, session: &Arc<DeviceSession>) {
        let session = session.clone();
        Self::spawn("ADBDrive.Connect", move || session.connect());
    }

    pub fn act_mount(&self, session: &Arc<DeviceSession>) {
        let session = session.clone();
        let host = self.host.clone();
        let endpoint = session.endpoint();
        Self::spawn("ADBDrive.Mount", move || {
            if let Err(message) = session.mount() {
                let endpoint = endpoint.clone();
                host.post(move |app| app.set_device_error(&endpoint, Some(message)));
            }
        });
    }

    pub fn act_unmount(&self, session: &Arc<DeviceSession>) {
        let session = session.clone();
        let host = self.host.clone();
        let endpoint = session.endpoint();
        let _ = (&host, &endpoint);
        Self::spawn("ADBDrive.Unmount", move || {
            session.unmount(None);
        });
    }

    pub fn act_disconnect(&self, session: &Arc<DeviceSession>) {
        let session = session.clone();
        Self::spawn("ADBDrive.Disconnect", move || session.disconnect());
    }

    pub fn act_remove(&self, session: &Arc<DeviceSession>) {
        let session = session.clone();
        let manager = self.host.manager.clone();
        Self::spawn("ADBDrive.Remove", move || {
            session.disconnect();
            manager.remove_device(&session);
        });
    }

    pub fn act_open_drive(&self, letter: char) {
        win::open_folder(&format!("{letter}:"));
    }

    pub fn act_apply_root(&self, session: &Arc<DeviceSession>, root: String) {
        let session = session.clone();
        let host = self.host.clone();
        let endpoint = session.endpoint();
        Self::spawn("ADBDrive.RootPath", move || {
            let (ok, message) = session.change_root_path(&root);
            if ok {
                host.save_config();
            } else {
                let endpoint = endpoint.clone();
                host.post(move |app| app.set_device_error(&endpoint, Some(message)));
            }
            host.notify(UiEvent::Wake);
        });
    }

    pub fn update_session_config(
        &self,
        session: &Arc<DeviceSession>,
        change: impl FnOnce(&mut DeviceConfig),
    ) {
        let mut config = session.config();
        change(&mut config);
        session.update_config(config);
        self.host.save_config();
        self.host.notify(UiEvent::Wake);
    }

    /// 刷新「ADB 设备」列表（后台执行）。
    pub fn refresh_discovered(&self) {
        let server = self.host.server.clone();
        let host = self.host.clone();
        let manager = self.host.manager.clone();
        Self::spawn("ADBDrive.Discover", move || {
            if !server.ensure_server() {
                let text = i18n::t("devices.serverUnavailable");
                host.post(move |app| app.discovered_count = text);
                return;
            }
            match server.list_devices() {
                Ok(devices) => {
                    let saved: HashSet<String> = manager
                        .sessions()
                        .iter()
                        .map(|s| s.endpoint().to_lowercase())
                        .collect();
                    let items: Vec<Discovered> = devices
                        .iter()
                        .map(|d: &AdbDeviceInfo| Discovered {
                            serial: d.serial.clone(),
                            name: d
                                .model
                                .clone()
                                .or_else(|| d.device.clone())
                                .unwrap_or_else(|| d.serial.clone()),
                            state: d.state,
                            online: d.is_online(),
                            saved: saved.contains(&d.serial.to_lowercase()),
                        })
                        .collect();
                    let count = if items.is_empty() {
                        i18n::t("devices.discoveredNone")
                    } else {
                        i18n::count("devices.discoveredCount", items.len() as i64)
                    };
                    host.post(move |app| {
                        app.discovered = items;
                        app.discovered_count = count;
                    });
                }
                Err(ex) => {
                    host.log.warn("ADB", format!("读取设备列表失败: {}", ex.message));
                    let text = i18n::t("devices.discoveredError");
                    host.post(move |app| app.discovered_count = text);
                }
            }
        });
    }

    /// 添加设备并连接（可选自动挂载），对应原版 AddAndMountAsync。
    pub fn add_and_mount(&mut self, config: DeviceConfig) {
        let manager = self.host.manager.clone();
        let host = self.host.clone();
        let auto_mount = config.auto_mount;
        self.is_busy = true;
        Self::spawn("ADBDrive.AddDevice", move || {
            let session = manager.add_device(config);
            session.connect();
            let mut banner: Option<String> = None;
            if session.state() == SessionState::Connected && auto_mount {
                if let Err(message) = session.mount() {
                    banner = Some(i18n::f("mount.failed", &[message]));
                }
            } else if session.state() == SessionState::Unauthorized {
                banner = Some(i18n::t("banner.unauthorized"));
            } else if matches!(session.state(), SessionState::Error | SessionState::Offline) {
                banner = Some(session.status_text());
            }
            manager.save_config();
            if let Some(message) = banner {
                host.post(move |app| app.set_banner(message, false));
            }
            host.notify(UiEvent::Wake);
            // 刷新发现列表
            let discover_host = host.clone();
            let server = host.server.clone();
            let manager = host.manager.clone();
            if let Ok(devices) = server.list_devices() {
                let saved: HashSet<String> = manager
                    .sessions()
                    .iter()
                    .map(|s| s.endpoint().to_lowercase())
                    .collect();
                let items: Vec<Discovered> = devices
                    .iter()
                    .map(|d| Discovered {
                        serial: d.serial.clone(),
                        name: d
                            .model
                            .clone()
                            .or_else(|| d.device.clone())
                            .unwrap_or_else(|| d.serial.clone()),
                        state: d.state,
                        online: d.is_online(),
                        saved: saved.contains(&d.serial.to_lowercase()),
                    })
                    .collect();
                let count = if items.is_empty() {
                    i18n::t("devices.discoveredNone")
                } else {
                    i18n::count("devices.discoveredCount", items.len() as i64)
                };
                discover_host.post(move |app| {
                    app.discovered = items;
                    app.discovered_count = count;
                    app.is_busy = false;
                });
                discover_host.notify(UiEvent::Wake);
            } else {
                discover_host.post(|app| app.is_busy = false);
            }
        });
    }

    pub fn act_add_device(&mut self) {
        let endpoint = normalize_endpoint(&self.new_endpoint);
        if endpoint.is_empty() {
            self.banner = Some(Banner {
                message: i18n::t("banner.needEndpoint"),
                dokan_actions: false,
            });
            return;
        }
        let mut root = if self.new_root.trim().is_empty() {
            "/sdcard".to_string()
        } else {
            self.new_root.trim().to_string()
        };
        if !root.starts_with('/') {
            root.insert(0, '/');
        }
        let config = DeviceConfig {
            endpoint,
            display_name: if self.new_name.trim().is_empty() {
                None
            } else {
                Some(self.new_name.trim().to_string())
            },
            root_path: root,
            drive_letter: if self.new_drive.is_empty() {
                None
            } else {
                Some(self.new_drive.clone())
            },
            auto_connect: self.new_auto_connect,
            auto_mount: self.new_auto_mount,
            use_cache: true,
        };
        self.add_and_mount(config);
        self.new_endpoint.clear();
        self.new_name.clear();
    }

    pub fn act_mount_discovered(&mut self, item: &Discovered) {
        let existing = self
            .host
            .manager
            .sessions()
            .into_iter()
            .find(|s| s.endpoint().eq_ignore_ascii_case(&item.serial));
        if let Some(session) = existing {
            let host = self.host.clone();
            Self::spawn("ADBDrive.DiscoveredMount", move || {
                session.connect();
                if session.state() == SessionState::Connected {
                    if let Err(message) = session.mount() {
                        host.post(move |app| app.set_banner(message, false));
                    }
                }
                host.notify(UiEvent::Wake);
            });
            return;
        }
        self.add_and_mount(DeviceConfig {
            endpoint: item.serial.clone(),
            root_path: "/sdcard".to_string(),
            auto_connect: true,
            auto_mount: true,
            use_cache: true,
            ..DeviceConfig::default()
        });
    }

    pub fn apply_settings(
        &mut self,
        session: &Arc<DeviceSession>,
        name_draft: &str,
        root_draft: &str,
    ) {
        let name = name_draft.trim();
        let new_name = if name.is_empty() {
            None
        } else {
            Some(name.to_string())
        };
        let current = session.config();
        if current.display_name != new_name {
            self.update_session_config(session, |cfg| cfg.display_name = new_name);
        }
        let normalized = DeviceSession::normalize_root_path(Some(root_draft));
        if normalized != session.config().root_path
            || session.state() == SessionState::Error
        {
            self.act_apply_root(session, normalized);
        }
    }

    pub fn pending_copy_text(&mut self) -> Option<String> {
        self.pending_copy.take()
    }
}

pub fn normalize_endpoint(input: &str) -> String {
    let text = input.trim();
    if text.is_empty() {
        return String::new();
    }
    let dots = text.chars().filter(|c| *c == '.').count();
    if !text.contains(':') && dots == 3 {
        return format!("{text}:5555");
    }
    text.to_string()
}

impl App for AdbDriveApp {
    fn ui(&mut self, ui: &mut Ui<'_>) {
        self.host.set_waker(ui.waker());
        self.waker = Some(ui.waker());
        self.drain_events(None);

        let language = i18n::current();
        if language != self.title_language {
            self.title_language = language;
            ui.title(i18n::t("app.title"));
        }

        if self.refresh_requested {
            self.refresh_requested = false;
            self.refresh_discovered();
        }

        if let Some(text) = self.pending_copy_text() {
            ui.copy_text(text);
        }

        self.draw(ui);

        if self.want_wake {
            self.want_wake = false;
            ui.request_repaint();
            ui.waker().wake();
        }
    }

    fn paint(&mut self, tag: u32, frame: &mut cpui::Frame<'_>, rect: cpui::Rect) {
        if tag == crate::ui::LOG_PAINT_TAG {
            self.paint_log(frame, rect);
        }
    }

    fn update(&mut self, app: &mut AppControl<'_>) {
        self.host.set_waker(app.waker());
        self.drain_events(Some(app));

        // 所有窗口都关掉了（例如关闭窗口且未开启「收进托盘」）：清理并退出。
        // 覆盖了默认的 update（默认在无窗口时退出），所以这里显式处理。
        if app.windows().is_empty() {
            self.exiting = true;
            self.host.shutdown();
            win::stop_tray();
            app.quit();
            return;
        }

        if self.first_update {
            self.first_update = false;
            if self.hide_at_start {
                app.hide_window(Window::MAIN);
            }
        }
        if self.pending_show {
            self.pending_show = false;
            app.show_window(Window::MAIN);
            app.focus_window(Window::MAIN);
        }
        if self.pending_hide {
            self.pending_hide = false;
            app.hide_window(Window::MAIN);
        }
        if self.exit_requested {
            self.exit_requested = false;
            self.exiting = true;
            self.host.shutdown();
            win::stop_tray();
            app.quit();
        }
    }

    fn close_requested(&mut self, _window: Window) -> bool {
        if self.exiting {
            return true;
        }
        match self.close_action {
            CloseAction::Ask => {
                // 每次询问：先留住窗口，由界面弹窗让用户选「最小化到托盘 / 直接退出 / 取消」。
                self.ask_close = true;
                if let Some(waker) = self.waker.clone() {
                    waker.wake();
                }
                false
            }
            CloseAction::Tray => {
                // 收进托盘：保持窗口存在但隐藏，从托盘「显示主窗口」再回来。
                self.pending_hide = true;
                if let Some(waker) = self.waker.clone() {
                    waker.wake();
                }
                false
            }
            CloseAction::Exit => {
                self.exiting = true;
                self.host.shutdown();
                true
            }
        }
    }
}
