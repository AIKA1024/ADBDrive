//! 界面绘制（CPUI 立即模式）。

use adbdrive_core::adb::server::describe_state;
use adbdrive_core::config::CloseAction;
use adbdrive_core::i18n;
use adbdrive_core::log::{LogEntry, LogLevel};
use adbdrive_core::mount::DriveLetters;
use adbdrive_core::session::{DeviceSession, SessionState};
use cpui::{
    Align, Color, CursorIcon, Font, Frame, IconName, Key, Rect, Scrollbar, Shortcut, Sizing, Style,
    TextDirection, Ui,
};

use std::sync::Arc;
use std::time::Instant;

use crate::app::{AdbDriveApp, Banner, DeviceUi, LogPaintRow, LogPos, LogSelection};

const C_HEADER_BG: u32 = 0x17181B;
const C_GOOD: u32 = 0x4ADE80;
const C_WARN: u32 = 0xFBBF24;
const C_BAD: u32 = 0xF87171;
const C_INFO: u32 = 0x60A5FA;
const C_MUTED: u32 = 0x6E747D;
const C_LOG_BG: u32 = 0x141518;
const C_LOG_TEXT: u32 = 0xC3C8D0;
const C_BANNER_BG: u32 = 0x33280F;
const C_BANNER_BORDER: u32 = 0x6B5518;
const C_BANNER_TEXT: u32 = 0xF0D08A;
const C_SELECTED: u32 = 0x3D6FA8;
/// 自绘日志区的 custom_area tag。
pub const LOG_PAINT_TAG: u32 = 0x10;
const LOG_ROW_H: f32 = 19.0;
const LOG_TEXT_PAD: f32 = 4.0;

fn status_color(state: SessionState) -> Color {
    match state {
        SessionState::Connected | SessionState::Mounted => Color::hex(C_GOOD),
        SessionState::Connecting => Color::hex(C_INFO),
        SessionState::Unauthorized => Color::hex(C_WARN),
        SessionState::Offline | SessionState::Error => Color::hex(C_BAD),
        _ => Color::hex(C_MUTED),
    }
}

fn level_color(level: LogLevel) -> Color {
    match level {
        LogLevel::Warn => Color::hex(C_WARN),
        LogLevel::Error => Color::hex(C_BAD),
        LogLevel::Debug | LogLevel::Trace => Color::hex(0x7C838D),
        _ => Color::hex(0x7FB6E8),
    }
}

/// 挂在菜单 / 行上的延迟动作：绘制阶段只记录，闭包结束后统一执行，避免借用冲突。
enum RowAction {
    ToggleSettings,
    PickRoot(String),
    OpenDrive(char),
    Connect,
    Mount,
    Unmount,
    Disconnect,
    Remove,
    SetAutoConnect(bool),
    SetAutoMount(bool),
}

impl AdbDriveApp {
    pub fn draw(&mut self, ui: &mut Ui<'_>) {
        let t = ui.theme();
        ui.column().fill().bg(t.background).children(|ui| {
            self.draw_header(ui);
            self.draw_status_bar(ui);
            self.draw_banner(ui);
            self.draw_main(ui);
            self.draw_logs(ui);
            self.draw_footer(ui);
        });
        self.draw_close_dialog(ui);
    }

    /// 关闭窗口且设置为「每次询问」时的确认对话框。
    fn draw_close_dialog(&mut self, ui: &mut Ui<'_>) {
        if !self.ask_close {
            return;
        }
        ui.open_dialog("close-choice");
        let mut picked: Option<Option<CloseAction>> = None;
        ui.dialog("close-choice")
            .title(i18n::t("closeAsk.title"))
            .children(|ui| {
                ui.text(i18n::t("closeAsk.message")).text_sm().muted();
                ui.row().w_fill().justify_end().gap(8.).children(|ui| {
                    if ui.button(i18n::t("closeAsk.cancel")).ghost().small().clicked() {
                        picked = Some(None);
                    }
                    if ui
                        .button(i18n::t("closeAction.tray"))
                        .outline()
                        .small()
                        .clicked()
                    {
                        picked = Some(Some(CloseAction::Tray));
                    }
                    if ui
                        .button(i18n::t("closeAction.exit"))
                        .primary()
                        .small()
                        .clicked()
                    {
                        picked = Some(Some(CloseAction::Exit));
                    }
                });
            });
        if ui.dialog_dismissed("close-choice") {
            self.ask_close = false;
            ui.close_dialog("close-choice");
            return;
        }
        if let Some(choice) = picked {
            self.ask_close = false;
            ui.close_dialog("close-choice");
            match choice {
                Some(CloseAction::Tray) => {
                    self.pending_hide = true;
                    if let Some(waker) = self.waker.clone() {
                        waker.wake();
                    }
                }
                Some(CloseAction::Exit) => {
                    self.exit_requested = true;
                    if let Some(waker) = self.waker.clone() {
                        waker.wake();
                    }
                }
                _ => {}
            }
        }
    }

    // ===== 顶栏 + 设置 =====

    fn draw_header(&mut self, ui: &mut Ui<'_>) {
        // 自定义标题栏（对齐 C# 原版）：34px 高、#17181B 底、底部 1px 分隔线。
        // 空白处可拖动/双击最大化/右键系统菜单（drag_window），右侧自绘设置与三个窗口按钮。
        let icon = self.app_icon.clone();
        ui.column().w_fill().bg(Color::hex(C_HEADER_BG)).children(|ui| {
            ui.row().w_fill().h(34.).drag_window().children(|ui| {
                ui.row().h_fill().items_center().gap(9.).pl(13.).children(|ui| {
                    if let Some(bitmap) = &icon {
                        ui.image(bitmap).size(16., 16.);
                    } else {
                        ui.icon(IconName::HardDrive)
                            .size(15.)
                            .text_color(Color::hex(0xC6CBD3));
                    }
                    ui.text("ADBDrive")
                        .text_size(12.)
                        .font_semibold()
                        .text_color(Color::hex(0xC6CBD3));
                    ui.container(Style::row().w(1.).h(11.).bg(Color::hex(0x33363C)).ml(2.).mr(2.))
                        .children(|_| {});
                    ui.text(i18n::t("titlebar.subtitle"))
                        .text_size(11.5)
                        .text_color(Color::hex(0x6E747D));
                });
                ui.spacer();

                let settings_btn = caption_button(ui, IconName::Settings, false);
                self.draw_settings_popover(ui, &settings_btn);
                if caption_button(ui, IconName::Minus, false).clicked() {
                    ui.minimize_window();
                }
                let maximized = ui.window_maximized();
                let max_icon = if maximized {
                    IconName::WindowRestore
                } else {
                    IconName::WindowMaximize
                };
                if caption_button(ui, max_icon, false).clicked() {
                    ui.set_window_maximized(!maximized);
                }
                if caption_button(ui, IconName::Close, true).clicked() {
                    ui.request_close();
                }
            });
            ui.container(Style::row().w_fill().h(1.).bg(Color::hex(0x26282D))).children(|_| {});
        });
    }

    fn draw_settings_popover(&mut self, ui: &mut Ui<'_>, anchor: &cpui::Response) {
        let t = ui.theme();
        let before_close = self.close_action;
        let before_start = self.start_minimized;
        let before_run = self.run_at_startup;
        let lang_before = self.title_language;
        let mut open_config = false;
        let mut open_logs = false;
        let mut new_language: Option<String> = None;

        ui.popover(anchor).w(330.).children(|ui| {
            ui.column().w_fill().gap(12.).children(|ui| {
                ui.text(i18n::t("settings.title")).font_semibold().text_size(14.);

                ui.column().w_fill().gap(8.).children(|ui| {
                    let mut selected = self.close_action.key().to_string();
                    let options = vec![
                        ("tray".to_string(), i18n::t("closeAction.tray")),
                        ("exit".to_string(), i18n::t("closeAction.exit")),
                        ("ask".to_string(), i18n::t("closeAction.ask")),
                    ];
                    ui.row().w_fill().items_center().justify_between().children(|ui| {
                        ui.text(i18n::t("settings.closeAction")).text_sm().muted();
                        let _ = ui.select(&mut selected, &options).w(150.);
                    });
                    if let Some(action) = CloseAction::parse(&selected) {
                        self.close_action = action;
                    }
                    ui.checkbox(&mut self.start_minimized, i18n::t("settings.startMinimized"));
                    ui.checkbox(&mut self.run_at_startup, i18n::t("settings.runAtStartup"));
                });

                ui.container(Style::row().w_fill().h(1.).bg(t.border)).children(|_| {});

                ui.row().w_fill().items_center().justify_between().children(|ui| {
                    ui.text(i18n::t("settings.language")).text_sm().muted();
                    let mut selected = i18n::preference().id().to_string();
                    let options = vec![
                        ("system".to_string(), i18n::t("language.system")),
                        ("zh-Hans".to_string(), i18n::t("language.zh")),
                        ("en".to_string(), i18n::t("language.en")),
                    ];
                    let _ = ui.select(&mut selected, &options).w(150.);
                    if selected != i18n::preference().id() {
                        new_language = Some(selected);
                    }
                });

                ui.container(Style::row().w_fill().h(1.).bg(t.border)).children(|_| {});

                ui.column().w_fill().gap(8.).children(|ui| {
                    let dir = self
                        .host
                        .config_path
                        .parent()
                        .map(|p| p.display().to_string())
                        .unwrap_or_default();
                    ui.text(dir).text_sm().muted().truncate();
                    ui.row().gap(8.).children(|ui| {
                        if ui.button(i18n::t("settings.openConfig")).small().clicked() {
                            open_config = true;
                        }
                        if ui.button(i18n::t("settings.openLogs")).small().clicked() {
                            open_logs = true;
                        }
                    });
                });

                ui.container(Style::row().w_fill().h(1.).bg(t.border)).children(|_| {});

                ui.text(format!("ADBDrive v{} · Rust · CPUI", env!("CARGO_PKG_VERSION")))
                    .text_sm()
                    .muted();
            });
        });

        if self.close_action != before_close {
            let action = self.close_action;
            if let Ok(mut cfg) = self.host.config.lock() {
                cfg.set_close_action(action);
            }
            self.host.save_config();
            self.host.log.info(
                "设置",
                format!("关闭窗口时{}", match action {
                    CloseAction::Tray => "最小化到托盘",
                    CloseAction::Exit => "直接退出",
                    CloseAction::Ask => "每次询问",
                }),
            );
        }
        if self.start_minimized != before_start {
            if let Ok(mut cfg) = self.host.config.lock() {
                cfg.start_minimized = self.start_minimized;
            }
            self.host.save_config();
            self.host.log.info(
                "设置",
                if self.start_minimized {
                    "启动时最小化到托盘"
                } else {
                    "启动时显示主窗口"
                },
            );
        }
        if self.run_at_startup != before_run {
            match crate::win::startup_set_enabled(self.run_at_startup) {
                Ok(()) => {
                    self.host.log.info(
                        "设置",
                        if self.run_at_startup {
                            "已启用开机自启"
                        } else {
                            "已关闭开机自启"
                        },
                    );
                }
                Err(error) => {
                    // 写注册表失败（权限 / 安全软件拦截）：回滚勾选并提示。
                    self.run_at_startup = !self.run_at_startup;
                    self.host.log.warn("设置", format!("设置开机自启失败: {error}"));
                    let message = i18n::f("banner.startupFailed", &[error]);
                    self.set_banner(message, false);
                }
            }
        }
        if let Some(id) = new_language {
            i18n::apply_id(Some(&id));
            if let Ok(mut cfg) = self.host.config.lock() {
                cfg.language = Some(id.clone());
            }
            self.host.save_config();
            self.host.log.info("设置", format!("界面语言: {id}"));
            // 整窗文案需要在下一帧按新语言重画（包括窗口标题）。
            self.want_wake = true;
        }
        let _ = lang_before;
        if open_config {
            if let Some(dir) = self.host.config_path.parent() {
                crate::win::open_folder(&dir.display().to_string());
            }
        }
        if open_logs {
            if let Some(dir) = self.host.log.log_dir() {
                crate::win::open_folder(&dir.display().to_string());
            }
        }
    }

    // ===== 状态条 =====

    fn draw_status_bar(&mut self, ui: &mut Ui<'_>) {
        let adb_text = if self.host.adb_path.is_some() {
            i18n::t("status.adbReady")
        } else {
            i18n::t("status.adbMissing")
        };
        let adb_color = if self.host.adb_path.is_some() {
            Color::hex(C_GOOD)
        } else {
            Color::hex(C_BAD)
        };
        let adb_tip = self
            .host
            .adb_path
            .clone()
            .unwrap_or_else(|| i18n::t("status.adbPathMissing"));

        let dokan_text = if self.host.dokan_status.installed {
            i18n::t("status.dokanReady")
        } else {
            i18n::t("status.dokanMissing")
        };
        let dokan_color = if self.host.dokan_status.installed {
            Color::hex(C_GOOD)
        } else {
            Color::hex(C_WARN)
        };
        let dokan_tip = self.host.dokan_status.text();

        let mut refresh = false;
        ui.row().w_fill().px(22.).pt(12.).pb(6.).items_center().children(|ui| {
            ui.row().items_center().gap(8.).children(|ui| {
                status_chip(ui, &adb_text, adb_color, &adb_tip);
                status_chip(ui, &dokan_text, dokan_color, &dokan_tip);
            });
            ui.spacer();
            if ui
                .button("")
                .icon(IconName::Refresh)
                .outline()
                .small()
                .icon_only()
                .tooltip(i18n::t("devices.refresh"))
                .clicked()
            {
                refresh = true;
            }
        });
        if refresh && !self.is_busy {
            self.refresh_discovered();
        }
    }

    // ===== 顶部提示条 =====

    fn draw_banner(&mut self, ui: &mut Ui<'_>) {
        let Some(banner) = self.banner.clone() else {
            return;
        };
        let mut dismiss = false;
        let mut download = false;
        let mut recheck = false;

        ui.column().w_fill().px(22.).pb(10.).children(|ui| {
            ui.container(
                Style::row()
                    .w_fill()
                    .items_center()
                    .gap(8.)
                    .px(14.)
                    .py(10.)
                    .rounded(8.)
                    .bg(Color::hex(C_BANNER_BG))
                    .border(1., Color::hex(C_BANNER_BORDER)),
            )
            .children(|ui| {
                ui.text(&banner.message)
                    .text_size(12.5)
                    .text_color(Color::hex(C_BANNER_TEXT))
                    .w_fill();
                if banner.dokan_actions {
                    if ui.button(i18n::t("banner.downloadDokan")).ghost().small().clicked() {
                        download = true;
                    }
                    if ui.button(i18n::t("banner.recheck")).ghost().small().clicked() {
                        recheck = true;
                    }
                }
                if ui
                    .button("")
                    .icon(IconName::Close)
                    .ghost()
                    .small()
                    .icon_only()
                    .tooltip(i18n::t("banner.dismiss"))
                    .clicked()
                {
                    dismiss = true;
                }
            });
        });

        if dismiss {
            self.banner = None;
        }
        if download {
            crate::win::open_url("https://github.com/dokan-dev/dokany/releases/latest");
        }
        if recheck {
            let status = adbdrive_core::mount::DokanSupport::check();
            self.dokan_missing = !status.installed;
            if status.installed {
                self.host.log.info("界面", status.text());
                self.banner = None;
            } else {
                let message = i18n::f("banner.dokanMissing", &[status.text()]);
                self.banner = Some(Banner {
                    message,
                    dokan_actions: true,
                });
            }
        }
    }

    // ===== 主内容 =====

    fn draw_main(&mut self, ui: &mut Ui<'_>) {
        ui.row().w_fill().h_fill().px(22.).pb(12.).gap(14.).children(|ui| {
            self.draw_devices_card(ui);
            ui.column().w_fill().h_fill().gap(14.).children(|ui| {
                self.draw_discovered_card(ui);
                self.draw_add_card(ui);
            });
        });
    }

    fn draw_devices_card(&mut self, ui: &mut Ui<'_>) {
        let t = ui.theme();
        let sessions = self.host.manager.sessions();
        let count_text = if sessions.is_empty() {
            i18n::t("devices.countNone")
        } else {
            i18n::count("devices.count", sessions.len() as i64)
        };

        ui.container(
            Style::column()
                .w(440.)
                .h_fill()
                .p(14.)
                .gap(10.)
                .rounded(10.)
                .bg(t.surface)
                .border(1., t.border),
        )
        .children(|ui| {
            ui.row().w_fill().items_center().gap(8.).children(|ui| {
                ui.text(i18n::t("devices.title")).font_semibold().text_size(14.);
                ui.text(count_text).text_sm().muted();
            });

            if sessions.is_empty() {
                ui.column().w_fill().items_center().pt(24.).gap(6.).children(|ui| {
                    ui.icon(IconName::Smartphone).size(28.).text_color(Color::hex(0x4A4F58));
                    ui.text(i18n::t("devices.emptyTitle"))
                        .text_size(13.)
                        .text_color(Color::hex(0x9BA1AA));
                    ui.text(i18n::t("devices.emptyHint"))
                        .text_sm()
                        .muted()
                        .text_align(Align::Center);
                });
            } else {
                ui.scroll().w_fill().h_fill().scrollbar(Scrollbar::Auto).children(|ui| {
                    ui.column().w_fill().children(|ui| {
                        for session in &sessions {
                            self.draw_device_row(ui, session);
                        }
                    });
                });
            }
        });

        // 清理已移除设备的界面状态
        let endpoints: std::collections::HashSet<String> =
            sessions.iter().map(|s| s.endpoint()).collect();
        self.device_ui.retain(|k, _| endpoints.contains(k));
    }

    fn draw_device_row(&mut self, ui: &mut Ui<'_>, session: &Arc<DeviceSession>) {
        let t = ui.theme();
        let endpoint = session.endpoint();
        let mut dui: DeviceUi = self.device_ui.get(&endpoint).cloned().unwrap_or_default();
        let config = session.config();
        let state = session.state();
        let state_text = i18n::t(state.label_key());
        let status_text = session.status_text();
        let display_name = session.display_name();
        let color = status_color(state);
        let mounted_letter = session.mount_letter();
        let is_mounted = state == SessionState::Mounted && mounted_letter.is_some();
        let can_connect = matches!(
            state,
            SessionState::Disconnected
                | SessionState::Error
                | SessionState::Offline
                | SessionState::Unauthorized
        );
        let can_mount = state == SessionState::Connected;
        let can_unmount = state == SessionState::Mounted;
        let can_disconnect = matches!(
            state,
            SessionState::Connected
                | SessionState::Mounted
                | SessionState::Offline
                | SessionState::Unauthorized
                | SessionState::Error
        );
        let is_root = session.is_root();
        let drive_text = mounted_letter
            .map(|c| format!("{c}:"))
            .unwrap_or_else(|| "—".to_string());
        let detail = if matches!(state, SessionState::Connected | SessionState::Mounted) {
            config.root_path.clone()
        } else if status_text == state_text {
            String::new()
        } else {
            status_text.clone()
        };
        let model = session.model_name();
        let name_tip = match &model {
            Some(m) if !m.is_empty() && !m.eq_ignore_ascii_case(&display_name) => {
                if m.eq_ignore_ascii_case(&endpoint) {
                    endpoint.clone()
                } else {
                    format!("{m} · {endpoint}")
                }
            }
            _ => endpoint.clone(),
        };

        // 预取本地化文本，闭包里只动局部变量
        let t_open = i18n::t("device.open");
        let t_mount = i18n::t("device.mount");
        let t_unmount = i18n::t("device.unmount");
        let t_connect = i18n::t("device.connect");
        let t_disconnect = i18n::t("device.disconnect");
        let t_remove = i18n::t("device.remove");
        let t_root_label = i18n::t("device.rootLabel");
        let t_settings = i18n::t("device.settings");
        let t_auto_connect = i18n::t("device.autoConnect");
        let t_auto_mount = i18n::t("device.autoMount");
        let t_more = i18n::t("device.more");
        let t_open_drive = i18n::t("device.openDrive");
        let t_not_mounted = i18n::t("device.notMounted");
        let t_root_badge = i18n::t("device.rootBadgeTooltip");
        let t_name_label = i18n::t("device.nameLabel");
        let t_name_ph = i18n::t("device.namePlaceholder");
        let t_letter_label = i18n::t("device.letterLabel");
        let t_apply = i18n::t("device.apply");
        let t_cancel = i18n::t("device.cancel");

        let menu_presets: Vec<(String, String)> = vec![
            (i18n::t("rootPreset.sdcard"), "/sdcard".to_string()),
            ("/storage/emulated/0".to_string(), "/storage/emulated/0".to_string()),
            ("/data/local/tmp".to_string(), "/data/local/tmp".to_string()),
            (i18n::t("rootPreset.data"), "/data".to_string()),
            (i18n::t("rootPreset.system"), "/system".to_string()),
            (i18n::t("rootPreset.all"), "/".to_string()),
        ];
        let small_presets: [(&str, &str); 5] = [
            ("/sdcard", "/sdcard"),
            ("/storage/emulated/0", "/storage/emulated/0"),
            ("/data", "/data"),
            ("/system", "/system"),
            ("/", "/"),
        ];

        let mut action: Option<RowAction> = None;
        let mut apply_settings: Option<(String, String)> = None;
        let mut cancel_settings = false;
        let mut drive_choice: Option<String> = None;
        let mut inner_clicked = false;
        let mut row_response: Option<cpui::Response> = None;
        let mounted_for_panel = is_mounted;

        let drive_before = config
            .drive_letter
            .clone()
            .unwrap_or_default()
            .to_uppercase();
        let drive_opts: Vec<(String, String)> = {
            let used = DriveLetters::get_used();
            let mut opts = vec![(String::new(), i18n::t("drive.auto"))];
            for letter in "DEFGHIJKLMNOPQRSTUVWXYZ".chars() {
                if !used.contains(&letter) {
                    opts.push((letter.to_string(), format!("{letter}:")));
                }
            }
            // 当前已配置的盘符即使已被占用（正在挂载）也要出现在列表里，否则下拉框显示空白。
            if !drive_before.is_empty() && !opts.iter().any(|(v, _)| v == &drive_before) {
                opts.push((drive_before.clone(), format!("{drive_before}:")));
            }
            opts
        };

        ui.container(
            Style::column()
                .w_fill()
                .mb(6.)
                .rounded(8.)
                .bg(t.muted),
        )
        .children(|ui| {
            let ((), resp) = ui
                .container(Style::row().w_fill().h(40.).items_center().gap(8.).px(8.))
                .children_with_response(|ui| {
                    ui.text("●").text_size(10.).text_color(color);

                    ui.row().w_fill().items_center().gap(8.).children(|ui| {
                        ui.text(&display_name).text_size(13.).font_semibold().truncate().tooltip(&name_tip);
                        ui.text(&state_text).text_size(11.5).font_semibold().text_color(color);
                        if !detail.is_empty() {
                            ui.text(&detail).text_sm().muted().truncate().tooltip(&status_text);
                        }
                    });

                    if is_root {
                        ui.badge("ROOT").warning().tooltip(&t_root_badge);
                    }

                    // 注意：这枚盘符按钮的「形状/数量」在整个设备行里必须与状态无关。
                    // CPUI 的控件 id 是「父级 + 同类控件序号」，如果未挂载时换成 Badge、
                    // 挂载时才是 Button，后面 `⋯` 按钮的 id 会随状态在 Button#0 / Button#1
                    // 之间跳。菜单还在淡出时状态一旦切换（Connecting/Connected/Mounted），
                    // 旧 id 的锚点矩形在新一帧里不存在 → 菜单会被摆到窗口左上角闪一下。
                    // 所以这里始终用按钮，仅按是否已挂载切换 enabled 和 tooltip。
                    let drive_tip = if is_mounted {
                        t_open_drive.clone()
                    } else {
                        t_not_mounted.clone()
                    };
                    if ui
                        .button(&drive_text)
                        .small()
                        .outline()
                        .disabled(!is_mounted)
                        .tooltip(&drive_tip)
                        .clicked()
                        && is_mounted
                    {
                        inner_clicked = true;
                        if let Some(letter) = mounted_letter {
                            action = Some(RowAction::OpenDrive(letter));
                        }
                    }

                    let more = ui
                        .button("")
                        .icon(IconName::More)
                        .ghost()
                        .small()
                        .icon_only()
                        .tooltip(&t_more)
                        .response();
                    ui.dropdown_menu(&more).children(|ui| {
                        // 同理：菜单项必须始终按同样顺序创建，只切换 disabled/checked，
                        // 否则状态变化会让后面「挂载根」子菜单行的 id 漂移，连同上面的
                        // 锚点问题一起造成菜单闪到左上角。
                        if ui.menu_item(&t_open).disabled(!is_mounted).clicked() {
                            inner_clicked = true;
                            if let Some(letter) = mounted_letter {
                                action = Some(RowAction::OpenDrive(letter));
                            }
                        }
                        if ui.menu_item(&t_mount).disabled(!can_mount).clicked() {
                            inner_clicked = true;
                            action = Some(RowAction::Mount);
                        }
                        if ui.menu_item(&t_unmount).disabled(!can_unmount).clicked() {
                            inner_clicked = true;
                            action = Some(RowAction::Unmount);
                        }
                        if ui.menu_item(&t_connect).disabled(!can_connect).clicked() {
                            inner_clicked = true;
                            action = Some(RowAction::Connect);
                        }
                        if ui.menu_item(&t_disconnect).disabled(!can_disconnect).clicked() {
                            inner_clicked = true;
                            action = Some(RowAction::Disconnect);
                        }
                        ui.menu_separator();
                        ui.submenu(&t_root_label).children(|ui| {
                            ui.menu_label(&config.root_path);
                            ui.menu_separator();
                            for (label, value) in &menu_presets {
                                if ui.menu_item(label).clicked() {
                                    inner_clicked = true;
                                    action = Some(RowAction::PickRoot(value.clone()));
                                }
                            }
                        });
                        if ui.menu_item(&t_settings).clicked() {
                            inner_clicked = true;
                            action = Some(RowAction::ToggleSettings);
                        }
                        ui.menu_separator();
                        if ui
                            .menu_item(&t_auto_connect)
                            .checked(config.auto_connect)
                            .clicked()
                        {
                            inner_clicked = true;
                            action = Some(RowAction::SetAutoConnect(!config.auto_connect));
                        }
                        if ui
                            .menu_item(&t_auto_mount)
                            .checked(config.auto_mount)
                            .clicked()
                        {
                            inner_clicked = true;
                            action = Some(RowAction::SetAutoMount(!config.auto_mount));
                        }
                        ui.menu_separator();
                        if ui.menu_item(&t_remove).danger().clicked() {
                            inner_clicked = true;
                            action = Some(RowAction::Remove);
                        }
                    });
                });
            row_response = Some(resp);

            if dui.editing {
                let mut drive_val = drive_before.clone();
                ui.column().w_fill().pl(18.).pr(8.).pb(8.).gap(8.).children(|ui| {
                    ui.row().w_fill().items_center().gap(8.).children(|ui| {
                        ui.text(&t_name_label).text_sm().muted().w(54.);
                        ui.text_input(&mut dui.name_draft)
                            .placeholder(&t_name_ph)
                            .small()
                            .w_fill();
                    });
                    ui.row().w_fill().items_center().gap(8.).children(|ui| {
                        ui.text(&t_letter_label).text_sm().muted().w(54.);
                        let _ = ui
                            .select(&mut drive_val, &drive_opts)
                            .small()
                            .w(132.)
                            .disabled(mounted_for_panel);
                    });
                    ui.row().w_fill().items_center().gap(8.).children(|ui| {
                        ui.text(&t_root_label).text_sm().muted().w(54.);
                        ui.text_input(&mut dui.root_draft)
                            .placeholder("/sdcard")
                            .small()
                            .w_fill();
                        let arrow = ui
                            .button("")
                            .icon(IconName::ChevronDown)
                            .ghost()
                            .small()
                            .icon_only()
                            .tooltip(i18n::t("device.presetsTooltip"))
                            .response();
                        ui.dropdown_menu(&arrow).children(|ui| {
                            for (label, value) in &menu_presets {
                                if ui.menu_item(label).clicked() {
                                    dui.root_draft = value.clone();
                                }
                            }
                        });
                    });
                    ui.flow().gap(6.).children(|ui| {
                        for (label, value) in small_presets {
                            if ui.button(label).small().outline().clicked() {
                                dui.root_draft = value.to_string();
                            }
                        }
                    });
                    ui.row().w_fill().justify_end().gap(6.).items_center().children(|ui| {
                        if ui.button(&t_cancel).ghost().small().clicked() {
                            cancel_settings = true;
                        }
                        if ui.button(&t_apply).primary().small().clicked() {
                            apply_settings = Some((dui.name_draft.clone(), dui.root_draft.clone()));
                        }
                    });
                });
                if drive_val != drive_before {
                    drive_choice = Some(drive_val);
                }
            }

            if let Some(error) = &dui.error {
                ui.text(error)
                    .text_size(11.)
                    .text_color(Color::hex(C_BAD))
                    .ml(18.)
                    .mb(6.);
            }
        });

        let row_clicked = row_response.map(|r| r.clicked()).unwrap_or(false);
        if row_clicked && !inner_clicked && action.is_none() {
            action = Some(RowAction::ToggleSettings);
        }

        // 执行动作
        match action {
            Some(RowAction::ToggleSettings) => {
                if dui.editing {
                    dui.editing = false;
                    dui.root_draft = config.root_path.clone();
                    dui.name_draft = config.display_name.clone().unwrap_or_default();
                } else {
                    dui.editing = true;
                    dui.root_draft = config.root_path.clone();
                    dui.name_draft = config.display_name.clone().unwrap_or_default();
                    dui.error = None;
                }
            }
            Some(RowAction::PickRoot(root)) => {
                let normalized = DeviceSession::normalize_root_path(Some(&root));
                dui.error = None;
                if normalized != config.root_path || state == SessionState::Error {
                    self.act_apply_root(session, normalized);
                }
            }
            Some(RowAction::OpenDrive(letter)) => self.act_open_drive(letter),
            Some(RowAction::Connect) => {
                dui.error = None;
                self.act_connect(session);
            }
            Some(RowAction::Mount) => {
                dui.error = None;
                self.act_mount(session);
            }
            Some(RowAction::Unmount) => {
                dui.error = None;
                self.act_unmount(session);
            }
            Some(RowAction::Disconnect) => {
                dui.error = None;
                self.act_disconnect(session);
            }
            Some(RowAction::Remove) => self.act_remove(session),
            Some(RowAction::SetAutoConnect(value)) => {
                self.update_session_config(session, |cfg| cfg.auto_connect = value);
            }
            Some(RowAction::SetAutoMount(value)) => {
                self.update_session_config(session, |cfg| cfg.auto_mount = value);
            }
            None => {}
        }

        if let Some(letter) = drive_choice {
            let value = if letter.is_empty() { None } else { Some(letter) };
            self.update_session_config(session, |cfg| cfg.drive_letter = value);
        }
        if cancel_settings {
            dui.editing = false;
            dui.root_draft = config.root_path.clone();
            dui.name_draft = config.display_name.clone().unwrap_or_default();
            dui.error = None;
        }
        if let Some((name, root)) = apply_settings {
            dui.editing = false;
            dui.root_draft = root.clone();
            dui.name_draft = name.clone();
            dui.error = None;
            self.apply_settings(session, &name, &root);
        }

        if dui.editing || dui.error.is_some() {
            self.device_ui.insert(endpoint, dui);
        } else {
            self.device_ui.remove(&endpoint);
        }
    }

    fn draw_discovered_card(&mut self, ui: &mut Ui<'_>) {
        let t = ui.theme();
        let items = self.discovered.clone();
        let count_text = self.discovered_count.clone();
        let mut clicked: Option<String> = None;

        let connect_label = i18n::t("device.connect");
        let mount_label = i18n::t("device.mount");

        ui.container(
            Style::column()
                .w_fill()
                .p(14.)
                .gap(8.)
                .rounded(10.)
                .bg(t.surface)
                .border(1., t.border),
        )
        .children(|ui| {
            ui.row().w_fill().items_center().justify_between().children(|ui| {
                ui.text(i18n::t("discovered.title")).font_semibold().text_size(14.);
                ui.text(&count_text).text_sm().muted();
            });
            if items.is_empty() {
                ui.text(i18n::t("devices.discoveredNone")).text_sm().muted();
            } else {
                ui.scroll().w_fill().max_h(128.).scrollbar(Scrollbar::Auto).children(|ui| {
                    for item in &items {
                        let label = if item.saved { &connect_label } else { &mount_label };
                        ui.row().w_fill().items_center().gap(8.).py(4.).children(|ui| {
                            ui.text("●")
                                .text_size(8.)
                                .text_color(if item.online {
                                    Color::hex(C_GOOD)
                                } else {
                                    Color::hex(C_MUTED)
                                });
                            ui.column().w_fill().gap(1.).children(|ui| {
                                ui.text(&item.name).text_size(12.5).truncate();
                                ui.text(&item.serial).text_sm().muted().truncate();
                            });
                            ui.text(describe_state(item.state)).text_sm().muted();
                            if item.online && ui.button(label).small().clicked() {
                                clicked = Some(item.serial.clone());
                            }
                        });
                    }
                });
            }
        });

        if let Some(serial) = clicked {
            if let Some(item) = items.iter().find(|d| d.serial == serial) {
                self.act_mount_discovered(item);
            }
        }
    }

    fn draw_add_card(&mut self, ui: &mut Ui<'_>) {
        let t = ui.theme();
        let mut add = false;
        let busy = self.is_busy;

        let drive_opts: Vec<(String, String)> = {
            let used = DriveLetters::get_used();
            let mut opts = vec![(String::new(), i18n::t("drive.auto"))];
            for letter in "DEFGHIJKLMNOPQRSTUVWXYZ".chars() {
                if !used.contains(&letter) {
                    opts.push((letter.to_string(), format!("{letter}:")));
                }
            }
            opts
        };
        let presets: Vec<(String, String)> = vec![
            (i18n::t("rootPreset.sdcard"), "/sdcard".to_string()),
            ("/storage/emulated/0".to_string(), "/storage/emulated/0".to_string()),
            ("/data/local/tmp".to_string(), "/data/local/tmp".to_string()),
            (i18n::t("rootPreset.data"), "/data".to_string()),
            (i18n::t("rootPreset.system"), "/system".to_string()),
            (i18n::t("rootPreset.all"), "/".to_string()),
        ];

        ui.container(
            Style::column()
                .w_fill()
                .p(14.)
                .gap(10.)
                .rounded(10.)
                .bg(t.surface)
                .border(1., t.border),
        )
        .children(|ui| {
            ui.text(i18n::t("add.title")).font_semibold().text_size(14.);
            ui.row().w_fill().gap(8.).children(|ui| {
                ui.text_input(&mut self.new_endpoint)
                    .placeholder("192.168.1.20:5555")
                    .w_fill();
                ui.text_input(&mut self.new_name)
                    .placeholder(i18n::t("add.namePlaceholder"))
                    .w(150.);
            });
            ui.row().w_fill().gap(8.).items_center().children(|ui| {
                ui.row().w_fill().gap(4.).items_center().children(|ui| {
                    ui.text_input(&mut self.new_root)
                        .tooltip(i18n::t("add.rootTooltip"))
                        .w_fill();
                    let arrow = ui
                        .button("")
                        .icon(IconName::ChevronDown)
                        .ghost()
                        .small()
                        .icon_only()
                        .tooltip(i18n::t("device.presetsTooltip"))
                        .response();
                    ui.dropdown_menu(&arrow).children(|ui| {
                        for (label, value) in &presets {
                            if ui.menu_item(label).clicked() {
                                self.new_root = value.clone();
                            }
                        }
                    });
                });
                let _ = ui
                    .select(&mut self.new_drive, &drive_opts)
                    .w(96.)
                    .aria_label(i18n::t("device.preferredDrive"));
                if ui
                    .button(i18n::t("add.connectAndMount"))
                    .primary()
                    .disabled(busy)
                    .clicked()
                {
                    add = true;
                }
            });
            ui.row().w_fill().gap(18.).items_center().children(|ui| {
                ui.checkbox(&mut self.new_auto_connect, i18n::t("add.autoConnectOnStart"));
                ui.checkbox(&mut self.new_auto_mount, i18n::t("add.autoMountAfterConnect"));
            });
            ui.container(Style::row().w_fill().h(1.).bg(t.border)).children(|_| {});
            ui.column().w_fill().gap(6.).children(|ui| {
                ui.text(i18n::t("add.prerequisites")).font_semibold().text_size(13.);
                ui.text(i18n::t("add.prerequisitesText")).text_sm().muted();
            });
        });

        if add {
            self.act_add_device();
        }
    }

    // ===== 日志 =====

    fn draw_logs(&mut self, ui: &mut Ui<'_>) {
        let rows = self.log.visible_rows();
        self.log_paint_rows = build_log_paint_rows(&rows);
        // 选区锚定的日志被过滤掉 / 被环形缓冲淘汰后失效。
        if let Some(sel) = self.log.selection {
            let exists = |id: u64| self.log_paint_rows.iter().any(|r| r.id == id);
            if !exists(sel.anchor.id) || !exists(sel.head.id) {
                self.log.selection = None;
                self.log.dragging = false;
            }
        }
        let selected_text = self.log_selected_text();
        let has_selection = selected_text.as_ref().is_some_and(|(t, _)| !t.is_empty());
        let selected_lines = selected_text.as_ref().map(|(_, n)| *n).unwrap_or(0);
        let search_empty = self.log.search.trim().is_empty();

        let count_text = if search_empty {
            i18n::count("logs.count", rows.len() as i64)
        } else {
            i18n::f(
                "logs.searchCount",
                &[rows.len().to_string(), self.log.filtered_total().to_string()],
            )
        };

        let mut want_toggle = false;
        let mut want_clear = false;
        let mut want_open_dir = false;
        let mut want_copy_all = false;
        let mut want_copy_selected = false;
        let mut want_level: Option<usize> = None;
        let mut clear_search = false;

        let hint = self
            .log
            .copy_hint
            .as_ref()
            .filter(|(_, at)| at.elapsed().as_secs_f32() < 2.0)
            .map(|(text, _)| text.clone());

        let level_opts: Vec<(usize, String)> = vec![
            (0, i18n::t("logs.level.info")),
            (1, i18n::t("logs.level.all")),
            (2, i18n::t("logs.level.warn")),
            (3, i18n::t("logs.level.error")),
        ];
        let t = ui.theme();
        let copy_selected_label = if selected_lines <= 1 {
            i18n::t("logs.copySelected.one")
        } else {
            i18n::f("logs.copySelected", &[selected_lines.to_string()])
        };

        ui.container(Style::row().w_fill().px(22.).pb(0.))
            .children(|ui| {
                ui.container(
                    Style::column()
                        .w_fill()
                        .px(14.)
                        .py(10.)
                        .gap(8.)
                        .rounded(10.)
                        .bg(t.surface)
                        .border(1., t.border),
                )
                .children(|ui| {
                    ui.row().w_fill().items_center().gap(8.).children(|ui| {
                        ui.text(i18n::t("logs.title")).font_semibold().text_size(14.);
                        ui.text(count_text).text_sm().muted();
                        let mut level_val = self.log.level;
                        let _ = ui.select(&mut level_val, &level_opts).small().w(128.);
                        if level_val != self.log.level {
                            want_level = Some(level_val);
                        }
                        ui.text_input(&mut self.log.search)
                            .placeholder(i18n::t("logs.searchPlaceholder"))
                            .small()
                            .w(180.);
                        if !self.log.search.is_empty()
                            && ui
                                .button("")
                                .icon(IconName::Close)
                                .ghost()
                                .small()
                                .icon_only()
                                .tooltip(i18n::t("logs.searchClear"))
                                .clicked()
                        {
                            clear_search = true;
                        }
                        ui.spacer();
                        if let Some(hint) = &hint {
                            ui.text(hint).text_sm().text_color(Color::hex(C_GOOD));
                        }
                        if has_selection
                            && ui.button(&copy_selected_label).ghost().small().clicked()
                        {
                            want_copy_selected = true;
                        }
                        if ui.button(i18n::t("logs.copyAll")).ghost().small().clicked() {
                            want_copy_all = true;
                        }
                        if ui.button(i18n::t("logs.clear")).ghost().small().clicked() {
                            want_clear = true;
                        }
                        if ui.button(i18n::t("logs.openFolder")).ghost().small().clicked() {
                            want_open_dir = true;
                        }
                        if ui.button(i18n::t("logs.toggle")).ghost().small().clicked() {
                            want_toggle = true;
                        }
                    });

                    if self.log.visible {
                        ui.container(
                            Style::column()
                                .w_fill()
                                .h(132.)
                                .rounded(8.)
                                .bg(Color::hex(C_LOG_BG))
                                .p(6.),
                        )
                        .children(|ui| {
                            if rows.is_empty() && !search_empty {
                                ui.column()
                                    .w_fill()
                                    .h_fill()
                                    .items_center()
                                    .justify_center()
                                    .children(|ui| {
                                        ui.text(i18n::t("logs.noMatch")).text_sm().muted();
                                    });
                            } else {
                                let total_h =
                                    (rows.len() as f32 * LOG_ROW_H).max(LOG_ROW_H);
                                let mut area_resp = None;
                                let ((), scroll_resp) = ui
                                    .scroll()
                                    .w_fill()
                                    .h_fill()
                                    .stick_to_end()
                                    .scrollbar(Scrollbar::Hover)
                                    .children_with_response(|ui| {
                                        area_resp = Some(
                                            ui.custom_area(LOG_PAINT_TAG, Sizing::FILL, total_h)
                                                .opaque()
                                                .focusable()
                                                .keys(&[Key::Escape])
                                                .track_pointer()
                                                .response(),
                                        );
                                    });
                                self.log_viewport =
                                    ui.scroll_viewport(&scroll_resp).unwrap_or_default();
                                if let Some(area) = area_resp {
                                    self.handle_log_input(ui, &area, &scroll_resp);
                                }
                            }
                        });
                    }
                });
            });

        if let Some(level) = want_level {
            self.log.level = level;
        }
        if clear_search {
            self.log.search.clear();
        }
        if want_toggle {
            self.log.visible = !self.log.visible;
        }
        if want_clear {
            self.log.buffer.clear();
            self.log.selection = None;
            self.log.dragging = false;
            self.log.search.clear();
        }
        if want_open_dir {
            if let Some(dir) = self.host.log.log_dir() {
                crate::win::open_folder(&dir.display().to_string());
            }
        }
        if want_copy_all {
            let lines: Vec<String> = rows.iter().map(|(_, e)| full_line(e)).collect();
            self.log.copy_hint = Some((
                i18n::count("logs.copied", lines.len() as i64),
                Instant::now(),
            ));
            self.pending_copy = Some(lines.join("\r\n"));
        } else if want_copy_selected && has_selection {
            if let Some((text, lines)) = &selected_text {
                self.pending_copy = Some(text.clone());
                self.log.copy_hint =
                    Some((i18n::count("logs.copied", *lines as i64), Instant::now()));
            }
        }

        // 复制提示 2 秒后消失
        if let Some((_, at)) = &self.log.copy_hint {
            if at.elapsed().as_secs_f32() < 2.0 {
                ui.request_repaint_after(std::time::Duration::from_millis(250));
            } else {
                self.log.copy_hint = None;
            }
        }
    }

    /// 选区按阅读顺序排出：（起始行下标，起始字节偏移，结束行下标，结束字节偏移）。
    fn log_selection_ordered(&self) -> Option<(usize, usize, usize, usize)> {
        let sel = self.log.selection?;
        let a = self.log_paint_rows.iter().position(|r| r.id == sel.anchor.id)?;
        let b = self.log_paint_rows.iter().position(|r| r.id == sel.head.id)?;
        let anchor_off = clamp_char_boundary(&self.log_paint_rows[a].text, sel.anchor.offset);
        let head_off = clamp_char_boundary(&self.log_paint_rows[b].text, sel.head.offset);
        if a < b || (a == b && anchor_off <= head_off) {
            Some((a, anchor_off, b, head_off))
        } else {
            Some((b, head_off, a, anchor_off))
        }
    }

    /// 当前拖选选中的文本（按行用 CRLF 连接）与行数。
    fn log_selected_text(&self) -> Option<(String, usize)> {
        let (sr, so, er, eo) = self.log_selection_ordered()?;
        let mut lines = Vec::with_capacity(er.saturating_sub(sr) + 1);
        for i in sr..=er {
            let text = &self.log_paint_rows[i].text;
            let from = if i == sr { so } else { 0 };
            let to = if i == er { eo } else { text.len() };
            let (from, to) = (from.min(text.len()), to.min(text.len()));
            if from <= to {
                lines.push(text[from..to].to_string());
            }
        }
        let count = lines.len();
        let joined = lines.join("\r\n");
        Some((joined, count))
    }

    /// 指针窗口坐标 → 日志行内字符偏移（等宽字体按 cell 估算，宽字符按 2 格）。
    fn log_hit(&self, area_rect: Rect, px: f32, py: f32) -> Option<LogPos> {
        let len = self.log_paint_rows.len();
        if len == 0 {
            return None;
        }
        let row_f = ((py - area_rect.y) / LOG_ROW_H).floor();
        let row = (row_f.max(0.0) as usize).min(len - 1);
        let local_x = px - (area_rect.x + LOG_TEXT_PAD);
        let item = &self.log_paint_rows[row];
        let offset = index_at_x(&item.text, local_x, self.log_cell_w);
        Some(LogPos {
            id: item.id,
            offset,
        })
    }

    fn handle_log_input(
        &mut self,
        ui: &mut Ui<'_>,
        area: &cpui::Response,
        scroll: &cpui::Response,
    ) {
        if self.log_paint_rows.is_empty() {
            self.log.dragging = false;
            return;
        }
        if area.hovered() {
            ui.set_cursor(CursorIcon::Text);
        }
        let area_rect = area.rect();
        let pointer = ui.input().pointer;

        if area.pressed() {
            if let Some((px, py)) = pointer {
                if let Some(hit) = self.log_hit(area_rect, px, py) {
                    if !self.log.dragging {
                        self.log.dragging = true;
                        let shift = ui.input().shift;
                        match (shift, self.log.selection) {
                            (true, Some(sel)) => {
                                self.log.selection = Some(LogSelection {
                                    anchor: sel.anchor,
                                    head: hit,
                                });
                            }
                            _ => {
                                self.log.selection = Some(LogSelection {
                                    anchor: hit,
                                    head: hit,
                                });
                            }
                        }
                    } else if let Some(sel) = &mut self.log.selection {
                        sel.head = hit;
                    }
                }
                // 拖到可视区上下边缘时自动滚动。
                if self.log.dragging {
                    if let Some(vp) = ui.scroll_viewport(scroll) {
                        if vp.h > 0.0 && (py < vp.y + 8.0 || py > vp.bottom() - 8.0) {
                            let off = ui.scroll_offset(scroll);
                            let delta = if py < vp.y + 8.0 { -LOG_ROW_H } else { LOG_ROW_H };
                            ui.set_scroll_offset(scroll, (off + delta).max(0.0));
                            ui.request_repaint_after(std::time::Duration::from_millis(30));
                        }
                    }
                }
            }
        } else {
            self.log.dragging = false;
        }

        // 双击选词，三击选中整行（在松开那一帧判定）。
        if area.clicked() && area.clicks() >= 2 {
            if let Some((px, py)) = pointer {
                if let Some(hit) = self.log_hit(area_rect, px, py) {
                    if let Some(row) = self.log_paint_rows.iter().find(|r| r.id == hit.id) {
                        let (start, end) = if area.clicks() >= 3 {
                            (0, row.text.len())
                        } else {
                            word_range(&row.text, hit.offset)
                        };
                        if end > start {
                            self.log.selection = Some(LogSelection {
                                anchor: LogPos {
                                    id: hit.id,
                                    offset: start,
                                },
                                head: LogPos {
                                    id: hit.id,
                                    offset: end,
                                },
                            });
                        }
                    }
                }
            }
        }

        if area.focused() {
            if ui.shortcut_pressed(Shortcut::command('c')) {
                self.copy_log_selection(ui);
            }
            if ui.key_pressed_on(area, Key::Escape) {
                self.log.selection = None;
                self.log.dragging = false;
            }
        }
    }

    fn copy_log_selection(&mut self, ui: &mut Ui<'_>) {
        if let Some((text, lines)) = self.log_selected_text() {
            if !text.is_empty() {
                ui.copy_text(&text);
                self.log.copy_hint = Some((
                    i18n::count("logs.copied", lines as i64),
                    Instant::now(),
                ));
                ui.request_repaint_after(std::time::Duration::from_millis(250));
            }
        }
    }

    /// 用 cpui_render::Frame 自绘日志区（Winc 编辑器同款思路）：
    /// 只绘制当前滚动可见的行，每个色段用 text_in 画，选区按字节偏移画高亮。
    pub fn paint_log(&mut self, frame: &mut Frame<'_>, rect: Rect) {
        let font = Font::mono(11.0);
        let metrics = frame.metrics(font);
        self.log_cell_w = metrics.cell.max(1.0);
        let bg = Color::hex(C_LOG_BG);
        frame.rect(rect, bg);
        let rows_len = self.log_paint_rows.len();
        if rows_len == 0 {
            return;
        }
        let vp = self.log_viewport;
        let clip = if vp.w > 0.0 && vp.h > 0.0 {
            rect.intersect(vp)
        } else {
            rect
        };
        if clip.w <= 0.0 || clip.h <= 0.0 {
            return;
        }
        let time_color = Color::hex(0x7C838D);
        let text_color = Color::hex(C_LOG_TEXT);
        let selection_color = Color::hex(C_SELECTED).alpha(0.55);
        let text_x = rect.x + LOG_TEXT_PAD;
        let baseline_offset = ((LOG_ROW_H - (metrics.ascent + metrics.descent)) / 2.0
            + metrics.ascent)
            .max(0.0);
        let sel = self.log_selection_ordered();
        let first = (((clip.y - rect.y) / LOG_ROW_H).floor().max(0.0) as usize).min(rows_len);
        let last = ((((clip.bottom() - rect.y) / LOG_ROW_H).ceil().max(0.0) as usize) + 1)
            .min(rows_len);
        for i in first..last {
            let row = &self.log_paint_rows[i];
            let row_y = rect.y + i as f32 * LOG_ROW_H;
            let baseline_y = row_y + baseline_offset;
            let text = row.text.as_str();
            if let Some((sr, so, er, eo)) = sel {
                if i >= sr && i <= er {
                    let from = if i == sr { so.min(text.len()) } else { 0 };
                    let to = if i == er { eo.min(text.len()) } else { text.len() };
                    if to > from {
                        let xs = text_x + frame.caret_x(font, text, TextDirection::Ltr, from);
                        let xe = text_x + frame.caret_x(font, text, TextDirection::Ltr, to);
                        let highlight =
                            Rect::new(xs, row_y, (xe - xs).max(1.0), LOG_ROW_H).intersect(clip);
                        if highlight.w > 0.0 && highlight.h > 0.0 {
                            frame.rect(highlight, selection_color);
                        }
                    }
                }
            }
            // text_in 从传入的 x 开始画该子区间，所以每段都要加上它在整行里的前缀宽度。
            if row.time_end <= text.len() {
                frame.text_in(
                    font,
                    (text_x, baseline_y),
                    text,
                    0..row.time_end,
                    time_color,
                    clip,
                );
            }
            if row.level_end <= text.len() && row.level_end > row.level_start {
                let lx = text_x + frame.caret_x(font, text, TextDirection::Ltr, row.level_start);
                frame.text_in(
                    font,
                    (lx, baseline_y),
                    text,
                    row.level_start..row.level_end,
                    level_color(row.level),
                    clip,
                );
            }
            let msg_start = row.level_end + 1;
            if msg_start <= text.len() {
                let mx = text_x + frame.caret_x(font, text, TextDirection::Ltr, msg_start);
                frame.text_in(
                    font,
                    (mx, baseline_y),
                    text,
                    msg_start..text.len(),
                    text_color,
                    clip,
                );
            }
        }
    }

    // ===== 页脚 =====

    fn draw_footer(&mut self, ui: &mut Ui<'_>) {
        let config_text = self.host.config_path.display().to_string();
        ui.row().w_fill().px(24.).py(8.).items_center().children(|ui| {
            ui.text(i18n::t("app.footer")).text_sm().muted();
            ui.spacer();
            ui.text(&config_text).text_sm().muted().truncate().tooltip(&config_text);
        });
    }
}

fn status_chip(ui: &mut Ui<'_>, text: &str, color: Color, tooltip: &str) {
    let t = ui.theme();
    let ((), resp) = ui
        .container(Style::row().items_center().gap(6.).px(8.).py(4.).rounded(6.).bg(t.muted))
        .children_with_response(|ui| {
            ui.text("●").text_size(9.).text_color(color);
            ui.text(text).text_size(12.);
        });
    ui.tooltip(&resp, tooltip);
}

fn full_line(entry: &LogEntry) -> String {
    let category = if entry.category.trim().is_empty() {
        String::new()
    } else {
        format!("{}: ", entry.category)
    };
    format!(
        "{} [{}] {}{}",
        entry.timestamp.format("%Y-%m-%d %H:%M:%S%.3f"),
        entry.level.short(),
        category,
        entry.message
    )
}


/// 标题栏右侧 46×34 的图标按钮（设置/最小化/最大化/关闭），带 hover / 按下高亮。
/// 关闭按钮 hover 变红，对齐原版 C# 自定义标题栏的样式。
fn caption_button(ui: &mut Ui<'_>, icon: IconName, close: bool) -> cpui::Response {
    let hover = if close {
        Color::hex(0xC42B1C)
    } else {
        Color::hex(0xFFFFFF).alpha(0.12)
    };
    let active = if close {
        Color::hex(0xB0241A)
    } else {
        Color::hex(0xFFFFFF).alpha(0.08)
    };
    let ((), response) = ui
        .row()
        .w(46.)
        .h(34.)
        .items_center()
        .justify_center()
        .hover(move |s| s.bg(hover))
        .active(move |s| s.bg(active))
        .children_with_response(|ui| {
            ui.icon(icon).size(12.).text_color(Color::hex(0xD3D6DB));
        });
    response
}

fn build_log_paint_rows(rows: &[(u64, LogEntry)]) -> Vec<LogPaintRow> {
    rows.iter()
        .map(|(id, entry)| {
            let time = entry.timestamp.format("%H:%M:%S").to_string();
            let level = entry.level.short();
            let time_end = time.len();
            let level_start = time_end + 1;
            let level_end = level_start + level.len();
            let text = format!("{time} {level} {}", entry.message);
            LogPaintRow {
                id: *id,
                level: entry.level,
                text,
                time_end,
                level_start,
                level_end,
            }
        })
        .collect()
}

fn clamp_char_boundary(text: &str, mut offset: usize) -> usize {
    offset = offset.min(text.len());
    while offset > 0 && !text.is_char_boundary(offset) {
        offset -= 1;
    }
    offset
}

/// 鼠标 x 坐标 → 行内字节偏移（等宽字体：ASCII 按 1 格，宽字符按 2 格）。
fn index_at_x(text: &str, x: f32, cell_w: f32) -> usize {
    if x <= 0.0 {
        return 0;
    }
    let cell = cell_w.max(1.0);
    let mut cur = 0.0;
    for (i, ch) in text.char_indices() {
        let w = if ch.is_ascii() { cell } else { cell * 2.0 };
        if x < cur + w * 0.5 {
            return i;
        }
        cur += w;
    }
    text.len()
}

/// 双击选词：字母数字 / `_` / `-` / `.` / `/` / `:` 连成一段；点在非词字符上不选中。
fn word_range(text: &str, offset: usize) -> (usize, usize) {
    let is_word = |ch: char| ch.is_alphanumeric() || matches!(ch, '_' | '-' | '.' | '/' | ':');
    let offset = clamp_char_boundary(text, offset);
    let probe = if offset < text.len() {
        text[offset..].chars().next()
    } else {
        text[..offset].chars().next_back()
    };
    let Some(ch) = probe else {
        return (offset, offset);
    };
    if !is_word(ch) {
        return (offset, offset);
    }
    let mut start = offset;
    let mut end = offset;
    while start > 0 {
        let prev = text[..start].chars().next_back().unwrap_or(' ');
        if !is_word(prev) {
            break;
        }
        start -= prev.len_utf8();
    }
    while end < text.len() {
        let next = text[end..].chars().next().unwrap_or(' ');
        if !is_word(next) {
            break;
        }
        end += next.len_utf8();
    }
    (start, end)
}

#[cfg(test)]
mod tests {
    use super::{clamp_char_boundary, index_at_x, word_range};

    #[test]
    fn index_at_x_maps_cells_and_wide_chars() {
        let text = "17:59:48 INF 启动";
        let cell = 6.0;
        assert_eq!(index_at_x("", 10.0, cell), 0);
        assert_eq!(index_at_x("abc", -3.0, cell), 0);
        assert_eq!(index_at_x("abc", 0.1, cell), 0);
        assert_eq!(index_at_x("abc", 2.9, cell), 0); // 第一格中点之前
        assert_eq!(index_at_x("abc", 3.1, cell), 1);
        assert_eq!(index_at_x("abc", 100.0, cell), 3);
        // 「启」占两格：前面 "17:59:48 INF " 共 13 个 ASCII 字符
        let before = "17:59:48 INF ".len();
        let x_after_ascii = 13.0 * cell;
        assert_eq!(index_at_x(text, x_after_ascii + cell * 0.9, cell), before);
        assert_eq!(index_at_x(text, x_after_ascii + cell * 1.1, cell), before + "启".len());
    }

    #[test]
    fn word_range_selects_tokens_and_keeps_boundaries() {
        let text = "17:59:48 INF 0f4cba17 => Connecting: 正在连接…";
        let off = text.find("0f4cba17").unwrap() + 3;
        assert_eq!(word_range(text, off), (text.find("0f4cba17").unwrap(), text.find("0f4cba17").unwrap() + 8));
        // 空白上双击不选中任何字符
        let space = text.find(" =>").unwrap();
        assert_eq!(word_range(text, space), (space, space));
        // 词内靠后位置也能向前取整词
        let end = text.find("Connecting:").unwrap() + "Connecting:".len();
        assert_eq!(word_range(text, end - 1), (text.find("Connecting:").unwrap(), end));
    }

    #[test]
    fn clamp_char_boundary_never_splits_utf8() {
        let text = "启动失败";
        let mut off = 2; // 落在「启」的 3 字节中间
        off = clamp_char_boundary(text, off);
        assert!(text.is_char_boundary(off));
        assert_eq!(off, 0);
        assert_eq!(clamp_char_boundary(text, 3), 3);
        assert_eq!(clamp_char_boundary(text, 100), text.len());
        assert_eq!(clamp_char_boundary("abc", 2), 2);
    }
}
