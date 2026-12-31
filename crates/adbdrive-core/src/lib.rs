//! ADBDrive 核心：ADB 协议、虚拟文件系统、Dokan 挂载与设备会话，不依赖任何界面框架。

pub mod adb;
pub mod config;
pub mod fs;
pub mod i18n;
pub mod log;
pub mod manager;
pub mod mount;
pub mod paths;
pub mod session;
