//! Win32 辅助：单实例、开机自启、系统托盘、资源管理器 / 浏览器打开。

use std::ffi::c_void;
use std::sync::atomic::{AtomicIsize, Ordering};
use std::sync::{Mutex, OnceLock};

use windows_sys::Win32::Foundation::{GetLastError, HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Registry::{
    RegCloseKey, RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW, HKEY,
    HKEY_CURRENT_USER, KEY_READ, KEY_SET_VALUE, REG_SZ,
};
use windows_sys::Win32::System::Threading::{CreateEventW, CreateMutexW, SetEvent, WaitForSingleObject};
use windows_sys::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED};
use windows_sys::Win32::UI::Shell::{
    ShellExecuteExW, Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE,
    NOTIFYICONDATAW, SEE_MASK_FLAG_NO_UI, SHELLEXECUTEINFOW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreateIconFromResourceEx, CreatePopupMenu, CreateWindowExW, DefWindowProcW,
    DestroyMenu, DispatchMessageW, GetCursorPos, GetMessageW, PostMessageW, RegisterClassW,
    RegisterWindowMessageW, SetForegroundWindow, TrackPopupMenu, TranslateMessage,
    HICON, MF_SEPARATOR, MF_STRING, MSG, SW_SHOWNORMAL, TPM_RETURNCMD, TPM_RIGHTBUTTON, WM_APP,
    WM_CLOSE, WM_LBUTTONUP, WM_NULL, WM_RBUTTONUP, WNDCLASSW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::PostQuitMessage;

use adbdrive_core::i18n;

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

// ===== 单实例 + 跨进程唤醒 =====

const MUTEX_NAME: &str = "Local\\ADBDrive.SingleInstance";
const EVENT_NAME: &str = "Local\\ADBDrive.ShowWindow";

struct SendHandle(isize);
unsafe impl Send for SendHandle {}
unsafe impl Sync for SendHandle {}

static SHOW_EVENT: OnceLock<SendHandle> = OnceLock::new();
static INSTANCE_MUTEX: AtomicIsize = AtomicIsize::new(0);

/// 返回 true 表示本进程是第一个实例，可以正常启动界面。
pub fn single_instance_acquire() -> bool {
    // 先建事件再抢 Mutex：保证输掉 Mutex 的那个实例一定能 Set 到同一个事件。
    let event_name = wide(EVENT_NAME);
    let event = unsafe { CreateEventW(std::ptr::null(), 0, 0, event_name.as_ptr()) };
    if !event.is_null() {
        let _ = SHOW_EVENT.set(SendHandle(event as isize));
    }

    let mutex_name = wide(MUTEX_NAME);
    let mutex = unsafe { CreateMutexW(std::ptr::null(), 1, mutex_name.as_ptr()) };
    if mutex.is_null() {
        return true;
    }
    INSTANCE_MUTEX.store(mutex as isize, Ordering::SeqCst);
    unsafe { GetLastError() != 183 } // ERROR_ALREADY_EXISTS
}

/// 第二个实例调用：唤醒已运行的实例显示窗口。
pub fn single_instance_notify() {
    if let Some(handle) = SHOW_EVENT.get() {
        unsafe {
            SetEvent(handle.0 as *mut c_void);
        }
    }
}

/// 第一个实例调用：后台等待唤醒事件，收到后回调。
pub fn single_instance_listen(on_show: impl Fn() + Send + 'static) {
    let Some(handle) = SHOW_EVENT.get() else {
        return;
    };
    let handle = handle.0 as *mut c_void as usize;
    std::thread::Builder::new()
        .name("ADBDrive.ShowWindowListener".to_string())
        .spawn(move || loop {
            let result = unsafe { WaitForSingleObject(handle as *mut c_void, u32::MAX) };
            if result != 0 {
                return;
            }
            on_show();
        })
        .ok();
}

// ===== 开机自启（HKCU Run）=====

const RUN_KEY: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Run";
const VALUE_NAME: &str = "ADBDrive";

/// 命令行是否带 --startup（自启传入，用于直接进托盘）。
pub fn is_startup_launch(args: &[String]) -> bool {
    args.iter().any(|a| a.eq_ignore_ascii_case("--startup"))
}

pub fn startup_is_enabled() -> bool {
    unsafe {
        let subkey = wide(RUN_KEY);
        let mut key: HKEY = std::ptr::null_mut();
        if RegOpenKeyExW(HKEY_CURRENT_USER, subkey.as_ptr(), 0, KEY_READ, &mut key) != 0 {
            return false;
        }
        let name = wide(VALUE_NAME);
        let mut size: u32 = 0;
        let status = RegQueryValueExW(
            key,
            name.as_ptr(),
            std::ptr::null(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut size,
        );
        RegCloseKey(key);
        status == 0
    }
}

pub fn startup_set_enabled(enabled: bool) -> Result<(), String> {
    unsafe {
        let subkey = wide(RUN_KEY);
        let mut key: HKEY = std::ptr::null_mut();
        if RegOpenKeyExW(HKEY_CURRENT_USER, subkey.as_ptr(), 0, KEY_SET_VALUE, &mut key) != 0 {
            return Err("无法打开启动项注册表键".to_string());
        }

        let name = wide(VALUE_NAME);
        let result = if enabled {
            let Some(exe) = std::env::current_exe().ok() else {
                RegCloseKey(key);
                return Err("无法确定程序路径".to_string());
            };
            let value = format!("\"{}\" --startup", exe.display());
            let data = wide(&value);
            let bytes = data.len() * std::mem::size_of::<u16>();
            let status = RegSetValueExW(
                key,
                name.as_ptr(),
                0,
                REG_SZ,
                data.as_ptr() as *const u8,
                bytes as u32,
            );
            if status == 0 {
                Ok(())
            } else {
                Err(format!("写入启动项失败（错误码 {status}）"))
            }
        } else {
            let status = RegDeleteValueW(key, name.as_ptr());
            if status == 0 || status == 2 {
                Ok(())
            } else {
                Err(format!("删除启动项失败（错误码 {status}）"))
            }
        };
        RegCloseKey(key);
        result
    }
}

// ===== 打开目录 / 链接 =====

/// 用 ShellExecuteEx 打开目录（等价于原版 C# 的 `Process.Start(UseShellExecute = true)`）。
///
/// 不能直接 `CreateProcess("explorer.exe", path)`：那样会绕过 shell 的
/// ShellExecute 流程，QTTabBar 的 ShellExecuteHooks 捕获不到新窗口，
/// 结果每次都是弹出一个独立的资源管理器窗口。走 ShellExecuteEx 后，
/// QTTabBar「捕获新窗口 / 捕获 ShellExecuteHooks」才能把目录收进标签页。
pub fn open_folder(path: &str) {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return;
    }
    // 裸盘符（"Z:"）在 ShellExecuteEx 里容易被当成 URL 协议，补上反斜杠变成 "Z:////"。
    let mut target = trimmed.to_string();
    let bytes = target.as_bytes();
    if bytes.len() == 2 && bytes[1] == b':' && bytes[0].is_ascii_alphabetic() {
        target.push('\\');
    }

    // 独立 STA 线程执行，避免阻塞界面线程；ShellExecuteHooks 按进程加载，线程无影响。
    let _ = std::thread::Builder::new()
        .name("ADBDrive.OpenFolder".to_string())
        .spawn(move || unsafe {
            let init = CoInitializeEx(std::ptr::null(), COINIT_APARTMENTTHREADED as u32);
            let verb = wide("open");
            let file = wide(&target);
            let mut info: SHELLEXECUTEINFOW = std::mem::zeroed();
            info.cbSize = std::mem::size_of::<SHELLEXECUTEINFOW>() as u32;
            info.fMask = SEE_MASK_FLAG_NO_UI;
            info.lpVerb = verb.as_ptr();
            info.lpFile = file.as_ptr();
            info.nShow = SW_SHOWNORMAL;
            ShellExecuteExW(&mut info);
            if init >= 0 {
                CoUninitialize();
            }
        });
}

pub fn open_url(url: &str) {
    let _ = std::process::Command::new("rundll32.exe")
        .args(["url.dll,FileProtocolHandler", url])
        .spawn();
}

// ===== 系统托盘 =====

const TRAY_CALLBACK: u32 = WM_APP + 1;
const CMD_SHOW: u32 = 1;
const CMD_EXIT: u32 = 2;
const IDI_ICON_ID: u32 = 1;

struct TrayCallbacks {
    on_show: Box<dyn Fn() + Send + Sync>,
    on_exit: Box<dyn Fn() + Send + Sync>,
}

static TRAY_CALLBACKS: OnceLock<TrayCallbacks> = OnceLock::new();
static TRAY_HWND: AtomicIsize = AtomicIsize::new(0);
static TRAY_HICON: AtomicIsize = AtomicIsize::new(0);
static TASKBAR_CREATED: OnceLock<u32> = OnceLock::new();
static TRAY_MUTEX: Mutex<()> = Mutex::new(());

/// 从 .ico 字节创建 HICON（挑一个 32~64px 的条目，避免 256px PNG 条目兼容性问题）。
fn create_icon_from_ico(bytes: &[u8]) -> HICON {
    if bytes.len() < 6 {
        return std::ptr::null_mut();
    }
    let count = u16::from_le_bytes([bytes[4], bytes[5]]) as usize;
    let mut best: Option<(u32, usize, usize, u8)> = None; // (score, offset, size, dim)
    for i in 0..count {
        let base = 6 + i * 16;
        if base + 16 > bytes.len() {
            break;
        }
        let w = bytes[base] as u32;
        let h = bytes[base + 1] as u32;
        let dim = if w == 0 { 256 } else { w };
        let size = u32::from_le_bytes([bytes[base + 8], bytes[base + 9], bytes[base + 10], bytes[base + 11]]) as usize;
        let offset = u32::from_le_bytes([bytes[base + 12], bytes[base + 13], bytes[base + 14], bytes[base + 15]]) as usize;
        if offset.checked_add(size).map(|end| end > bytes.len()).unwrap_or(true) {
            continue;
        }
        // 32/48 最适合托盘；256 是 PNG 压缩条目，留给窗口图标用。
        let score = if dim <= 64 { 100 + dim } else { 1000 - dim.min(999) };
        if best.map(|(s, _, _, _)| score > s).unwrap_or(true) {
            best = Some((score, offset, size, if h == 0 { 0 } else { (dim.min(64)) as u8 }));
        }
    }
    let Some((_, offset, size, _)) = best else {
        return std::ptr::null_mut();
    };
    unsafe {
        CreateIconFromResourceEx(
            bytes.as_ptr().add(offset),
            size as u32,
            1,
            0x0003_0000,
            0,
            0,
            0,
        )
    }
}

fn fill_tray_data(hwnd: HWND, icon: HICON) -> NOTIFYICONDATAW {
    let mut data: NOTIFYICONDATAW = unsafe { std::mem::zeroed() };
    data.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
    data.hWnd = hwnd;
    data.uID = IDI_ICON_ID;
    data.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
    data.uCallbackMessage = TRAY_CALLBACK;
    data.hIcon = icon;
    let tip = wide(&i18n::t("app.title"));
    let n = tip.len().min(127);
    data.szTip[..n].copy_from_slice(&tip[..n]);
    data
}

fn show_tray_menu(hwnd: HWND) {
    unsafe {
        let menu = CreatePopupMenu();
        if menu.is_null() {
            return;
        }
        let show = wide(&i18n::t("tray.show"));
        let exit = wide(&i18n::t("tray.exit"));
        AppendMenuW(menu, MF_STRING, CMD_SHOW as usize, show.as_ptr());
        AppendMenuW(menu, MF_SEPARATOR, 0, std::ptr::null());
        AppendMenuW(menu, MF_STRING, CMD_EXIT as usize, exit.as_ptr());

        let mut point = POINT { x: 0, y: 0 };
        GetCursorPos(&mut point);
        // 经典托盘菜单要求：先把窗口设为前台，菜单关闭后再发一个空消息。
        SetForegroundWindow(hwnd);
        let command = TrackPopupMenu(
            menu,
            TPM_RIGHTBUTTON | TPM_RETURNCMD,
            point.x,
            point.y,
            0,
            hwnd,
            std::ptr::null(),
        );
        DestroyMenu(menu);
        PostMessageW(hwnd, WM_NULL, 0, 0);

        match command as u32 {
            CMD_SHOW => {
                if let Some(cb) = TRAY_CALLBACKS.get() {
                    (cb.on_show)();
                }
            }
            CMD_EXIT => {
                if let Some(cb) = TRAY_CALLBACKS.get() {
                    (cb.on_exit)();
                }
            }
            _ => {}
        }
    }
}

unsafe extern "system" fn tray_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        TRAY_CALLBACK => {
            let event = lparam as u32 & 0xFFFF;
            if event == WM_LBUTTONUP {
                if let Some(cb) = TRAY_CALLBACKS.get() {
                    (cb.on_show)();
                }
            } else if event == WM_RBUTTONUP {
                show_tray_menu(hwnd);
            }
            0
        }
        WM_CLOSE => {
            let icon = TRAY_HICON.load(Ordering::SeqCst) as HICON;
            if !hwnd.is_null() {
                let data = fill_tray_data(hwnd, icon);
                unsafe {
                    Shell_NotifyIconW(NIM_DELETE, &data);
                }
            }
            unsafe {
                PostQuitMessage(0);
            }
            0
        }
        _ => {
            let taskbar = *TASKBAR_CREATED.get().unwrap_or(&0);
            if taskbar != 0 && msg == taskbar {
                // 资源管理器重启后重新添加托盘图标。
                let icon = TRAY_HICON.load(Ordering::SeqCst) as HICON;
                let data = fill_tray_data(hwnd, icon);
                unsafe {
                    Shell_NotifyIconW(NIM_ADD, &data);
                }
                return 0;
            }
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
    }
}

/// 启动托盘图标线程。图标使用内嵌的 app.ico。
pub fn start_tray(
    icon_bytes: &'static [u8],
    on_show: impl Fn() + Send + Sync + 'static,
    on_exit: impl Fn() + Send + Sync + 'static,
) {
    let _ = TRAY_CALLBACKS.set(TrayCallbacks {
        on_show: Box::new(on_show),
        on_exit: Box::new(on_exit),
    });

    std::thread::Builder::new()
        .name("ADBDrive.Tray".to_string())
        .spawn(move || unsafe {
            let _guard = TRAY_MUTEX.lock();
            let hinstance = GetModuleHandleW(std::ptr::null());
            let class_name = wide("ADBDriveTrayWindow");
            let wc = WNDCLASSW {
                style: 0,
                lpfnWndProc: Some(tray_wnd_proc),
                cbClsExtra: 0,
                cbWndExtra: 0,
                hInstance: hinstance,
                hIcon: std::ptr::null_mut(),
                hCursor: std::ptr::null_mut(),
                hbrBackground: std::ptr::null_mut(),
                lpszMenuName: std::ptr::null(),
                lpszClassName: class_name.as_ptr(),
            };
            RegisterClassW(&wc);

            let title = wide("ADBDrive Tray");
            let hwnd = CreateWindowExW(
                0,
                class_name.as_ptr(),
                title.as_ptr(),
                0,
                0,
                0,
                0,
                0,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                hinstance,
                std::ptr::null(),
            );
            if hwnd.is_null() {
                return;
            }
            TRAY_HWND.store(hwnd as isize, Ordering::SeqCst);

            let taskbar = wide("TaskbarCreated");
            let _ = TASKBAR_CREATED.set(RegisterWindowMessageW(taskbar.as_ptr()));

            let icon = create_icon_from_ico(icon_bytes);
            TRAY_HICON.store(icon as isize, Ordering::SeqCst);
            let data = fill_tray_data(hwnd, icon);
            Shell_NotifyIconW(NIM_ADD, &data);

            let mut msg: MSG = std::mem::zeroed();
            while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        })
        .ok();
}

/// 请求托盘线程退出（删除图标并结束消息循环）。
pub fn stop_tray() {
    let hwnd = TRAY_HWND.load(Ordering::SeqCst);
    if hwnd != 0 {
        unsafe {
            PostMessageW(hwnd as HWND, WM_CLOSE, 0, 0);
        }
    }
}
