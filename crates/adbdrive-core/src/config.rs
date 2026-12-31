//! 配置模型与 JSON 读写。字段名与 C# 版保持一致（camelCase），可直接复用已有的 config.json。

use serde::{Deserialize, Serialize};
use std::path::Path;

/// 一台保存下来的设备配置。
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct DeviceConfig {
    /// adb 设备标识：TCP 设备为 host:port，USB 设备为序列号。
    pub endpoint: String,
    /// 用户自定义名称（为空时用手机型号）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    /// 挂载的设备根目录。
    pub root_path: String,
    /// 首选盘符（空表示自动分配）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub drive_letter: Option<String>,
    /// 启动时自动连接。
    pub auto_connect: bool,
    /// 连接成功后自动挂载。
    pub auto_mount: bool,
    /// 是否启用目录 / 属性缓存。
    pub use_cache: bool,
}

impl Default for DeviceConfig {
    fn default() -> Self {
        Self {
            endpoint: String::new(),
            display_name: None,
            root_path: "/sdcard".to_string(),
            drive_letter: None,
            auto_connect: false,
            auto_mount: false,
            use_cache: true,
        }
    }
}

impl DeviceConfig {
    /// 备注为空时视为 None。
    pub fn normalized_display_name(&self) -> Option<&str> {
        self.display_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
    }
}

/// 关闭主窗口时的行为。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CloseAction {
    /// 收进托盘继续在后台运行。
    Tray,
    /// 直接退出程序。
    Exit,
    /// 每次关闭都弹窗询问。
    Ask,
}

impl CloseAction {
    pub fn key(self) -> &'static str {
        match self {
            CloseAction::Tray => "tray",
            CloseAction::Exit => "exit",
            CloseAction::Ask => "ask",
        }
    }

    pub fn label_key(self) -> &'static str {
        match self {
            CloseAction::Tray => "closeAction.tray",
            CloseAction::Exit => "closeAction.exit",
            CloseAction::Ask => "closeAction.ask",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "tray" => Some(CloseAction::Tray),
            "exit" => Some(CloseAction::Exit),
            "ask" => Some(CloseAction::Ask),
            _ => None,
        }
    }
}

/// 应用配置。
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct AppConfig {
    pub version: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub adb_path: Option<String>,
    pub start_minimized: bool,
    /// 旧版布尔开关（关闭时收进托盘）；仍写出以兼容旧版本阅读。
    pub minimize_to_tray: bool,
    /// 关闭主窗口时的行为："tray" / "exit" / "ask"；缺省（旧配置）时由 minimize_to_tray 推导。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub close_action: Option<String>,
    /// 界面语言："system" / "zh-Hans" / "en"；None 等同 system。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
    /// 目录缓存秒数（保留字段，与旧配置兼容）。
    pub cache_seconds: i32,
    pub devices: Vec<DeviceConfig>,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            version: 1,
            adb_path: None,
            start_minimized: false,
            minimize_to_tray: true,
            close_action: Some(CloseAction::Ask.key().to_string()),
            language: None,
            cache_seconds: 3,
            devices: Vec::new(),
        }
    }
}

impl AppConfig {
    /// 生效的关闭行为：优先 closeAction；旧配置没这个字段时按 minimizeToTray 推导（true=收进托盘，false=直接退出）。
    pub fn close_action(&self) -> CloseAction {
        self.close_action
            .as_deref()
            .and_then(CloseAction::parse)
            .unwrap_or(if self.minimize_to_tray {
                CloseAction::Tray
            } else {
                CloseAction::Exit
            })
    }

    /// 写入新的关闭行为，并同步旧布尔字段供旧版本读取。
    pub fn set_close_action(&mut self, action: CloseAction) {
        self.close_action = Some(action.key().to_string());
        self.minimize_to_tray = action == CloseAction::Tray;
    }
}

pub struct ConfigStore;

impl ConfigStore {
    pub fn load(path: &Path) -> AppConfig {
        let Ok(text) = std::fs::read_to_string(path) else {
            return AppConfig::default();
        };
        if text.trim().is_empty() {
            return AppConfig::default();
        }
        serde_json::from_str(&text).unwrap_or_default()
    }

    pub fn save(path: &Path, config: &AppConfig) -> std::io::Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let json = serde_json::to_string_pretty(config)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        let temp = path.with_extension("json.tmp");
        std::fs::write(&temp, json)?;
        // std::fs::rename 在 Windows 上等价于 MoveFileEx(REPLACE_EXISTING)，可覆盖旧文件。
        std::fs::rename(&temp, path).or_else(|_| {
            let _ = std::fs::remove_file(path);
            std::fs::rename(&temp, path)
        })
    }
}
