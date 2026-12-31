//! 一台设备的完整生命周期：连接 -> 挂载 -> 健康检查 -> 断线重连。
//! 断线时不会卸载盘符（避免资源管理器里盘符忽然消失），
//! 而是让所有文件操作快速失败，并在后台按退避策略重连。

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use crate::adb::server::describe_state;
use crate::adb::{
    AdbDeviceConnection, AdbDeviceInfo, AdbDeviceState, AdbErrorKind, AdbServerClient,
    DevicePathMapper,
};
use crate::config::DeviceConfig;
use crate::fs::AdbFileSystem;
use crate::i18n;
use crate::log::AppLog;
use crate::mount::{DokanMountSession, DriveLetters, OpsContext};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SessionState {
    Disconnected,
    Connecting,
    Connected,
    Mounted,
    Offline,
    Unauthorized,
    Error,
}

impl SessionState {
    pub fn name(self) -> &'static str {
        match self {
            SessionState::Disconnected => "Disconnected",
            SessionState::Connecting => "Connecting",
            SessionState::Connected => "Connected",
            SessionState::Mounted => "Mounted",
            SessionState::Offline => "Offline",
            SessionState::Unauthorized => "Unauthorized",
            SessionState::Error => "Error",
        }
    }

    /// 界面上的状态词 key（sessionState.*）。
    pub fn label_key(self) -> &'static str {
        match self {
            SessionState::Disconnected => "sessionState.disconnected",
            SessionState::Connecting => "sessionState.connecting",
            SessionState::Connected => "sessionState.connected",
            SessionState::Mounted => "sessionState.mounted",
            SessionState::Offline => "sessionState.offline",
            SessionState::Unauthorized => "sessionState.unauthorized",
            SessionState::Error => "sessionState.error",
        }
    }
}

/// 状态文案：存的是词条 key + 参数，读取时才渲染，所以切换语言后会跟着变。
/// 只有携带原始异常文本时才退回 raw。
#[derive(Clone, Debug, PartialEq, Eq)]
struct SessionStatus {
    key: Option<String>,
    args: Vec<String>,
    raw: String,
}

impl SessionStatus {
    fn localized(key: &str, args: Vec<String>) -> Self {
        Self {
            key: Some(key.to_string()),
            args,
            raw: String::new(),
        }
    }

    fn raw(message: String) -> Self {
        Self {
            key: None,
            args: Vec::new(),
            raw: message,
        }
    }

    fn text(&self) -> String {
        match &self.key {
            Some(key) => i18n::f(key, &self.args),
            None => self.raw.clone(),
        }
    }
}

struct SessionInner {
    config: DeviceConfig,
    state: SessionState,
    status: SessionStatus,
    info: Option<AdbDeviceInfo>,
    device: Option<Arc<AdbDeviceConnection>>,
    fs: Option<Arc<AdbFileSystem>>,
    mount: Option<Arc<DokanMountSession>>,
    is_root: bool,
    uid: String,
    ever_connected: bool,
}

pub struct DeviceSession {
    server: Arc<AdbServerClient>,
    log: Arc<AppLog>,
    lifecycle: Mutex<()>,
    inner: Mutex<SessionInner>,
    watch_stop: Mutex<Option<Arc<AtomicBool>>>,
    changed: Box<dyn Fn() + Send + Sync>,
    disposed: AtomicBool,
}

fn active_letters() -> &'static Mutex<HashSet<char>> {
    static ACTIVE: OnceLock<Mutex<HashSet<char>>> = OnceLock::new();
    ACTIVE.get_or_init(|| Mutex::new(HashSet::new()))
}

impl DeviceSession {
    pub fn new(
        server: Arc<AdbServerClient>,
        config: DeviceConfig,
        log: Arc<AppLog>,
        changed: impl Fn() + Send + Sync + 'static,
    ) -> Arc<Self> {
        Arc::new(Self {
            server,
            log,
            lifecycle: Mutex::new(()),
            inner: Mutex::new(SessionInner {
                config,
                state: SessionState::Disconnected,
                status: SessionStatus::localized("session.disconnected", vec![]),
                info: None,
                device: None,
                fs: None,
                mount: None,
                is_root: false,
                uid: String::new(),
                ever_connected: false,
            }),
            watch_stop: Mutex::new(None),
            changed: Box::new(changed),
            disposed: AtomicBool::new(false),
        })
    }

    // ===== 只读访问 =====

    pub fn config(&self) -> DeviceConfig {
        self.lock_inner().config.clone()
    }

    pub fn endpoint(&self) -> String {
        self.lock_inner().config.endpoint.clone()
    }

    pub fn state(&self) -> SessionState {
        self.lock_inner().state
    }

    pub fn status_text(&self) -> String {
        self.lock_inner().status.text()
    }

    pub fn info(&self) -> Option<AdbDeviceInfo> {
        self.lock_inner().info.clone()
    }

    pub fn is_root(&self) -> bool {
        self.lock_inner().is_root
    }

    pub fn identity_text(&self) -> String {
        let inner = self.lock_inner();
        if inner.is_root {
            "root".to_string()
        } else if inner.uid.is_empty() {
            i18n::t("identity.unknown")
        } else {
            format!("uid {}", inner.uid)
        }
    }

    /// 机型名（adb devices -l 里的 model；个别设备只给代号 device）。取不到返回 None。
    pub fn model_name(&self) -> Option<String> {
        let inner = self.lock_inner();
        let info = inner.info.as_ref()?;
        let name = info
            .model
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| info.device.as_deref().filter(|s| !s.trim().is_empty()));
        name.map(str::to_string)
    }

    /// 界面显示名，优先级：备注 → 机型名 → 端点（只显示一个）。
    pub fn display_name(&self) -> String {
        let inner = self.lock_inner();
        if let Some(name) = inner.config.normalized_display_name() {
            return name.to_string();
        }
        let model = inner
            .info
            .as_ref()
            .and_then(|info| {
                info.model
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
                    .or_else(|| info.device.as_deref().filter(|s| !s.trim().is_empty()))
            })
            .map(str::to_string);
        model.unwrap_or_else(|| inner.config.endpoint.clone())
    }

    pub fn mount_letter(&self) -> Option<char> {
        self.lock_inner().mount.as_ref().map(|m| m.drive_letter())
    }

    pub fn mount_root(&self) -> String {
        self.lock_inner().config.root_path.clone()
    }

    pub fn file_system(&self) -> Option<Arc<AdbFileSystem>> {
        self.lock_inner().fs.clone()
    }

    fn lock_inner(&self) -> std::sync::MutexGuard<'_, SessionInner> {
        match self.inner.lock() {
            Ok(guard) => guard,
            Err(poison) => poison.into_inner(),
        }
    }

    fn lock_lifecycle(&self) -> std::sync::MutexGuard<'_, ()> {
        match self.lifecycle.lock() {
            Ok(guard) => guard,
            Err(poison) => poison.into_inner(),
        }
    }

    fn lock_watch(&self) -> std::sync::MutexGuard<'_, Option<Arc<AtomicBool>>> {
        match self.watch_stop.lock() {
            Ok(guard) => guard,
            Err(poison) => poison.into_inner(),
        }
    }

    pub fn update_config(&self, config: DeviceConfig) {
        {
            let mut inner = self.lock_inner();
            inner.config = config;
            if let Some(fs) = &inner.fs {
                fs.set_use_cache(inner.config.use_cache);
            }
        }
        self.raise_changed();
    }

    fn raise_changed(&self) {
        (self.changed)();
    }

    fn is_tcp_endpoint(&self) -> bool {
        self.lock_inner().config.endpoint.contains(':')
    }

    // ===== 状态更新 =====

    fn set_state(&self, state: SessionState, key: &str, args: Vec<String>) {
        let status = SessionStatus::localized(key, args);
        let (endpoint, text) = {
            let mut inner = self.lock_inner();
            if inner.state == state && inner.status == status {
                return;
            }
            inner.state = state;
            inner.status = status;
            let text = inner.status.text();
            (inner.config.endpoint.clone(), text)
        };
        self.log
            .info("会话", format!("{endpoint} => {}: {text}", state.name()));
        self.raise_changed();
    }

    fn set_state_raw(&self, state: SessionState, message: &str) {
        let status = SessionStatus::raw(message.to_string());
        let endpoint = {
            let mut inner = self.lock_inner();
            if inner.state == state && inner.status == status {
                return;
            }
            inner.state = state;
            inner.status = status;
            inner.config.endpoint.clone()
        };
        self.log
            .info("会话", format!("{endpoint} => {}: {message}", state.name()));
        self.raise_changed();
    }

    // ===== 连接 =====

    pub fn connect(self: &Arc<Self>) {
        let _lifecycle = self.lock_lifecycle();
        self.connect_locked();
    }

    /// 连接主体。调用方必须已经持有 lifecycle 锁。
    fn connect_locked(self: &Arc<Self>) {
        {
            let state = self.state();
            if matches!(
                state,
                SessionState::Connected | SessionState::Mounted | SessionState::Connecting
            ) {
                return;
            }
        }

        self.set_state(SessionState::Connecting, "session.connecting", vec![]);
        if !self.server.ensure_server() {
            self.set_state(SessionState::Error, "session.serverUnavailable", vec![]);
            return;
        }

        let endpoint = self.endpoint();
        if self.is_tcp_endpoint() {
            let result = self.server.connect(&endpoint);
            if !result.success {
                // connect 失败也继续看一眼 devices，可能是已经连上的会话。
                self.log
                    .warn("会话", format!("connect {endpoint}: {}", result.message));
            }
        }

        let info = match self.wait_for_device(Duration::from_secs(8)) {
            Some(info) => info,
            None => {
                self.set_state(SessionState::Error, "session.deviceNotFound", vec![]);
                self.start_watchdog();
                return;
            }
        };

        if info.state == AdbDeviceState::Unauthorized {
            self.set_state(SessionState::Unauthorized, "session.unauthorized", vec![]);
            self.start_watchdog();
            return;
        }

        if !info.is_online() {
            self.set_state(
                SessionState::Offline,
                "session.deviceState",
                vec![describe_state(info.state)],
            );
            self.start_watchdog();
            return;
        }

        let device = Arc::new(AdbDeviceConnection::new(
            self.server.clone(),
            info.clone(),
            self.log.clone(),
        ));
        device.load_features();

        let config = self.config();
        let mapper = DevicePathMapper::new(&config.root_path);
        let fs = Arc::new(AdbFileSystem::new(
            device.clone(),
            mapper.clone(),
            self.log.clone(),
        ));
        fs.set_use_cache(config.use_cache);

        let is_root = self.detect_identity(&device);

        if !is_root && !root_allowed_for_non_root(mapper.root()) {
            // adbd 不是 root 时 sync 通道打不开这类目录（有些设备上 adbd 会回空列表，
            // 表现为「挂上了但文件夹全是空的」）。提前报错并提示需要 root，不启动看门狗。
            self.set_state(
                SessionState::Error,
                "session.rootInaccessible",
                vec![
                    mapper.root().to_string(),
                    i18n::t("session.rootHintNeedsRoot"),
                ],
            );
            return;
        }

        match fs.probe_root() {
            Ok(Some(_)) => {}
            Ok(None) => {
                // 配置错误，不是临时故障，不启动看门狗反复重试。
                let hint = if is_root {
                    String::new()
                } else {
                    i18n::t("session.rootHintNonRoot")
                };
                self.set_state(
                    SessionState::Error,
                    "session.rootInaccessible",
                    vec![mapper.root().to_string(), hint],
                );
                return;
            }
            Err(ex) => {
                // 根目录能 stat 但打不开（权限不足 / 不是目录 / 已消失）：同样是配置问题。
                if matches!(
                    ex.kind,
                    AdbErrorKind::PermissionDenied
                        | AdbErrorKind::PathNotFound
                        | AdbErrorKind::NotADirectory
                ) {
                    let hint = if is_root {
                        i18n::t("session.rootHintMissing")
                    } else {
                        i18n::t("session.rootHintNeedsRoot")
                    };
                    self.set_state(
                        SessionState::Error,
                        "session.rootInaccessible",
                        vec![mapper.root().to_string(), hint],
                    );
                    return;
                }
                self.set_state_raw(SessionState::Error, &ex.message);
                self.start_watchdog();
                return;
            }
        }

        {
            let mut inner = self.lock_inner();
            inner.info = Some(info);
            inner.device = Some(device);
            inner.fs = Some(fs);
            inner.ever_connected = true;
        }
        let display_name = self.display_name();
        self.set_state(
            SessionState::Connected,
            "session.connected",
            vec![display_name, mapper.root().to_string()],
        );
        self.start_watchdog();
    }

    fn wait_for_device(&self, timeout: Duration) -> Option<AdbDeviceInfo> {
        let endpoint = self.endpoint();
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if let Ok(devices) = self.server.list_devices() {
                if let Some(info) = devices.into_iter().find(|d| d.serial == endpoint) {
                    if info.is_online() || info.state == AdbDeviceState::Unauthorized {
                        return Some(info);
                    }
                }
            }
            std::thread::sleep(Duration::from_millis(250));
        }
        None
    }

    /// 检测 adbd 身份。root 才能通过 sync 通道访问 /data、/system 等目录。
    fn detect_identity(&self, device: &AdbDeviceConnection) -> bool {
        match device.execute("id -u") {
            Ok(output) => {
                let uid = output.trim().to_string();
                let is_root = uid == "0";
                let endpoint = self.endpoint();
                {
                    let mut inner = self.lock_inner();
                    inner.is_root = is_root;
                    inner.uid = uid;
                }
                if is_root {
                    self.log
                        .info("会话", format!("{endpoint} 的 adbd 以 root 运行，可挂载全盘"));
                }
                is_root
            }
            Err(ex) => {
                {
                    let mut inner = self.lock_inner();
                    inner.is_root = false;
                    inner.uid = String::new();
                }
                self.log.debug("会话", format!("检测设备身份失败: {}", ex.message));
                false
            }
        }
    }

    /// 把用户输入的根路径规范化成以 / 开头、无结尾斜杠的形式。
    pub fn normalize_root_path(raw: Option<&str>) -> String {
        let text = raw.map(str::trim).unwrap_or("");
        let mut root = if text.is_empty() {
            "/sdcard".to_string()
        } else {
            text.replace('\\', "/")
        };
        if !root.starts_with('/') {
            root.insert(0, '/');
        }
        while root.len() > 1 && root.ends_with('/') {
            root.pop();
        }
        root
    }

    /// 切换挂载根路径。已连接时立即重建文件系统视图；已挂载时会自动「卸载 → 换根 → 重挂」，
    /// 保持同一个盘符字母。新根不可访问时不改动任何状态。
    pub fn change_root_path(self: &Arc<Self>, root_path: &str) -> (bool, String) {
        let _lifecycle = self.lock_lifecycle();
        let normalized = Self::normalize_root_path(Some(root_path));
        let state = self.state();
        // 根路径没变时是个空操作；但处于错误态（上次连接失败）时，
        // 用户再点一次「应用」应当按当前根立即重试，而不是毫无反应。
        if normalized == self.lock_inner().config.root_path && state != SessionState::Error {
            return (true, String::new());
        }

        let mapper = DevicePathMapper::new(&normalized);
        let (connected, device) = {
            let inner = self.lock_inner();
            (
                matches!(inner.state, SessionState::Connected | SessionState::Mounted),
                inner.device.clone(),
            )
        };

        let Some(device) = device.filter(|_| connected) else {
            self.lock_inner().config.root_path = normalized.clone();
            self.raise_changed();
            // 上次连接因为根路径不可用（典型：非 root 的 adbd 挂 /、/data）停在错误态，
            // 用户改成可访问的根后直接按新根重连，不要停在旧错误上等用户再点「连接」。
            if state == SessionState::Error {
                self.connect_locked();
                if matches!(
                    self.state(),
                    SessionState::Connected | SessionState::Mounted
                ) {
                    // 开了「自动挂载」就顺带把盘符挂回来，和启动自动连接的行为保持一致。
                    if self.state() == SessionState::Connected && self.lock_inner().config.auto_mount {
                        if let Err(message) = self.mount_core() {
                            self.log
                                .warn("会话", format!("换根重连后自动挂载失败: {message}"));
                        }
                    }
                    if self.state() == SessionState::Mounted {
                        let letter = self.mount_letter().map(|c| c.to_string()).unwrap_or_default();
                        return (true, i18n::f("session.rootSwitched", &[normalized, letter]));
                    }
                    return (true, i18n::f("session.rootChanged", &[normalized]));
                }
                return (false, self.status_text());
            }
            return (
                true,
                i18n::f("session.rootChangedPending", &[normalized]),
            );
        };

        if !self.is_root() && !root_allowed_for_non_root(mapper.root()) {
            // adbd 可能刚被 `adb root` 重启成 root，而会话里缓存的身份还是旧的；
            // 换根前重测一次，是 root 就直接放行，不用先断开重连。
            self.detect_identity(&device);
        }
        if !self.is_root() && !root_allowed_for_non_root(mapper.root()) {
            let hint = i18n::t("session.rootHintNeedsRoot");
            return (false, i18n::f("session.cannotAccess", &[normalized, hint]));
        }

        let use_cache = self.lock_inner().config.use_cache;
        let fs = Arc::new(AdbFileSystem::new(
            device.clone(),
            mapper.clone(),
            self.log.clone(),
        ));
        fs.set_use_cache(use_cache);

        // 先验证新根真的可访问，避免把盘符切到一个打不开的地方。
        let probe = match fs.probe_root() {
            Ok(probe) => probe,
            Err(_ex) => {
                let hint = if self.is_root() {
                    i18n::t("session.rootHintMissing")
                } else {
                    i18n::t("session.rootHintNeedsRoot")
                };
                return (
                    false,
                    i18n::f("session.cannotAccess", &[normalized, hint]),
                );
            }
        };
        if probe.is_none() {
            let hint = if self.is_root() {
                i18n::t("session.rootHintMissing")
            } else {
                i18n::t("session.rootHintNeedsRoot")
            };
            return (
                false,
                i18n::f("session.cannotAccess", &[normalized, hint]),
            );
        }

        let was_mounted = self.state() == SessionState::Mounted;
        if was_mounted {
            self.unmount(Some(Duration::from_secs(6)));
        }

        let (previous_root, previous_fs) = {
            let mut inner = self.lock_inner();
            let prev_root = inner.config.root_path.clone();
            let prev_fs = inner.fs.clone();
            inner.config.root_path = normalized.clone();
            inner.fs = Some(fs);
            (prev_root, prev_fs)
        };

        if !was_mounted {
            let display_name = self.display_name();
            self.set_state(
                SessionState::Connected,
                "session.connected",
                vec![display_name, mapper.root().to_string()],
            );
            return (true, i18n::f("session.rootChanged", &[normalized]));
        }

        match self.mount_core() {
            Ok(()) => {
                let letter = self
                    .mount_letter()
                    .map(|c| c.to_string())
                    .unwrap_or_default();
                (
                    true,
                    i18n::f("session.rootSwitched", &[normalized, letter]),
                )
            }
            Err(message) => {
                // 重挂失败就回退到原来的根，尽量把盘符恢复回来。
                {
                    let mut inner = self.lock_inner();
                    inner.config.root_path = previous_root;
                    inner.fs = previous_fs;
                }
                if let Err(rollback) = self.mount_core() {
                    self.log.error("会话", format!("回退挂载失败: {rollback}"));
                }
                (
                    false,
                    i18n::f("session.rootSwitchFailed", &[normalized, message]),
                )
            }
        }
    }

    pub fn mount(&self) -> Result<(), String> {
        let _lifecycle = self.lock_lifecycle();
        self.mount_core()
    }

    /// 挂载主体。调用方必须已经持有 lifecycle 锁。
    fn mount_core(&self) -> Result<(), String> {
        let (state, fs) = {
            let inner = self.lock_inner();
            (inner.state, inner.fs.clone())
        };
        if state == SessionState::Mounted {
            return Ok(());
        }
        if state != SessionState::Connected || fs.is_none() {
            return Err(i18n::t("session.notConnected"));
        }
        let fs = fs.unwrap();

        let letter = self.resolve_drive_letter().ok_or_else(|| i18n::t("session.noDriveLetter"))?;
        let label = self.build_volume_label();
        let ops = OpsContext::new(fs, self.log.clone(), label);
        let mount_session = Arc::new(DokanMountSession::new(letter, self.log.clone()));
        mount_session
            .mount(Box::new(ops), 45)
            .map_err(|e| i18n::f("mount.failed", &[e.message]))?;

        {
            let mut inner = self.lock_inner();
            inner.mount = Some(mount_session);
            if inner
                .config
                .drive_letter
                .as_deref()
                .map(str::trim)
                .unwrap_or("")
                .is_empty()
            {
                inner.config.drive_letter = Some(letter.to_string());
            }
        }
        if let Ok(mut active) = active_letters().lock() {
            active.insert(letter);
        }
        let root = self.mount_root();
        self.set_state(
            SessionState::Mounted,
            "session.mounted",
            vec![letter.to_string(), root],
        );
        Ok(())
    }

    pub fn unmount(&self, timeout: Option<Duration>) {
        let mount = self.lock_inner().mount.take();
        if let Some(mount) = mount {
            if let Ok(mut active) = active_letters().lock() {
                active.remove(&mount.drive_letter());
            }
            let _ = mount.unmount(timeout.unwrap_or(Duration::from_secs(6)));
            mount.dispose();
        }
        if self.state() == SessionState::Mounted {
            self.set_state(SessionState::Connected, "session.unmounted", vec![]);
        }
    }

    pub fn disconnect(&self) {
        let _lifecycle = self.lock_lifecycle();
        self.unmount(Some(Duration::from_secs(6)));
        self.stop_watchdog();
        let (fs, endpoint, is_tcp) = {
            let mut inner = self.lock_inner();
            if let Some(fs) = inner.fs.take() {
                fs.invalidate_all();
            }
            inner.device = None;
            (
                (),
                inner.config.endpoint.clone(),
                inner.config.endpoint.contains(':'),
            )
        };
        let _ = fs;
        if is_tcp {
            self.server.disconnect(&endpoint);
        }
        self.set_state(SessionState::Disconnected, "session.disconnected", vec![]);
    }

    fn resolve_drive_letter(&self) -> Option<char> {
        let active: HashSet<char> = active_letters()
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default();
        let preferred = self
            .lock_inner()
            .config
            .drive_letter
            .as_deref()
            .and_then(|s| s.chars().next())
            .map(|c| c.to_ascii_uppercase());

        if let Some(preferred) = preferred {
            if !active.contains(&preferred) && DriveLetters::is_free(preferred) {
                return Some(preferred);
            }
        }

        let mut used = DriveLetters::get_used();
        used.extend(active);
        for letter in "ZYXWVUTSRQPONMLKJIHGFED".chars() {
            if !used.contains(&letter) {
                return Some(letter);
            }
        }
        None
    }

    fn build_volume_label(&self) -> String {
        let name = self.display_name();
        let name: String = name.chars().take(24).collect();
        if name.trim().is_empty() {
            "ADBDrive".to_string()
        } else {
            name
        }
    }

    // ===== 看门狗 =====

    fn start_watchdog(self: &Arc<Self>) {
        if self.disposed.load(Ordering::Relaxed) {
            return;
        }
        let mut guard = self.lock_watch();
        if guard.is_some() {
            return;
        }
        let stop = Arc::new(AtomicBool::new(false));
        *guard = Some(stop.clone());
        drop(guard);

        let session = Arc::clone(self);
        std::thread::Builder::new()
            .name("ADBDrive.Watchdog".to_string())
            .spawn(move || session.watch_loop(stop))
            .ok();
    }

    fn stop_watchdog(&self) {
        let stop = self.lock_watch().take();
        if let Some(stop) = stop {
            stop.store(true, Ordering::SeqCst);
        }
    }

    fn sleep_stop(stop: &AtomicBool, duration: Duration) -> bool {
        let deadline = Instant::now() + duration;
        while Instant::now() < deadline {
            if stop.load(Ordering::SeqCst) {
                return false;
            }
            std::thread::sleep(Duration::from_millis(100).min(deadline - Instant::now()));
        }
        !stop.load(Ordering::SeqCst)
    }

    fn watch_loop(self: Arc<Self>, stop: Arc<AtomicBool>) {
        let mut backoff = Duration::from_secs(2);
        while !stop.load(Ordering::SeqCst) {
            let state = self.state();
            if matches!(state, SessionState::Connected | SessionState::Mounted) {
                let alive = self.probe_once();
                if !alive {
                    if let Some(fs) = self.file_system() {
                        fs.invalidate_all();
                    }
                    self.set_state(SessionState::Offline, "session.offlineReconnecting", vec![]);
                } else {
                    backoff = Duration::from_secs(2);
                }
                if !Self::sleep_stop(&stop, Duration::from_secs(4)) {
                    break;
                }
                continue;
            }

            let ever_connected = self.lock_inner().ever_connected;
            if state == SessionState::Disconnected || !ever_connected {
                if !Self::sleep_stop(&stop, Duration::from_secs(2)) {
                    break;
                }
                continue;
            }

            // 离线 / 未授权 / 错误：按退避重试连接。
            if self.reconnect_once() {
                backoff = Duration::from_secs(2);
                continue;
            }

            if !Self::sleep_stop(&stop, backoff) {
                break;
            }
            let next = (backoff.as_secs_f64() * 1.5).min(30.0);
            backoff = Duration::from_secs_f64(next);
        }
    }

    fn probe_once(&self) -> bool {
        let endpoint = self.endpoint();
        let devices = match self.server.list_devices() {
            Ok(devices) => devices,
            Err(_) => return false,
        };
        let Some(info) = devices.into_iter().find(|d| d.serial == endpoint) else {
            self.log
                .warn("会话", format!("{endpoint} 已从 adb devices 中消失"));
            return false;
        };

        {
            let mut inner = self.lock_inner();
            inner.info = Some(info.clone());
            if let Some(device) = &inner.device {
                device.refresh_info(info.clone());
            }
        }

        if info.state == AdbDeviceState::Unauthorized {
            self.set_state(SessionState::Unauthorized, "session.authorizationRevoked", vec![]);
            return false;
        }
        if !info.is_online() {
            return false;
        }

        if self.state() == SessionState::Mounted {
            let letter = self
                .mount_letter()
                .map(|c| c.to_string())
                .unwrap_or_default();
            let root = self.mount_root();
            self.set_state(SessionState::Mounted, "session.mounted", vec![letter, root]);
        } else {
            let display_name = self.display_name();
            let root = self.mount_root();
            self.set_state(
                SessionState::Connected,
                "session.connected",
                vec![display_name, root],
            );
        }
        true
    }

    fn reconnect_once(&self) -> bool {
        if !self.server.ensure_server() {
            return false;
        }
        let endpoint = self.endpoint();
        if self.is_tcp_endpoint() {
            let result = self.server.connect(&endpoint);
            self.log.info("会话", format!("重连 {endpoint}: {}", result.message));
        }

        let info = match self.wait_for_device(Duration::from_secs(4)) {
            Some(info) => info,
            None => {
                self.set_state(SessionState::Offline, "session.offlineRetrying", vec![]);
                return false;
            }
        };

        if info.state == AdbDeviceState::Unauthorized {
            self.set_state(SessionState::Unauthorized, "session.confirmAuthorization", vec![]);
            return false;
        }
        if !info.is_online() {
            self.set_state(SessionState::Offline, "session.offlineRetrying", vec![]);
            return false;
        }

        let (has_device, use_cache, root_path) = {
            let mut inner = self.lock_inner();
            inner.info = Some(info.clone());
            (inner.device.is_some(), inner.config.use_cache, inner.config.root_path.clone())
        };

        if !has_device {
            let device = Arc::new(AdbDeviceConnection::new(
                self.server.clone(),
                info,
                self.log.clone(),
            ));
            device.load_features();
            let mapper = DevicePathMapper::new(&root_path);
            let fs = Arc::new(AdbFileSystem::new(
                device.clone(),
                mapper,
                self.log.clone(),
            ));
            fs.set_use_cache(use_cache);
            let mut inner = self.lock_inner();
            inner.device = Some(device);
            inner.fs = Some(fs);
        } else {
            let inner = self.lock_inner();
            if let Some(device) = &inner.device {
                device.refresh_info(info);
            }
            if let Some(fs) = &inner.fs {
                fs.invalidate_all();
            }
        }

        let mounted = self.lock_inner().mount.is_some();
        if mounted {
            let letter = self
                .mount_letter()
                .map(|c| c.to_string())
                .unwrap_or_default();
            self.set_state(SessionState::Mounted, "session.restored", vec![letter]);
        } else {
            let display_name = self.display_name();
            self.set_state(
                SessionState::Connected,
                "session.reconnected",
                vec![display_name],
            );
        }
        true
    }

    pub fn dispose(&self) {
        if self.disposed.swap(true, Ordering::SeqCst) {
            return;
        }
        self.stop_watchdog();
        let mount = self.lock_inner().mount.take();
        if let Some(mount) = mount {
            if let Ok(mut active) = active_letters().lock() {
                active.remove(&mount.drive_letter());
            }
            let _ = mount.unmount(Duration::from_secs(3));
            mount.dispose();
        }
    }
}

/// 非 root（adbd 以 shell 身份运行）时只允许挂载共享存储类目录；
/// `/`、`/data`、`/system`、`/vendor` 等目录需要 adbd 以 root 运行（`adb root`）才能通过 sync 通道访问。
pub fn root_allowed_for_non_root(root: &str) -> bool {
    let r = root.trim_end_matches('/');
    if r.is_empty() {
        return false; // "/"
    }
    r == "/sdcard"
        || r.starts_with("/sdcard/")
        || r == "/storage"
        || r.starts_with("/storage/")
        || r == "/mnt"
        || r.starts_with("/mnt/")
        || r == "/data/local/tmp"
        || r.starts_with("/data/local/tmp/")
}
