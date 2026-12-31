//! Windows 挂载路径（\DCIM\Camera）与 Android 设备路径（/sdcard/DCIM/Camera）的转换，
//! 以及 shell 命令的安全引用。

use crate::adb::{AdbError, AdbErrorKind};

#[derive(Clone, Debug)]
pub struct DevicePathMapper {
    root: String,
}

impl DevicePathMapper {
    pub fn new(device_root: &str) -> Self {
        let mut root = if device_root.trim().is_empty() {
            "/".to_string()
        } else {
            device_root.trim().replace('\\', "/")
        };
        if !root.starts_with('/') {
            root.insert(0, '/');
        }
        if root.len() > 1 {
            while root.len() > 1 && root.ends_with('/') {
                root.pop();
            }
        }
        Self { root }
    }

    /// 设备侧的根路径，例如 /sdcard。
    pub fn root(&self) -> &str {
        &self.root
    }

    pub fn is_root_path(&self, windows_path: &str) -> bool {
        normalize(windows_path).map(|rel| rel.is_empty()).unwrap_or(false)
    }

    /// 把 Windows 相对路径转换成设备绝对路径。
    pub fn to_device_path(&self, windows_path: &str) -> Result<String, AdbError> {
        let rel = normalize(windows_path)?;
        if rel.is_empty() {
            return Ok(self.root.clone());
        }
        if self.root == "/" {
            Ok(format!("/{rel}"))
        } else {
            Ok(format!("{}/{rel}", self.root))
        }
    }

    /// 把设备路径转回 Windows 相对路径（仅用于日志 / 调试）。
    pub fn to_windows_path(&self, device_path: &str) -> String {
        if let Some(rest) = device_path.strip_prefix(&self.root) {
            let rel = rest.trim_matches('/');
            if rel.is_empty() {
                "\\".to_string()
            } else {
                format!("\\{}", rel.replace('/', "\\"))
            }
        } else {
            format!("\\{}", device_path.trim_matches('/').replace('/', "\\"))
        }
    }
}

/// 规范化相对路径：统一分隔符、去掉首尾分隔符、拒绝 `..` 和 NUL。
pub fn normalize(windows_path: &str) -> Result<String, AdbError> {
    if windows_path.is_empty() {
        return Ok(String::new());
    }
    let replaced = windows_path.replace('\\', "/");
    let mut out = String::with_capacity(replaced.len());
    for segment in replaced.split('/').filter(|s| !s.is_empty()) {
        if segment == "." {
            continue;
        }
        if segment == ".." {
            return Err(AdbError::new(AdbErrorKind::IoError, "路径中不允许出现 .."));
        }
        if segment.contains('\0') {
            return Err(AdbError::new(AdbErrorKind::IoError, "路径中包含非法字符"));
        }
        if !out.is_empty() {
            out.push('/');
        }
        out.push_str(segment);
    }
    Ok(out)
}

/// 把任意字符串安全地放进 sh 命令行（单引号包裹，内部单引号转义）。
pub fn quote(value: &str) -> String {
    if value.is_empty() {
        return "''".to_string();
    }
    format!("'{}'", value.replace('\'', "'\\''"))
}

/// Windows 通配符匹配（`*` 和 `?`），大小写不敏感。
pub struct WildcardMatcher;

impl WildcardMatcher {
    pub fn is_match(pattern: &str, name: &str) -> bool {
        if pattern.is_empty() || pattern == "*" || pattern == "*.*" {
            return true;
        }
        let p: Vec<char> = pattern.to_uppercase().chars().collect();
        let n: Vec<char> = name.to_uppercase().chars().collect();
        let (mut pi, mut ni, mut star, mut mark) = (0usize, 0usize, None::<usize>, 0usize);
        while ni < n.len() {
            if pi < p.len() && (p[pi] == '?' || p[pi] == n[ni]) {
                pi += 1;
                ni += 1;
            } else if pi < p.len() && p[pi] == '*' {
                star = Some(pi);
                pi += 1;
                mark = ni;
            } else if let Some(star_pos) = star {
                pi = star_pos + 1;
                mark += 1;
                ni = mark;
            } else {
                return false;
            }
        }
        while pi < p.len() && p[pi] == '*' {
            pi += 1;
        }
        pi == p.len()
    }
}
