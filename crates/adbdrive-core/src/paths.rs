//! 应用的本地目录约定与 adb.exe 定位。

use std::path::{Path, PathBuf};

pub const PRODUCT_NAME: &str = "ADBDrive";

fn local_app_data() -> PathBuf {
    std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

/// `%LOCALAPPDATA%\ADBDrive`
pub fn data_dir() -> PathBuf {
    local_app_data().join(PRODUCT_NAME)
}

pub fn config_dir() -> PathBuf {
    data_dir().join("config")
}

pub fn log_dir() -> PathBuf {
    data_dir().join("logs")
}

pub fn cache_dir() -> PathBuf {
    data_dir().join("cache")
}

pub fn config_file() -> PathBuf {
    config_dir().join("config.json")
}

pub fn ensure_created() {
    let _ = std::fs::create_dir_all(data_dir());
    let _ = std::fs::create_dir_all(config_dir());
    let _ = std::fs::create_dir_all(log_dir());
    let _ = std::fs::create_dir_all(cache_dir());
}

fn file_exists(path: &Path) -> bool {
    path.is_file()
}

/// 定位本机 adb.exe：配置 → PATH → 程序目录 → 常见安装路径。
pub fn find_adb(configured: Option<&str>) -> Option<String> {
    if let Some(path) = configured {
        let trimmed = path.trim();
        if !trimmed.is_empty() && file_exists(Path::new(trimmed)) {
            if let Ok(full) = std::fs::canonicalize(trimmed) {
                return Some(strip_verbatim(&full));
            }
            return Some(trimmed.to_string());
        }
    }

    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            candidates.push(dir.join("adb.exe"));
        }
    }

    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.push(dir.join("adb.exe"));
            candidates.push(dir.join("platform-tools").join("adb.exe"));
        }
    }

    candidates.push(
        local_app_data()
            .join("Android")
            .join("Sdk")
            .join("platform-tools")
            .join("adb.exe"),
    );

    if let Some(profile) = std::env::var_os("USERPROFILE") {
        candidates.push(PathBuf::from(profile).join(".local").join("bin").join("adb.exe"));
    }

    for candidate in candidates {
        if file_exists(&candidate) {
            if let Ok(full) = std::fs::canonicalize(&candidate) {
                return Some(strip_verbatim(&full));
            }
            return Some(candidate.to_string_lossy().into_owned());
        }
    }

    None
}

fn strip_verbatim(path: &Path) -> String {
    let text = path.to_string_lossy().into_owned();
    text.strip_prefix(r"\\?\").map(str::to_string).unwrap_or(text)
}
