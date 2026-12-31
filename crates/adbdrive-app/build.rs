//! 把 app.ico 等版本资源编译进 exe，资源管理器里才会显示正确的程序图标与文件信息。

fn main() {
    println!("cargo:rerun-if-changed=assets/app.ico");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let mut res = winresource::WindowsResource::new();
    res.set_icon("assets/app.ico");
    res.set("FileDescription", "ADBDrive");
    res.set("ProductName", "ADBDrive");
    res.set("OriginalFilename", "ADBDrive.exe");
    res.set("FileVersion", "0.3.0.0");
    res.set("ProductVersion", "0.3.0");
    if let Err(error) = res.compile() {
        eprintln!("cargo:warning=嵌入 Windows 资源失败: {error}");
    }
}
