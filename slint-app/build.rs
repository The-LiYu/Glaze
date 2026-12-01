fn main() {
    // Windows 资源：图标 + 版本信息（任务栏/文件属性里显示的名字都取这里）
    #[cfg(windows)]
    {
        let mut res = winres::WindowsResource::new();
        res.set_icon("../src-tauri/icons/icon.ico");
        res.set("ProductName", "Glaze");
        res.set("FileDescription", "Glaze 启动器");
        res.set("OriginalFilename", "Glaze.exe");
        res.set("InternalName", "Glaze");
        res.set("CompanyName", "Glaze");
        res.set("LegalCopyright", "Glaze");
        res.set("FileVersion", "0.1.0.0");
        res.set("ProductVersion", "0.1.0");
        if let Err(e) = res.compile() {
            println!("cargo:warning=winres 失败：{e}");
        }
    }
    slint_build::compile("ui/app.slint").unwrap();
}
