//! ADBDrive：用 CPUI 重写的远程 ADB 磁盘桌面端。

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod host;
mod ui;
mod win;

use std::sync::mpsc::channel;

use cpui::{Bitmap, MotionEffect, Options, Theme};

use crate::app::AdbDriveApp;
use crate::host::{Host, UiEvent};

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let startup_launch = win::is_startup_launch(&args);

    if !win::single_instance_acquire() {
        // 已有一个实例在运行：通知它把窗口拉到前台，然后安静退出。
        win::single_instance_notify();
        return;
    }

    let (tx, rx) = channel::<UiEvent>();
    let host = Host::new(tx);

    // 托盘：显示主窗口 / 退出
    {
        let host_for_show = host.clone();
        let host_for_exit = host.clone();
        win::start_tray(
            include_bytes!("../assets/app.ico"),
            move || host_for_show.notify(UiEvent::ShowMain),
            move || host_for_exit.notify(UiEvent::Exit),
        );
    }
    // 第二个实例启动时的唤醒信号
    {
        let host_for_show = host.clone();
        win::single_instance_listen(move || host_for_show.notify(UiEvent::ShowMain));
    }

    let hide_at_start = startup_launch
        || host
            .config
            .lock()
            .map(|c| c.start_minimized)
            .unwrap_or(false);

    let mut options = Options::new(adbdrive_core::i18n::t("app.title"))
        .size(1180.0, 820.0)
        .min_size(980.0, 660.0)
        .centered()
        // 自定义标题栏：去掉系统标题栏和边框，在界面顶部自己画 34px 标题栏
        .decorations(false)
        // CPUI 0.4.3 的菜单/子菜单在淡出帧里会把面板内容从命中表里摘掉，子菜单按上一帧
        // 行矩形定位时读到 (0,0)，导致「挂载根」选完后整个子菜单闪到窗口左上角。关掉
        // Popup 淡入淡出（其余动效保留）后菜单瞬间开关，从根上避开那几帧淡出。
        .theme(Theme::dark().with_motion_effect(MotionEffect::Popup, false));
    if let Ok(icon) = Bitmap::from_png(include_bytes!("../assets/app-256.png")) {
        options = options.icon(icon);
    }
    if hide_at_start {
        options = options.visible(false);
    }

    let app = AdbDriveApp::new(host.clone(), rx, startup_launch);

    // 启动后的后台初始化：确保 adb server 可用并连接自动连接设备。
    // 放在 App 创建之后，避免初始化线程的日志既进快照又进事件队列而重复显示。
    host.initialize();
    let result = cpui::run(options, app);

    win::stop_tray();
    host.shutdown();
    if let Err(error) = result {
        // 退出路径上的错误至少落到日志里
        let path = adbdrive_core::paths::log_dir().join("crash.log");
        let _ = std::fs::create_dir_all(adbdrive_core::paths::log_dir());
        if let Ok(mut file) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
            use std::io::Write;
            let _ = writeln!(file, "{} cpui error: {error}", chrono::Local::now());
        }
    }
}
