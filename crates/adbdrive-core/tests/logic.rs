use adbdrive_core::adb::wire;
use adbdrive_core::adb::server::parse_devices;
use adbdrive_core::adb::{AdbError, AdbErrorKind, DevicePathMapper, WildcardMatcher};
use adbdrive_core::config::{AppConfig, CloseAction, ConfigStore, DeviceConfig};
use adbdrive_core::fs::AdbFileSystem;
use adbdrive_core::session::{root_allowed_for_non_root, DeviceSession};

#[test]
fn path_mapper_translates_between_windows_and_device() {
    let mapper = DevicePathMapper::new("/sdcard/");
    assert_eq!(mapper.root(), "/sdcard");
    assert_eq!(mapper.to_device_path("\\").unwrap(), "/sdcard");
    assert_eq!(mapper.to_device_path("DCIM\\Camera").unwrap(), "/sdcard/DCIM/Camera");
    assert_eq!(mapper.to_device_path("\\DCIM\\Camera").unwrap(), "/sdcard/DCIM/Camera");
    assert_eq!(mapper.to_windows_path("/sdcard/DCIM/Camera"), "\\DCIM\\Camera");
    assert!(mapper.is_root_path("\\"));
    assert!(mapper.is_root_path(""));

    let root = DevicePathMapper::new("/");
    assert_eq!(root.to_device_path("system").unwrap(), "/system");
    assert_eq!(root.to_device_path("").unwrap(), "/");
}

#[test]
fn path_mapper_rejects_parent_segments() {
    assert!(DevicePathMapper::new("/sdcard").to_device_path("..\\etc").is_err());
    assert!(DevicePathMapper::new("/sdcard").to_device_path("a/../b").is_err());
    assert_eq!(DevicePathMapper::new("/sdcard").to_device_path("a/./b").unwrap(), "/sdcard/a/b");
}

#[test]
fn shell_quote_escapes_single_quotes() {
    assert_eq!(adbdrive_core::adb::quote("plain"), "'plain'");
    assert_eq!(adbdrive_core::adb::quote("a'b"), "'a'\\''b'");
    assert_eq!(adbdrive_core::adb::quote(""), "''");
}

#[test]
fn wildcard_matching_is_case_insensitive() {
    assert!(WildcardMatcher::is_match("*", "anything"));
    assert!(WildcardMatcher::is_match("*.*", "noext"));
    assert!(WildcardMatcher::is_match("*.JPG", "photo.jpg"));
    assert!(WildcardMatcher::is_match("IMG_??.png", "img_01.PNG"));
    assert!(!WildcardMatcher::is_match("*.png", "photo.jpg"));
    assert!(WildcardMatcher::is_match("a*b*c", "aXXbYYc"));
    assert!(!WildcardMatcher::is_match("abc", "abcd"));
}

#[test]
fn device_message_classification_matches_original_rules() {
    let classify = AdbError::classify_device_message;
    assert_eq!(classify("read-only file system"), AdbErrorKind::ReadOnly);
    assert_eq!(classify("Permission denied"), AdbErrorKind::PermissionDenied);
    assert_eq!(classify("device offline"), AdbErrorKind::Offline);
    assert_eq!(classify("error: device not found"), AdbErrorKind::Offline);
    assert_eq!(classify("no such file or directory"), AdbErrorKind::PathNotFound);
    assert_eq!(classify("Not a directory"), AdbErrorKind::NotADirectory);
    assert_eq!(classify("Directory not empty"), AdbErrorKind::DirectoryNotEmpty);
    assert_eq!(classify("File exists"), AdbErrorKind::AlreadyExists);
    assert_eq!(classify("No space left on device"), AdbErrorKind::DiskFull);
    assert_eq!(classify("something odd"), AdbErrorKind::Unknown);
}

#[test]
fn parse_devices_handles_devices_l_output() {
    let text = "List of devices attached\n\
                0f4cba17               device product:Hapburn model:GM1911 device:Hapburn transport_id:1\n\
                127.0.0.1:5555         device product:Hapburn model:HBN_AL00 device:Hapburn transport_id:2\n\
                emulator-5554          offline transport_id:3\n\
                abcdef                 unauthorized usb:1-1 transport_id:4\n";
    let devices = parse_devices(text);
    assert_eq!(devices.len(), 4);
    assert_eq!(devices[0].serial, "0f4cba17");
    assert_eq!(devices[0].model.as_deref(), Some("GM1911"));
    assert_eq!(devices[0].transport_id, Some(1));
    assert!(devices[0].is_online());
    assert!(devices[1].is_tcp_endpoint());
    assert_eq!(devices[1].display_name(), "HBN_AL00 (127.0.0.1:5555)");
    assert!(!devices[2].is_online());
    assert_eq!(devices[3].state, adbdrive_core::adb::AdbDeviceState::Unauthorized);
}

#[test]
fn wire_hex_length_roundtrip() {
    let request = wire::build_request("host:devices-l").unwrap();
    assert_eq!(&request[..4], b"000e");
    assert_eq!(&request[4..], b"host:devices-l");
    assert_eq!(wire::parse_hex_length(b"000e"), 14);
    assert_eq!(wire::parse_hex_length(b"000f"), 15);
    assert_eq!(wire::parse_hex_length(b"0010"), 16);
    assert_eq!(wire::parse_hex_length(b"zzzz"), 0);
}

#[test]
fn disk_space_parsing() {
    let output = "Filesystem     1K-blocks     Used Available Use% Mounted on\n\
                  /dev/block/dm-5  131002000 30452000  99680000  24% /storage/emulated/0\n";
    let space = AdbFileSystem::parse_disk_space(output);
    assert_eq!(space.total_bytes, 131002000 * 1024);
    assert_eq!(space.free_bytes, 99680000 * 1024);
    assert_eq!(AdbFileSystem::parse_disk_space("garbage").total_bytes, 0);
}

#[test]
fn config_reads_existing_camel_case_file_and_fills_defaults() {
    let json = r#"{
      "version": 1,
      "startMinimized": false,
      "minimizeToTray": false,
      "language": "system",
      "cacheSeconds": 3,
      "devices": [
        { "endpoint": "0f4cba17", "rootPath": "/", "driveLetter": "Y", "autoConnect": true, "autoMount": true, "useCache": true }
      ]
    }"#;
    let dir = std::env::temp_dir().join(format!("adbdrive-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("config.json");
    std::fs::write(&path, json).unwrap();

    let config = ConfigStore::load(&path);
    assert_eq!(config.devices.len(), 1);
    assert_eq!(config.devices[0].endpoint, "0f4cba17");
    assert_eq!(config.devices[0].root_path, "/");
    assert_eq!(config.devices[0].drive_letter.as_deref(), Some("Y"));
    assert!(config.devices[0].display_name.is_none());

    // 保存再读回应保持一致
    let saved = AppConfig {
        adb_path: Some("C:\\adb.exe".to_string()),
        devices: vec![DeviceConfig {
            endpoint: "127.0.0.1:5555".to_string(),
            display_name: Some("测试机".to_string()),
            root_path: "/sdcard".to_string(),
            drive_letter: None,
            auto_connect: true,
            auto_mount: false,
            use_cache: true,
        }],
        ..config
    };
    ConfigStore::save(&path, &saved).unwrap();
    let reloaded = ConfigStore::load(&path);
    assert_eq!(reloaded.adb_path.as_deref(), Some("C:\\adb.exe"));
    assert_eq!(reloaded.devices[0].display_name.as_deref(), Some("测试机"));
    assert!(!reloaded.devices[0].auto_mount);
    assert_eq!(reloaded.devices[0].root_path, "/sdcard");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn config_defaults_are_sane() {
    let config = AppConfig::default();
    assert!(config.minimize_to_tray);
    assert!(!config.start_minimized);
    assert_eq!(config.cache_seconds, 3);
    assert!(DeviceConfig::default().use_cache);
    assert_eq!(DeviceConfig::default().root_path, "/sdcard");
}

#[test]
fn root_path_normalization() {
    assert_eq!(DeviceSession::normalize_root_path(None), "/sdcard");
    assert_eq!(DeviceSession::normalize_root_path(Some("  ")), "/sdcard");
    assert_eq!(DeviceSession::normalize_root_path(Some("data\\sub//")), "/data/sub");
    assert_eq!(DeviceSession::normalize_root_path(Some("/")), "/");
    assert_eq!(DeviceSession::normalize_root_path(Some("///")), "/");
}

#[test]
fn chinese_and_english_tables_have_the_same_keys() {
    let zh = adbdrive_core::i18n::zh_keys();
    let en = adbdrive_core::i18n::en_keys();
    let missing_in_en: Vec<_> = zh.iter().filter(|k| !en.contains(*k)).collect();
    let missing_in_zh: Vec<_> = en.iter().filter(|k| !zh.contains(*k)).collect();
    assert!(missing_in_en.is_empty(), "缺少英文词条: {missing_in_en:?}");
    assert!(missing_in_zh.is_empty(), "缺少中文词条: {missing_in_zh:?}");
}

#[test]
fn non_root_mount_roots_are_limited_to_shared_storage() {
    for ok in [
        "/sdcard",
        "/sdcard/DCIM",
        "/storage/emulated/0",
        "/storage/self/primary",
        "/mnt/user/0",
        "/data/local/tmp",
        "/data/local/tmp/x",
    ] {
        assert!(root_allowed_for_non_root(ok), "{ok} 应允许非 root 挂载");
    }
    for denied in ["/", "/data", "/data/system", "/system", "/vendor", "/cache", "/data/media"] {
        assert!(!root_allowed_for_non_root(denied), "{denied} 需要 root，应被拒绝");
    }
}

#[test]
fn close_action_supports_legacy_bool_and_three_way_mode() {
    let mut config = AppConfig::default();
    assert_eq!(config.close_action(), CloseAction::Ask);

    // 旧配置：没有 closeAction 字段时按 minimizeToTray 推导。
    config.close_action = None;
    config.minimize_to_tray = true;
    assert_eq!(config.close_action(), CloseAction::Tray);
    config.minimize_to_tray = false;
    assert_eq!(config.close_action(), CloseAction::Exit);

    // 新三态写回并同步旧字段。
    config.set_close_action(CloseAction::Ask);
    assert_eq!(config.close_action(), CloseAction::Ask);
    assert!(!config.minimize_to_tray);
    assert_eq!(config.close_action.as_deref(), Some("ask"));
    config.set_close_action(CloseAction::Tray);
    assert_eq!(config.close_action(), CloseAction::Tray);
    assert!(config.minimize_to_tray);
    config.set_close_action(CloseAction::Exit);
    assert_eq!(config.close_action(), CloseAction::Exit);
    assert!(!config.minimize_to_tray);
}
