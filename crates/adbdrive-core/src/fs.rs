//! 面向 Dokan 的高层文件系统封装：缓存、shell 命令拼装、错误分类。
//! 所有方法都使用设备绝对路径（/sdcard/...）。

use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::adb::device::{AdbDeviceConnection, METADATA_TIMEOUT, TRANSFER_TIMEOUT};
use crate::adb::sync::{parent_path, RecvStream};
use crate::adb::{quote, AdbEntry, AdbError, AdbErrorKind, DevicePathMapper, DiskSpace};
use crate::log::AppLog;

const METADATA_TTL: Duration = Duration::from_secs(4);
const MISS_TTL: Duration = Duration::from_secs(1);
const DIRECTORY_TTL: Duration = Duration::from_secs(3);
const SPACE_TTL: Duration = Duration::from_secs(30);

struct CacheItem<T> {
    value: T,
    expires: Instant,
}

impl<T> CacheItem<T> {
    fn new(value: T, ttl: Duration) -> Self {
        Self {
            value,
            expires: Instant::now() + ttl,
        }
    }

    fn alive(&self) -> bool {
        self.expires > Instant::now()
    }
}

pub struct AdbFileSystem {
    device: Arc<AdbDeviceConnection>,
    mapper: DevicePathMapper,
    log: Arc<AppLog>,
    /// 缓存 TTL 的全局缩放（0 表示禁用缓存），按 f32 位存。
    cache_scale: AtomicU32,
    stat_cache: Mutex<HashMap<String, CacheItem<Option<AdbEntry>>>>,
    dir_cache: Mutex<HashMap<String, CacheItem<Vec<AdbEntry>>>>,
    space_cache: Mutex<Option<CacheItem<DiskSpace>>>,
    device_tz: Mutex<Option<String>>,
}

impl AdbFileSystem {
    pub fn new(device: Arc<AdbDeviceConnection>, mapper: DevicePathMapper, log: Arc<AppLog>) -> Self {
        Self {
            device,
            mapper,
            log,
            cache_scale: AtomicU32::new(1.0f32.to_bits()),
            stat_cache: Mutex::new(HashMap::new()),
            dir_cache: Mutex::new(HashMap::new()),
            space_cache: Mutex::new(None),
            device_tz: Mutex::new(None),
        }
    }

    pub fn device(&self) -> &Arc<AdbDeviceConnection> {
        &self.device
    }

    pub fn mapper(&self) -> &DevicePathMapper {
        &self.mapper
    }

    pub fn log(&self) -> &Arc<AppLog> {
        &self.log
    }

    pub fn root(&self) -> &str {
        self.mapper.root()
    }

    /// 开启 / 关闭缓存。
    pub fn set_use_cache(&self, enabled: bool) {
        let scale = if enabled { 1.0f32 } else { 0.0f32 };
        self.cache_scale.store(scale.to_bits(), Ordering::Relaxed);
    }

    fn scale(&self, ttl: Duration) -> Duration {
        let scale = f32::from_bits(self.cache_scale.load(Ordering::Relaxed));
        if scale <= 0.0 {
            return Duration::ZERO;
        }
        ttl.mul_f32(scale)
    }

    pub fn stat(&self, path: &str, bypass_cache: bool) -> Result<Option<AdbEntry>, AdbError> {
        if self.is_root(path) {
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0);
            return Ok(Some(AdbEntry {
                name: "/".to_string(),
                full_path: self.root().to_string(),
                is_directory: true,
                is_symlink: false,
                size: 0,
                modified: now,
                mode: 0x41ED,
            }));
        }

        if !bypass_cache {
            if let Some(hit) = self.try_get_stat(path) {
                return Ok(hit);
            }
        }

        let mut sync = self.device.open_sync(METADATA_TIMEOUT)?;
        let mut entry = sync.stat(path)?;
        if let Some(item) = entry.as_mut() {
            self.resolve_symlink_kinds(std::slice::from_mut(item));
        }
        self.store_stat(path, entry.clone());
        Ok(entry)
    }

    /// 把「指向目录的符号链接」标成目录（例如根目录下的 `/sdcard -> /storage/self/primary`）。
    ///
    /// adbd 的 sync STAT 用的是 lstat，只能看出条目是 S_IFLNK；Windows 资源管理器没有
    /// POSIX 符号链接目录这种属性，如果按普通文件上报，`/sdcard` 会显示成文件、双击打不开。
    /// 这里用一次 shell 批量 `[ -d path ]` 判断链接目标是不是目录，是就把 is_directory 置真。
    fn resolve_symlink_kinds(&self, entries: &mut [AdbEntry]) {
        let indexes: Vec<usize> = entries
            .iter()
            .enumerate()
            .filter(|(_, e)| e.is_symlink && !e.is_directory)
            .map(|(i, _)| i)
            .collect();
        if indexes.is_empty() {
            return;
        }
        let mut command = String::from("for p in");
        for &i in &indexes {
            command.push(' ');
            command.push_str(&quote(&entries[i].full_path));
        }
        command.push_str("; do if [ -d \"$p\" ]; then echo Y; else echo N; fi; done");
        let Ok(result) = self.device.shell(&command) else {
            return;
        };
        if !result.success() {
            return;
        }
        let flags: Vec<&str> = result
            .stdout
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .collect();
        if flags.len() != indexes.len() {
            return;
        }
        for (&i, flag) in indexes.iter().zip(flags.iter()) {
            if *flag == "Y" {
                entries[i].is_directory = true;
            }
        }
    }

    pub fn exists(&self, path: &str) -> Result<bool, AdbError> {
        Ok(self.stat(path, false)?.is_some())
    }

    /// 校验挂载根路径是否真实存在且能被 sync 通道枚举（绕过「根路径一律当目录」的快捷判断）。
    /// 返回 None 表示不存在；符号链接也算可用（例如 /sdcard 指向 /storage/emulated/0）。
    ///
    /// 注意：adbd 在 opendir 失败时对 LIS2 会直接回 DONE（空列表）而不是 FAIL，
    /// 所以只 stat 不够——必须真的列一次目录，才能发现「能 stat 但打不开」的根
    /// （非 root 的 adbd 挂 /data、/vendor 等就是这种情况）。
    pub fn probe_root(&self) -> Result<Option<AdbEntry>, AdbError> {
        let mut sync = self.device.open_sync(METADATA_TIMEOUT)?;
        let entry = sync.stat(self.root())?;
        match &entry {
            None => return Ok(None),
            Some(e) if !e.is_directory && !e.is_symlink => return Ok(None),
            _ => {}
        }
        // 能 stat 不代表能读：用一次真实枚举确认 sync 通道有权限打开这个目录。
        self.list(self.root(), true)?;
        Ok(entry)
    }

    pub fn list(&self, path: &str, bypass_cache: bool) -> Result<Vec<AdbEntry>, AdbError> {
        if !bypass_cache {
            if let Some(hit) = self.try_get_directory(path) {
                return Ok(hit);
            }
        }
        let mut sync = self.device.open_sync(METADATA_TIMEOUT)?;
        let mut entries = sync.list(path)?;
        drop(sync);
        self.resolve_symlink_kinds(&mut entries);
        if entries.is_empty() {
            // adbd 对 opendir 失败的目录（权限不足、SELinux 拒绝等）在 LIS2 上直接回 DONE，
            // 客户端只能看到空列表。用 shell 再确认一次：目录确实为空才返回空，
            // 否则报权限不足，让资源管理器显示「拒绝访问」而不是误导性的空文件夹。
            if !self.directory_is_empty_via_shell(path)? {
                return Err(AdbError::new(
                    AdbErrorKind::PermissionDenied,
                    format!("列出目录 {path} 失败: 权限不足"),
                ));
            }
        }
        self.store_directory(path, entries.clone());
        Ok(entries)
    }

    /// 用 shell 的 `ls -a` 复核目录是否真的为空（绕开 adbd 对打不开的目录回 DONE 的行为）。
    fn directory_is_empty_via_shell(&self, path: &str) -> Result<bool, AdbError> {
        let result = self.device.shell(&format!("ls -a {}", quote(path)))?;
        if !result.success() {
            return Ok(false);
        }
        let has_entries = result
            .stdout
            .lines()
            .map(str::trim)
            .any(|line| !line.is_empty() && line != "." && line != "..");
        Ok(!has_entries)
    }

    /// 打开只读流；返回的流由调用方持有。
    pub fn open_read(&self, path: &str, size_hint: i64) -> Result<RecvStream, AdbError> {
        let sync = self.device.open_sync(TRANSFER_TIMEOUT)?;
        sync.open_read(path, size_hint)
    }

    /// 把本地流写入设备文件（覆盖）。
    pub fn push(&self, path: &str, source: &mut dyn std::io::Read, modified: Option<i64>) -> Result<(), AdbError> {
        let mut sync = self.device.open_sync(TRANSFER_TIMEOUT)?;
        sync.push(path, source, modified)?;
        sync.quit();
        self.invalidate(path);
        Ok(())
    }

    pub fn create_directory(&self, path: &str) -> Result<(), AdbError> {
        let existing = self.stat(path, true)?;
        if let Some(entry) = existing {
            if entry.is_directory {
                return Ok(());
            }
            return Err(AdbError::new(
                AdbErrorKind::AlreadyExists,
                format!("已存在同名文件: {path}"),
            ));
        }
        self.device.execute(&format!("mkdir -p {}", quote(path)))?;
        self.invalidate(path);
        Ok(())
    }

    /// 在设备上创建一个空文件（已存在则保留原内容）。
    /// 新建文件时先调这个，让"只读文件系统"这类错误在打开阶段就暴露。
    pub fn create_file(&self, path: &str) -> Result<(), AdbError> {
        self.device.execute(&format!("touch {}", quote(path)))?;
        self.invalidate(path);
        Ok(())
    }

    pub fn delete_file(&self, path: &str) -> Result<(), AdbError> {
        self.device.execute(&format!("rm -f {}", quote(path)))?;
        self.invalidate(path);
        Ok(())
    }

    pub fn delete_directory(&self, path: &str) -> Result<(), AdbError> {
        self.device.execute(&format!("rmdir {}", quote(path)))?;
        self.invalidate(path);
        Ok(())
    }

    pub fn move_entry(&self, source: &str, destination: &str, replace: bool) -> Result<(), AdbError> {
        let target = self.stat(destination, true)?;
        if let Some(entry) = target {
            if !replace {
                return Err(AdbError::new(
                    AdbErrorKind::AlreadyExists,
                    format!("目标已存在: {destination}"),
                ));
            }
            if entry.is_directory {
                // mv 会把源移动到目标目录里，这不是 Windows 期望的语义。
                return Err(AdbError::new(
                    AdbErrorKind::AlreadyExists,
                    format!("目标目录已存在: {destination}"),
                ));
            }
        }
        self.device.execute(&format!(
            "mv -f {} {}",
            quote(source),
            quote(destination)
        ))?;
        self.invalidate(source);
        self.invalidate(destination);
        Ok(())
    }

    /// 设置修改时间。失败不抛异常（只影响显示的时间戳）。
    pub fn set_last_write_time(&self, path: &str, utc_seconds: i64) -> Result<(), AdbError> {
        let quoted = quote(path);
        let attempt = (|| -> Result<(), AdbError> {
            let result = self
                .device
                .shell(&format!("touch -m -d @{utc_seconds} {quoted}"))?;
            if !result.success() {
                // 老版本 toybox 不支持 @epoch，退化为 POSIX touch -t（设备本地时间）。
                let tz = self.device_timezone();
                let offset_secs = parse_utc_offset(&tz);
                let local = chrono::DateTime::from_timestamp(utc_seconds, 0)
                    .unwrap_or_else(|| chrono::DateTime::from_timestamp(0, 0).unwrap())
                    .with_timezone(&chrono::FixedOffset::east_opt(offset_secs).unwrap_or_else(|| chrono::FixedOffset::east_opt(0).unwrap()));
                self.device.execute(&format!(
                    "touch -m -t {} {quoted}",
                    local.format("%Y%m%d%H%M.%S")
                ))?;
            }
            Ok(())
        })();

        match attempt {
            Ok(()) => {}
            Err(ex) if ex.kind == AdbErrorKind::PathNotFound => return Err(ex),
            Err(ex) => self.log.debug("FS", format!("设置时间失败 {path}: {ex}")),
        }
        self.invalidate(path);
        Ok(())
    }

    fn device_timezone(&self) -> String {
        if let Ok(guard) = self.device_tz.lock() {
            if let Some(tz) = guard.as_ref() {
                return tz.clone();
            }
        }
        let tz = self
            .device
            .shell("date +%z")
            .map(|r| r.stdout.trim().to_string())
            .unwrap_or_default();
        if let Ok(mut guard) = self.device_tz.lock() {
            *guard = Some(tz.clone());
        }
        tz
    }

    pub fn get_disk_space(&self, bypass_cache: bool) -> Result<DiskSpace, AdbError> {
        if !bypass_cache {
            if let Ok(guard) = self.space_cache.lock() {
                if let Some(item) = guard.as_ref() {
                    if item.alive() {
                        return Ok(item.value);
                    }
                }
            }
        }

        let result = self.device.shell(&format!("df -k {}", quote(self.root())))?;
        let space = Self::parse_disk_space(&result.combined());
        if let Ok(mut guard) = self.space_cache.lock() {
            *guard = Some(CacheItem::new(space, self.scale(SPACE_TTL)));
        }
        Ok(space)
    }

    pub fn parse_disk_space(output: &str) -> DiskSpace {
        let mut total = 0i64;
        let mut free = 0i64;
        for raw_line in output.split('\n') {
            let line = raw_line.trim();
            if line.is_empty() || line.to_ascii_lowercase().starts_with("filesystem") {
                continue;
            }
            let parts: Vec<&str> = line.split_whitespace().collect();
            if parts.len() < 4 {
                continue;
            }
            if let (Ok(blocks), Ok(available)) = (parts[1].parse::<i64>(), parts[3].parse::<i64>()) {
                total = blocks.saturating_mul(1024);
                free = available.saturating_mul(1024);
            }
        }
        DiskSpace {
            free_bytes: free,
            total_bytes: total,
        }
    }

    pub fn is_root(&self, path: &str) -> bool {
        let normalized = path.trim_end_matches('/');
        normalized.is_empty() || normalized == self.root()
    }

    /// 让某个路径的缓存失效（同时失效父目录与祖父目录列表、磁盘空间）。
    pub fn invalidate(&self, path: &str) {
        let parent = parent_path(path);
        let grandparent = parent_path(&parent);
        if let Ok(mut cache) = self.stat_cache.lock() {
            cache.remove(path);
            cache.remove(&parent);
        }
        if let Ok(mut cache) = self.dir_cache.lock() {
            cache.remove(path);
            cache.remove(&parent);
            cache.remove(&grandparent);
        }
        if let Ok(mut guard) = self.space_cache.lock() {
            *guard = None;
        }
    }

    pub fn invalidate_all(&self) {
        if let Ok(mut cache) = self.stat_cache.lock() {
            cache.clear();
        }
        if let Ok(mut cache) = self.dir_cache.lock() {
            cache.clear();
        }
        if let Ok(mut guard) = self.space_cache.lock() {
            *guard = None;
        }
    }

    fn try_get_stat(&self, path: &str) -> Option<Option<AdbEntry>> {
        let cache = self.stat_cache.lock().ok()?;
        let item = cache.get(path)?;
        if item.alive() {
            Some(item.value.clone())
        } else {
            None
        }
    }

    fn store_stat(&self, path: &str, entry: Option<AdbEntry>) {
        let ttl = if entry.is_none() { MISS_TTL } else { METADATA_TTL };
        let ttl = self.scale(ttl);
        if let Ok(mut cache) = self.stat_cache.lock() {
            cache.insert(path.to_string(), CacheItem::new(entry, ttl));
        }
    }

    fn try_get_directory(&self, path: &str) -> Option<Vec<AdbEntry>> {
        let cache = self.dir_cache.lock().ok()?;
        let item = cache.get(path)?;
        if item.alive() {
            Some(item.value.clone())
        } else {
            None
        }
    }

    fn store_directory(&self, path: &str, entries: Vec<AdbEntry>) {
        let ttl = self.scale(DIRECTORY_TTL);
        if let Ok(mut cache) = self.dir_cache.lock() {
            cache.insert(path.to_string(), CacheItem::new(entries, ttl));
        }
    }
}

/// 把 `+0800` / `-0430` 解析成秒偏移。
fn parse_utc_offset(text: &str) -> i32 {
    let bytes = text.as_bytes();
    if bytes.len() == 5 && (bytes[0] == b'+' || bytes[0] == b'-') {
        if let (Ok(hours), Ok(minutes)) = (text[1..3].parse::<i32>(), text[3..5].parse::<i32>()) {
            let offset = hours * 3600 + minutes * 60;
            return if bytes[0] == b'-' { -offset } else { offset };
        }
    }
    0
}
