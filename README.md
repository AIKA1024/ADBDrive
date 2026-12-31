# ADBDrive（Rust + CPUI 重构版）

把**远程**（无线 / `adb connect`）或 USB 的 Android 设备挂载成 Windows 盘符的桌面工具。
挂载后资源管理器「此电脑」里会多出一个磁盘，可以像本地磁盘一样浏览、复制、粘贴、重命名、删除。

本仓库已从原 Avalonia 12 / .NET 版本**整体重构为 Rust + CPUI 版本**（原 C# 实现保留在 git 历史中）：

- UI：**CPUI 0.4**（Rust，CPU 软件渲染、立即模式，不依赖 GPU；空闲约 28 MB 内存）
- 文件系统：Dokan 2.x（运行时动态加载 `dokan2.dll`，未安装 Dokan 时界面仍可正常启动并提示）
- 通信：直连本机 ADB server 的 socket 协议（`127.0.0.1:5037`），不逐条起 `adb.exe` 进程
- 系统集成：Win32 原生托盘图标 + 菜单、单实例唤醒、开机自启（HKCU Run）、资源管理器定位

## 功能

| 能力 | 说明 |
| --- | --- |
| 远程连接 | 输入 `IP:端口` 发起 `adb connect`（不写端口自动补 `:5555`），支持多设备同时挂载到不同盘符 |
| 设备发现 | 读取 `adb devices -l`，一键挂载或连接已保存设备 |
| 挂载管理 | 自动分配盘符或手动指定，支持卸载 / 重新挂载 |
| 设备列表 | 一行一台设备：状态点 + 名称 + 状态 + 挂载根，右侧盘符徽标与 `⋯` 菜单；点徽标（已挂载时）打开资源管理器 |
| 设备设置 | 点设备行空白处或 `⋯` →「设备设置」展开行内编辑：备注 / 盘符 / 挂载根；备注即时生效，挂载根变了才「卸载 → 换根 → 重挂」，盘符字母不变；备注为空时回退显示机型名 |
| root 感知 | 连接时检测 adbd 身份，root 设备显示 `ROOT` 徽标，可挂载全盘 |
| 文件操作 | 目录枚举、流式读写、删除、重命名/移动、建目录、改时间、属性 |
| 断线降级 | 设备离线时操作**立即**失败（不卡资源管理器），后台按 2s→3s→4.5s…（上限 30s）退避自动重连 |
| 缓存 | 目录 3s / 元数据 4s / 磁盘空间 30s TTL 缓存；任何写操作级联失效自身与父目录 |
| 配置持久化 | 复用原版 `config.json`（字段 camelCase 完全兼容）；改完即时存盘 |
| 日志 | 界面实时日志（级别过滤 + 关键字搜索 + 鼠标拖选/Ctrl+C 复制所选、双击选词、三击选行、复制全部）+ 按天滚动文件 |
| 设置面板 | 顶栏齿轮里可改「关闭窗口时」的行为（最小化到托盘 / 直接退出 / 每次询问）、「启动时最小化到托盘」「开机时自动启动」「语言」，并可打开配置 / 日志目录 |
| 多语言 | 简体中文 / English，默认跟随系统语言；切换**立即生效**（含已显示的设备状态文案），无需重启 |
| 托盘 | 关闭窗口收进托盘（可关）；托盘菜单可显示主窗口 / 退出；单实例运行，重复启动把已有窗口拉到前台 |
| 自愈 | 上次被强杀留下的「僵尸盘符」，下次挂载前自动清理 |

## 架构

```
crates/
  adbdrive-core/        无界面依赖的核心库
    adb/                协议层
      wire.rs           smart-socket 编解码（4 位十六进制长度 / OKAY / FAIL）与错误分类
      server.rs         host 协议：host:version / devices-l / features / connect / disconnect
      transport.rs      transport 与服务打开（sync: / shell,v2,raw: / shell:）
      sync.rs           sync v2/v1：LIS2/LST2/RECV/SEND + RecvStream 流式读
      device.rs         设备通道：feature 探测、sync/shell 会话、错误后回退
      path.rs           Windows 路径 ↔ 设备路径、shell 引号转义、通配符匹配
    fs.rs               文件系统封装：缓存、shell 命令、错误分类、df 解析
    mount/
      dokan.rs          Dokan 2.3.1 FFI（LoadLibrary 动态加载）、驱动检测、盘符工具、挂载生命周期
      ops.rs            Dokan 回调实现（CreateFile/Read/Write/FindFiles/Cleanup/...）
    session.rs          设备会话状态机 + 看门狗 + 退避重连 + 切换挂载根
    manager.rs          会话集合与配置持久化
    config.rs / log.rs / i18n.rs / paths.rs
  adbdrive-app/         CPUI 界面 + 托盘 + 单实例 + 自启
    app.rs              应用状态、后台动作、事件处理
    ui.rs               CPUI 立即模式界面绘制
    host.rs             组合根：日志、配置、ADB 客户端、会话管理器、事件通道
    win.rs              Win32：单实例、HKCU Run、托盘（Shell_NotifyIcon + 弹出菜单）、打开目录/链接
    main.rs             启动流程与窗口选项
  adbdrive-selftest/    控制台自测（ADB 层 + 挂载冒烟）
docs/PROTOCOL.md        sync 协议实测字节布局（踩坑记录）
```

### 关键设计（与原版一致）

- 每条操作开一条独立的 transport，本机 socket 建连几乎无成本，并发操作互不干扰。
- 读：每个句柄持有 `RECV` 流顺序读；Windows 向后 seek 丢弃数据前进，向前 seek 重开流。全程流式，不整文件入内存。
- 写：先写本地临时文件（`%LOCALAPPDATA%\ADBDrive\cache\write`），`Flush`/`Close` 时用 `SEND` 整体推回设备；乱序/随机/覆盖写安全，失败时临时文件保留并在日志给出路径。
- 打开目录语义：Win32 权限位对目录有第二套含义（`FILE_READ_DATA` 即 `FILE_LIST_DIRECTORY`），目录在 CreateFile 中一律放行，由句柄的 `IsDirectory` 拦截数据读写；`FindFiles` 不返回 `.` / `..`。
- 写缓冲使用 `DokanMapKernelToUserCreateFileFlags` 把内核参数映射成用户态访问掩码 / 创建方式。
- 错误映射：ADB 设备端错误统一映射为 NTSTATUS（`Permission denied`→`ACCESS_DENIED`、`Read-only file system`→`MEDIA_WRITE_PROTECTED`、离线→`DEVICE_NOT_READY` 等）。
- 所有 Dokan 回调都在 `catch_unwind` + 16 并发闸门里执行，socket 自带 15s（元数据）/60s（传输）超时。
- Dokan 2.3.1 的 `DOKAN_OPTIONS` / `DOKAN_OPERATIONS` 结构按官方头文件逐字段对齐，`dokan2.dll` 通过 `LoadLibraryW` + `GetProcAddress` 在运行时解析（因此 DLL 缺失时不会导致进程无法启动）。
- 打开目录走 `ShellExecuteExW("open", 路径)`（等价原版 C# 的 `Process.Start(UseShellExecute = true)`），而不是直接 `CreateProcess("explorer.exe", 路径)`：前者会经过 shell 的 ShellExecute 流程，QTTabBar 等资源管理器增强（「捕获新窗口 / 捕获 ShellExecuteHooks」）才能把新打开的目录接进标签页。

## 前置条件

1. **Dokan 驱动 2.x**（必须）：`winget install dokan-dev.Dokany` 或到 <https://github.com/dokan-dev/dokany/releases/latest> 下载安装。
   未安装时界面会显示提示条，挂载失败但不影响其它功能。
2. **adb.exe**（必须）：随包放到程序目录、或加入 PATH、或在 `%LOCALAPPDATA%\Android\Sdk\platform-tools\` / `~/.local/bin`。
   按 配置 → PATH → 程序目录 → 常见安装位置的顺序查找。
3. **设备端**：打开「开发者选项 → 无线调试」，或先 USB 连一次执行 `adb tcpip 5555`；首次连接需在手机上点「允许调试」。

## 挂载根与 root

盘符对应设备的哪个目录由「挂载根」决定，默认 `/sdcard`。能挂到哪里取决于 **adbd 进程的运行身份**，而不是手机是否「root 过」：

| adbd 身份 | 能挂载 | 典型来源 |
| --- | --- | --- |
| `root` (uid=0) | 全盘：`/`、`/data`、`/system`、`/vendor`… | `adb root` 成功、模拟器、userdebug / eng 构建 |
| `shell` (uid=2000) | `/sdcard`、`/storage/emulated/0`、`/data/local/tmp` 等共享目录 | 普通零售机（user 构建、`ro.debuggable=0`） |

连接成功后程序会执行 `id -u` 判断身份，是 root 就在设备行上显示橙色 **ROOT** 徽标。

> **为什么光有 su（Magisk / KernelSU）不够**：文件读写走 ADB 的 `sync` 通道，那条通道的身份就是 adbd 进程本身。
> `su` 只能提权 `shell:` 命令，提不了 `sync:`。所以必须先让 adbd 以 root 运行——即 `adb root`。
> 零售机 / user 构建上 `adb root` 会返回 `adbd cannot run as root in production builds`，此时 sync 通道只能是 shell 身份，只能挂共享目录。

**非 root 设备挂 `/`、`/data` 等需要 root 的目录会怎样？**

- 程序在连接 / 切换挂载根时会**真的列一次目录**来校验根路径（`probe_root`），而不只是 `stat`。
  非 root 身份下这类根路径会直接被拒绝并提示：
  `根路径不存在或无法访问: /data，该目录需要 root（adb root / Magisk 授权）才能访问`，
  不会出现「挂上了但里面全是空文件夹」。
- 为什么会「空」：Android 的 adbd 在 `opendir` 失败（权限不足 / SELinux 拒绝）时，对 sync v2 的 `LIS2`
  请求直接回 `DONE`（空列表）而不是 `FAIL`，客户端原本只能看到空目录。
  现在 `list` 遇到空结果会再用 shell 的 `ls -a` 复核：目录确实为空才返回空，否则报权限不足
  （资源管理器显示「拒绝访问」）。所以即使在非 root 下挂了 `/`，进入 `/data`、`/vendor`、`/sys`
  这类子目录也会明确提示拒绝访问，而不是误导性的空文件夹。
- 同时 `FindFiles` 会过滤掉 adbd 附带的 `.` / `..` 条目，避免 Dokan 重复填充。
- **错误态下换根会自动恢复**：设备行右侧 `⋯` 菜单 →「挂载根」子菜单是**选中即应用**；
  行内设置面板与顶部输入框则是「改好后点应用」。两者在连接失败（错误态）时都会按新根立即重连，
  开了「自动挂载」会顺带把盘符挂回来，并把新根写回 `config.json`，不需要再手动点「连接」。

## 构建与运行

```powershell
# 开发运行
cargo run -p adbdrive-app

# 编译全部
cargo build --workspace

# 发布构建
cargo build --release -p adbdrive-app
# 产物: target\release\ADBDrive.exe（单 exe；dokan2.dll 与 adb.exe 均为运行时依赖，不随包）
```

自测（需要一台可用设备，默认 `127.0.0.1:5555`，本机实测可直接传 USB 序列号）：

```powershell
# 单元测试（路径映射、通配符、协议编解码、配置兼容、词表一致性等 12 项）
cargo test -p adbdrive-core

# ADB 层端到端：server/设备/features/stat/list/df/push 3MB/读回校验/重命名/改时间/清理
cargo run -p adbdrive-selftest -- 0f4cba17 /sdcard

# 挂载冒烟：真挂载盘符 -> 子进程读写删 -> 卸载 -> 重挂 -> 卸载
cargo run -p adbdrive-selftest -- 0f4cba17 /sdcard --mount

# 切换挂载根：卸载 -> 换根 -> 重挂，盘符不变
cargo run -p adbdrive-selftest -- 0f4cba17 /sdcard --switch /storage/emulated/0

# 直接列一个设备目录，看成功（OK n 项）还是错误分类（ERR PermissionDenied / ...）
cargo run -p adbdrive-selftest -- 0f4cba17 /sdcard --ls /data/misc
```

> GitHub Bash / MSYS 下传 `/sdcard` 这类路径参数会被自动转成 Windows 路径，请加 `MSYS_NO_PATHCONV=1` 或在 PowerShell 中运行。

## 实测结果（本机，2026-12-30）

环境：Rust 1.101 / CPUI 0.4.3 / Dokan 2.3.1.1000（驱动 2.3.1）/ 真机 GM1911（USB，root）、HBN_AL00（TCP 转发）

| 项目 | 结果 |
| --- | --- |
| 界面 | CPUI 窗口正常启动、渲染、交互（展开设备设置、设置面板、行内编辑），空闲内存 ≈ 28 MB |
| 挂载 | 真机挂载 `Z:`，资源管理器可枚举（49 项），子进程写入 / 读回 / 删除通过 |
| 卸载 / 重挂 | 卸载后盘符消失、状态回到已连接；重新挂载后可读 |
| 切换挂载根 | `/sdcard` → `/storage/emulated/0` 自动卸载重挂，盘符字母不变，可读；切回正常 |
| push 3MB | 81 ms ≈ **38 MB/s**（USB GM1911），大小精确 3158073 |
| 读回校验 | 3158073 bytes 内容逐字节一致，≈ 32 MB/s |
| 重命名 / 改时间 / 删除 / 清理 | 全部通过 |
| 关闭窗口 | 优雅退出：卸载盘符、写回配置、进程退出 |
| 单测 | `cargo test -p adbdrive-core` 12/12 通过 |

> 自测脚本中 `connect <USB序列号>` 与「无权限目录应报错」两项在 root 设备上会按原版逻辑预期失败 / 跳过（与 C# 版相同的测试条件）；其余全部通过。

## 配置与日志

- 配置：`%LOCALAPPDATA%\ADBDrive\config\config.json`（与原 Avalonia 版**同一个文件、同样的字段**，可直接沿用）
- 日志：`%LOCALAPPDATA%\ADBDrive\logs\adbdrive-YYYYMMDD.log`
- 写缓冲：`%LOCALAPPDATA%\ADBDrive\cache\write\`

## 与原版的行为差异（CPUI 适配）

- 主题关掉了 `MotionEffect::Popup`（菜单/弹层瞬间开关）：CPUI 0.4.3 的菜单淡出帧会把面板内容从命中表移除，子菜单（如「挂载根」）按上一帧行矩形定位时读到 `(0,0)`，会闪到窗口左上角；去掉弹层淡入淡出可彻底避开。其他动效保留。

- 自定义标题栏：去掉系统标题栏（`Options::decorations(false)`），用 CPUI 的 `drag_window` 容器 + 自绘按钮复刻原版 34px 标题栏（应用图标、标题/副标题、右侧设置齿轮与最小化/最大化/关闭，关闭按钮 hover 变红、双击标题栏最大化、右键标题栏系统菜单），其余布局与配色沿用原版深色风格。
- 日志面板：按走 Winc 编辑器的思路用 `Ui::custom_area` + `App::paint`（`cpui_render::Frame`）自绘——只画可见行、时间/级别/消息分色，选区用 `(日志 id, 字节偏移)` 的 anchor/head 两端点实现**跨行拖选**、双击选词、三击选行、Shift 扩选、拖到上下边缘自动滚动，Ctrl+C 或「复制所选」复制、Esc 取消；保留级别过滤、关键字搜索、自动滚到末尾。
- 托盘图标直接内嵌 `assets/app.ico`；托盘菜单文字在每次弹出时按当前语言取值，语言切换后立即生效。
- 语言机制为自带的轻量词表（`crates/adbdrive-core/src/i18n.rs`），中英两表 key 与原版一一对应，并新增了 4 个提示词条。

## 已知限制（沿用原版）

- 符号链接按普通文件显示（`/sdcard` 本身是符号链接，根路径已特殊处理）。
- 挂载 `/`、`/system` 这类分区不能写入（只读文件系统会映射成「介质受写保护」）；要写文件请挂 `/sdcard` 或 `/data`。
- **非 root 的 adbd 只能挂共享存储类目录**（`/sdcard`、`/storage/...`、`/mnt/...`、`/data/local/tmp`）；挂 `/`、`/data`、`/system` 等会在连接阶段被拒绝并提示需要 root（见上文「挂载根与 root」）。真机实测（OnePlus 7 Pro / Android 14 user 构建 + KernelSU）：`id -u` 为 2000，`ls /data` 被拒，sync `LIS2 /data/misc` 返回空列表，`/vendor`、`/sys`、`/dev`、`/apex` 在非 root 的 sync 通道下同样列不出来。
- `/Android/data` 等受 scoped storage 限制的目录会返回「拒绝访问」。
- 老版本 adbd 的 `SEND` 协议用 `path,mode` 形式传参，文件名含逗号时可能异常。
- 大小写：Dokan 按 Windows 语义不区分大小写，Android 端区分大小写。
- 托管文件系统的进程不能访问自己挂载的卷（Dokan 限制），因此自测中的读写放在子进程执行；真实使用场景（资源管理器）不受影响。
- 用任务管理器强杀进程会留下「僵尸盘符」，下次挂载前自动清理，也可手动 `dokanctl /u <盘符>`（需管理员）。
- 以管理员身份启动的 ADBDrive 挂出的盘符对普通权限窗口不可见；反之亦然。建议以普通权限运行。
- 覆盖写入一个已存在的大文件且应用不是以截断方式打开时，需要先把原文件下载到本地缓存再改。

## 免责声明

仅供学习交流。请遵守设备与数据相关法律法规，不要用它访问你没有权限访问的数据。
