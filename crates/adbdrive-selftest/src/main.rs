//! ADBDrive 自测：ADB 层端到端 + 挂载 / 卸载 / 重挂冒烟。
//!
//! ```text
//! adbdrive-selftest [endpoint] [root]              # ADB 层测试（默认 127.0.0.1:5555 /sdcard）
//! adbdrive-selftest [endpoint] [root] --mount      # 真挂载盘符 -> 子进程读写删 -> 卸载 -> 重挂
//! adbdrive-selftest [endpoint] [root] --switch /data  # 切换挂载根
//! adbdrive-selftest --rw Z:                        # 子进程模式：对挂载点读写删
//! adbdrive-selftest <endpoint> /sdcard --ls /data/misc  # 直接列一个目录，看成功还是错误
//! adbdrive-selftest <endpoint> /data --recover /sdcard  # 用不可访问的根连失败后换根，应自动重连
//! ```

use std::io::{Read, Write};
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::time::Instant;

use adbdrive_core::adb::{
    AdbDeviceConnection, AdbError, AdbErrorKind, AdbServerClient, DevicePathMapper,
};
use adbdrive_core::config::DeviceConfig;
use adbdrive_core::fs::AdbFileSystem;
use adbdrive_core::log::{AppLog, LogEntry, LogLevel};
use adbdrive_core::paths;
use adbdrive_core::session::{DeviceSession, SessionState};

struct Checker {
    failures: usize,
}

impl Checker {
    fn new() -> Self {
        Self { failures: 0 }
    }

    fn check(&mut self, name: &str, ok: bool, detail: Option<String>) {
        let line = match &detail {
            Some(d) => format!("{}  {name}  -> {d}", if ok { "PASS" } else { "FAIL" }),
            None => format!("{}  {name}", if ok { "PASS" } else { "FAIL" }),
        };
        println!("{line}");
        if !ok {
            self.failures += 1;
        }
    }
}

fn make_log(verbose_info: bool) -> Arc<AppLog> {
    let log = Arc::new(AppLog::new(Some(paths::log_dir()), 4000));
    log.add_listener(move |entry: &LogEntry| {
        if entry.level >= LogLevel::Info || !verbose_info {
            println!("  {}", entry.format());
        }
    });
    log
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let endpoint = args
        .first()
        .filter(|a| !a.starts_with("--"))
        .cloned()
        .unwrap_or_else(|| "127.0.0.1:5555".to_string());
    let root = args
        .get(1)
        .filter(|a| !a.starts_with("--"))
        .cloned()
        .unwrap_or_else(|| "/sdcard".to_string());

    let code = if args.iter().any(|a| a == "--rw") {
        run_read_write_child(args.last().cloned().unwrap_or_default())
    } else if let Some(pos) = args.iter().position(|a| a == "--delete") {
        let target = args.get(pos + 1).cloned().unwrap_or_default();
        println!("deleting {target}, exists={}", Path::new(&target).exists());
        match std::fs::remove_file(&target) {
            Ok(()) => {
                println!("after delete exists={}", Path::new(&target).exists());
                0
            }
            Err(ex) => {
                println!("delete failed: {ex}");
                1
            }
        }
    } else if let Some(pos) = args.iter().position(|a| a == "--ls") {
        let target = args.get(pos + 1).cloned().unwrap_or_else(|| "/".to_string());
        run_list(&endpoint, &target)
    } else if args.iter().any(|a| a == "--mount") {
        run_mount_smoke(&endpoint, &root)
    } else if let Some(pos) = args.iter().position(|a| a == "--recover") {
        let good = args
            .get(pos + 1)
            .filter(|a| !a.starts_with("--"))
            .cloned()
            .unwrap_or_else(|| "/sdcard".to_string());
        run_recover_from_error(&endpoint, &root, &good)
    } else if let Some(pos) = args.iter().position(|a| a == "--switch") {
        let target = args
            .get(pos + 1)
            .filter(|a| !a.starts_with("--"))
            .cloned()
            .unwrap_or_else(|| "/data".to_string());
        run_root_switch(&endpoint, &root, &target)
    } else {
        run_adb_tests(&endpoint, &root)
    };
    std::process::exit(code);
}

fn run_adb_tests(endpoint: &str, root: &str) -> i32 {
    paths::ensure_created();
    let log = make_log(false);
    let adb_path = paths::find_adb(None);
    println!(
        "adb: {}",
        adb_path.clone().unwrap_or_else(|| "<未找到>".to_string())
    );
    let server = Arc::new(AdbServerClient::new(log.clone(), adb_path));
    let mut c = Checker::new();

    let result = (|| -> Result<(), String> {
        let running = server.ensure_server();
        c.check("adb server 可用", running, Some(server.endpoint()));

        let devices = server.list_devices().map_err(|e| e.message)?;
        let summary: Vec<String> = devices
            .iter()
            .map(|d| format!("{}={:?}", d.serial, d.state))
            .collect();
        c.check("设备列表非空", !devices.is_empty(), Some(summary.join(", ")));

        let connect = server.connect(endpoint);
        c.check(
            &format!("connect {endpoint}"),
            connect.success,
            Some(connect.message.clone()),
        );

        let devices = server.list_devices().map_err(|e| e.message)?;
        let info = devices
            .into_iter()
            .find(|d| d.serial == endpoint)
            .ok_or_else(|| format!("设备列表中没有 {endpoint}"))?;
        c.check("设备在线", info.is_online(), Some(info.display_name()));

        let device = Arc::new(AdbDeviceConnection::new(server.clone(), info, log.clone()));
        device.load_features();
        c.check(
            "读到 features",
            true,
            Some(format!("sync_v2={}", device.supports_sync_v2())),
        );

        let mapper = DevicePathMapper::new(root);
        let fs = AdbFileSystem::new(device.clone(), mapper, log.clone());

        let root_entry = fs.stat(root, false).map_err(|e| e.message)?;
        c.check(
            "stat 根目录",
            matches!(&root_entry, Some(e) if e.is_directory),
            root_entry.as_ref().map(|e| format!("mode={:o}", e.mode)),
        );

        let entries = fs.list(root, false).map_err(|e| e.message)?;
        let names: Vec<String> = entries.iter().take(5).map(|e| e.name.clone()).collect();
        c.check(
            "列目录",
            !entries.is_empty(),
            Some(format!("{} 项, 前几项: {}", entries.len(), names.join(", "))),
        );

        let space = fs.get_disk_space(false).map_err(|e| e.message)?;
        c.check(
            "磁盘空间",
            space.total_bytes > 0,
            Some(format!(
                "free={}MB total={}MB",
                space.free_bytes / 1024 / 1024,
                space.total_bytes / 1024 / 1024
            )),
        );

        // ---- 写入 / 读回 / 校验 ----
        let remote_dir = format!("{}/ADBDriveTest", root.trim_end_matches('/'));
        fs.create_directory(&remote_dir).map_err(|e| e.message)?;
        let created = fs.stat(&remote_dir, false).map_err(|e| e.message)?;
        c.check(
            "创建目录",
            matches!(&created, Some(e) if e.is_directory),
            None,
        );

        let payload: Vec<u8> = {
            let mut data = vec![0u8; 3 * 1024 * 1024 + 12345];
            let mut state = 0x9E37_79B9_7F4A_7C15u64;
            for chunk in data.chunks_mut(8) {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                let bytes = state.to_le_bytes();
                chunk.copy_from_slice(&bytes[..chunk.len()]);
            }
            data
        };
        let remote_file = format!("{remote_dir}/upload.bin");

        let started = Instant::now();
        {
            let mut source = std::io::Cursor::new(&payload);
            fs.push(&remote_file, &mut source, None)
                .map_err(|e| e.message)?;
        }
        let elapsed = started.elapsed().as_millis().max(1);
        c.check(
            "push 3MB",
            true,
            Some(format!(
                "{elapsed}ms ({:.0} KB/s)",
                payload.len() as f64 / 1024.0 / elapsed as f64 * 1000.0
            )),
        );

        let stat = fs.stat(&remote_file, false).map_err(|e| e.message)?;
        c.check(
            "push 后大小正确",
            stat.as_ref().map(|e| e.size) == Some(payload.len() as i64),
            Some(format!(
                "{:?} vs {}",
                stat.as_ref().map(|e| e.size),
                payload.len()
            )),
        );

        let started = Instant::now();
        let mut stream = fs
            .open_read(&remote_file, payload.len() as i64)
            .map_err(|e| e.message)?;
        let mut read_back = Vec::new();
        let mut buffer = vec![0u8; 128 * 1024];
        let mut total_read = 0usize;
        loop {
            let n = stream.read(&mut buffer).map_err(|e| e.to_string())?;
            if n == 0 {
                break;
            }
            read_back.extend_from_slice(&buffer[..n]);
            total_read += n;
        }
        let elapsed = started.elapsed().as_millis().max(1);
        let identical = total_read == payload.len() && read_back == payload;
        c.check(
            "流式读取内容一致",
            identical,
            Some(format!("{total_read} bytes, {elapsed}ms")),
        );
        c.check(
            "读带宽",
            true,
            Some(format!(
                "{:.0} KB/s",
                total_read as f64 / 1024.0 / elapsed as f64 * 1000.0
            )),
        );

        // ---- 重命名 ----
        let renamed = format!("{remote_dir}/renamed.bin");
        fs.move_entry(&remote_file, &renamed, true)
            .map_err(|e| e.message)?;
        let moved = fs.stat(&renamed, false).map_err(|e| e.message)?;
        c.check(
            "重命名",
            moved.as_ref().map(|e| e.size) == Some(payload.len() as i64),
            None,
        );

        // ---- 修改时间 ----
        let target_secs = chrono::Utc::now().timestamp() - 3 * 3600;
        fs.set_last_write_time(&renamed, target_secs)
            .map_err(|e| e.message)?;
        let updated = fs.stat(&renamed, true).map_err(|e| e.message)?;
        let ok_time = updated
            .as_ref()
            .map(|e| (e.modified - target_secs).abs() <= 2)
            .unwrap_or(false);
        c.check(
            "设置修改时间",
            ok_time,
            Some(format!(
                "{:?} vs {target_secs}",
                updated.as_ref().map(|e| e.modified)
            )),
        );

        // ---- 权限拒绝 / 不存在 ----
        let uid = device
            .shell("id -u")
            .map(|r| r.stdout.trim().to_string())
            .unwrap_or_default();
        if uid == "0" {
            println!("SKIP  无权限目录报错（设备已是 root，无法构造该场景）");
        } else {
            match fs.list("/data/system", false) {
                Ok(_) => c.check("无权限目录应报错", false, Some("居然成功了".to_string())),
                Err(ex) => c.check(
                    "无权限目录报错",
                    ex.kind == AdbErrorKind::PermissionDenied,
                    Some(format!("{:?}: {}", ex.kind, ex.message)),
                ),
            }
        }

        let missing = fs
            .stat(&format!("{}/不存在的东西", root.trim_end_matches('/')), false)
            .map_err(|e| e.message)?;
        c.check("不存在的路径返回 null", missing.is_none(), None);

        // ---- 清理 ----
        fs.delete_file(&renamed).map_err(|e| e.message)?;
        fs.delete_directory(&remote_dir).map_err(|e| e.message)?;
        let gone = fs.stat(&remote_dir, true).map_err(|e| e.message)?;
        c.check("清理", gone.is_none(), None);

        Ok(())
    })();

    if let Err(message) = result {
        println!("EXCEPTION: {message}");
        c.failures += 1;
    }
    finish(&c, "")
}

fn make_session(endpoint: &str, root: &str) -> (Arc<DeviceSession>, Arc<AppLog>) {
    make_session_with_auto_mount(endpoint, root, false)
}

fn make_session_with_auto_mount(
    endpoint: &str,
    root: &str,
    auto_mount: bool,
) -> (Arc<DeviceSession>, Arc<AppLog>) {
    paths::ensure_created();
    let log = make_log(true);
    let server = Arc::new(AdbServerClient::new(log.clone(), paths::find_adb(None)));
    let config = DeviceConfig {
        endpoint: endpoint.to_string(),
        root_path: root.to_string(),
        auto_mount,
        ..DeviceConfig::default()
    };
    let session = DeviceSession::new(server, config, log.clone(), || {});
    (session, log)
}

fn run_mount_smoke(endpoint: &str, root: &str) -> i32 {
    let (session, _log) = make_session(endpoint, root);
    let mut c = Checker::new();

    session.connect();
    c.check(
        "连接设备",
        session.state() == SessionState::Connected,
        Some(session.status_text()),
    );

    if let Err(message) = session.mount() {
        c.check("挂载盘符", false, Some(message));
        return finish(&c, "挂载冒烟");
    }
    let letter = session.mount_letter().unwrap_or('\0');
    c.check(
        "挂载盘符",
        session.state() == SessionState::Mounted && letter != '\0',
        Some(format!("{letter}:")),
    );

    let drive_root = format!("{letter}:\\");
    c.check(
        "盘符可见",
        Path::new(&drive_root).is_dir(),
        Some(drive_root.clone()),
    );

    let entries = std::fs::read_dir(&drive_root)
        .map(|it| it.count())
        .unwrap_or(0);
    c.check("能枚举根目录", entries > 0, Some(format!("{entries} 项")));

    let (rw_ok, rw_detail) = run_child(&format!("{letter}:"));
    c.check("子进程读写删", rw_ok, Some(rw_detail));

    session.unmount(None);
    c.check(
        "卸载后状态",
        session.state() == SessionState::Connected,
        Some(session.status_text()),
    );
    c.check(
        "卸载后盘符消失",
        !Path::new(&drive_root).is_dir(),
        Some(drive_root.clone()),
    );

    if let Err(message) = session.mount() {
        c.check("重新挂载", false, Some(message));
        return finish(&c, "挂载冒烟");
    }
    let letter2 = session.mount_letter().unwrap_or('\0');
    c.check(
        "重新挂载",
        session.state() == SessionState::Mounted,
        Some(format!("{letter2}:")),
    );
    let entries2 = std::fs::read_dir(format!("{letter2}:\\"))
        .map(|it| it.count())
        .unwrap_or(0);
    c.check("重新挂载后可读", entries2 > 0, None);

    session.unmount(None);
    finish(&c, "挂载冒烟")
}

fn run_root_switch(endpoint: &str, root: &str, new_root: &str) -> i32 {
    let (session, _log) = make_session(endpoint, root);
    let mut c = Checker::new();

    session.connect();
    c.check(
        "连接设备",
        session.state() == SessionState::Connected,
        Some(session.status_text()),
    );
    println!(
        "  设备身份: {} (IsRoot={})",
        session.identity_text(),
        session.is_root()
    );

    if let Err(message) = session.mount() {
        c.check("挂载初始根", false, Some(message));
        return finish(&c, "根路径切换");
    }
    let letter = session.mount_letter().unwrap_or('\0');
    c.check(
        "挂载初始根",
        session.state() == SessionState::Mounted,
        Some(format!("{letter}: -> {root}")),
    );

    let before: Vec<String> = list_names(&format!("{letter}:\\"));
    c.check(
        &format!("枚举 {root}"),
        !before.is_empty(),
        Some(format!("{} 项", before.len())),
    );

    let (ok, message) = session.change_root_path(new_root);
    c.check(&format!("切换到 {new_root}"), ok, Some(message));
    if !ok {
        session.unmount(None);
        return finish(&c, "根路径切换");
    }

    c.check(
        "切换后仍是挂载态",
        session.state() == SessionState::Mounted,
        Some(session.status_text()),
    );
    c.check(
        "切换后盘符没变",
        session.mount_letter() == Some(letter),
        Some(format!("{:?}:", session.mount_letter())),
    );
    c.check(
        "切换后盘符可访问",
        Path::new(&format!("{letter}:\\")).is_dir(),
        None,
    );

    let after = list_names(&format!("{letter}:\\"));
    c.check(
        &format!("枚举 {new_root}"),
        !after.is_empty(),
        Some(format!("{} 项", after.len())),
    );
    c.check(
        "内容确实换成了新根",
        before != after,
        Some(format!("{} 项 -> {} 项", before.len(), after.len())),
    );

    let (back_ok, back_message) = session.change_root_path(root);
    c.check(&format!("切回 {root}"), back_ok, Some(back_message));
    c.check(
        "切回后盘符仍在",
        session.state() == SessionState::Mounted && Path::new(&format!("{letter}:\\")).is_dir(),
        Some(session.status_text()),
    );

    session.unmount(None);
    finish(&c, "根路径切换")
}

fn list_names(path: &str) -> Vec<String> {
    std::fs::read_dir(path)
        .map(|iter| {
            iter.filter_map(|e| e.ok())
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default()
}

fn run_child(drive: &str) -> (bool, String) {
    let Ok(exe) = std::env::current_exe() else {
        return (false, "拿不到自身路径".to_string());
    };
    let output = Command::new(exe).arg("--rw").arg(drive).output();
    match output {
        Ok(out) => {
            let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
            let detail = if text.is_empty() {
                format!("exit={:?}", out.status.code())
            } else {
                text
            };
            (out.status.success(), detail)
        }
        Err(ex) => (false, ex.to_string()),
    }
}

fn run_read_write_child(drive: String) -> i32 {
    let stamp = chrono::Local::now().format("%H%M%S%.3f");
    let probe = Path::new(&drive).join(format!("adbdrive-rw-{stamp}.txt"));
    let result = (|| -> Result<bool, std::io::Error> {
        let mut file = std::fs::File::create(&probe)?;
        file.write_all(b"mount-smoke")?;
        drop(file);
        let mut content = String::new();
        std::fs::File::open(&probe)?.read_to_string(&mut content)?;
        let written = probe.exists() && content == "mount-smoke";
        std::fs::remove_file(&probe)?;
        let deleted = !probe.exists();
        println!("ok={written} deleted={deleted} path={}", probe.display());
        Ok(written && deleted)
    })();
    match result {
        Ok(true) => 0,
        Ok(false) => 1,
        Err(ex) => {
            println!("异常: {ex}");
            2
        }
    }
}

fn finish(c: &Checker, title: &str) -> i32 {
    println!();
    println!(
        "{}",
        if c.failures == 0 {
            format!("{title}全部通过")
        } else {
            format!("{} 项失败", c.failures)
        }
    );
    if c.failures == 0 {
        0
    } else {
        1
    }
}

#[allow(dead_code)]
fn _use_adb_error(_e: AdbError) {}

/// 直接通过 sync 通道列一个设备目录，打印结果或错误分类（排查「空文件夹 / 拒绝访问」用）。
fn run_list(endpoint: &str, target: &str) -> i32 {
    paths::ensure_created();
    let log = make_log(false);
    let server = Arc::new(AdbServerClient::new(log.clone(), paths::find_adb(None)));
    let devices = match server.list_devices() {
        Ok(devices) => devices,
        Err(ex) => {
            println!("读取设备列表失败: {}", ex.message);
            return 1;
        }
    };
    let Some(info) = devices.into_iter().find(|d| d.serial == endpoint) else {
        println!("设备列表中没有 {endpoint}");
        return 1;
    };
    let device = Arc::new(AdbDeviceConnection::new(server.clone(), info, log.clone()));
    device.load_features();
    let fs = AdbFileSystem::new(device, DevicePathMapper::new("/"), log);
    match fs.list(target, true) {
        Ok(entries) => {
            let names: Vec<String> = entries
                .iter()
                .take(64)
                .map(|e| {
                    if e.is_directory {
                        format!("{}/", e.name)
                    } else {
                        e.name.clone()
                    }
                })
                .collect();
            println!("OK  {} 项: {names:?}", entries.len());
            0
        }
        Err(ex) => {
            println!("ERR {:?}: {}", ex.kind, ex.message);
            1
        }
    }
}

/// 用不可访问的根（例如非 root 设备上的 /data）连接失败后，换成可访问的根应自动重连并恢复，
/// 不需要用户再手动点一次「连接」。
fn run_recover_from_error(endpoint: &str, bad_root: &str, good_root: &str) -> i32 {
    let (session, _log) = make_session(endpoint, bad_root);
    let mut c = Checker::new();

    session.connect();
    c.check(
        &format!("用不可访问的根 {bad_root} 连接失败"),
        session.state() == SessionState::Error,
        Some(session.status_text()),
    );

    let (ok, message) = session.change_root_path(good_root);
    c.check(
        &format!("换成 {good_root} 自动重连"),
        ok && session.state() == SessionState::Connected,
        Some(format!("{message} | {}", session.status_text())),
    );
    c.check(
        "根路径已更新为新值",
        session.mount_root() == good_root,
        Some(session.mount_root()),
    );

    match session.mount() {
        Ok(()) => {
            let letter = session.mount_letter().unwrap_or('\0');
            let entries = list_names(&format!("{letter}:\\"));
            c.check(
                "重连后可直接挂载并枚举",
                session.state() == SessionState::Mounted && !entries.is_empty(),
                Some(format!("{letter}: {} 项", entries.len())),
            );
            session.unmount(None);
        }
        Err(message) => c.check("重连后可挂载", false, Some(message)),
    }

    // 开了自动挂载的设备：错误态换成可访问的根后应直接重连并挂回盘符。
    {
        let (auto_session, _log3) = make_session_with_auto_mount(endpoint, bad_root, true);
        auto_session.connect();
        let was_error = auto_session.state() == SessionState::Error;
        let (auto_ok, auto_msg) = auto_session.change_root_path(good_root);
        let letter = auto_session.mount_letter().unwrap_or('\0');
        c.check(
            "自动挂载设备换根后直接挂回",
            was_error && auto_ok && auto_session.state() == SessionState::Mounted,
            Some(format!("{auto_msg} | {}:", letter)),
        );
        auto_session.unmount(None);
    }

    // 错误态下换回同一个坏根应仍失败，且不会卡死/误报成功。
    let (bad_session, _log2) = make_session(endpoint, bad_root);
    bad_session.connect();
    let (same_ok, same_msg) = bad_session.change_root_path(bad_root);
    c.check(
        "错误态下重试同一坏根仍报错",
        !same_ok && bad_session.state() == SessionState::Error,
        Some(same_msg),
    );

    finish(&c, "错误态换根自动重连")
}
