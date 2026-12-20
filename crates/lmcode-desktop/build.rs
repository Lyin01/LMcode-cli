fn main() {
    #[cfg(windows)]
    {
        let mut res = winresource::WindowsResource::new();
        if std::path::Path::new("icons/icon.ico").exists() {
            res.set_icon("icons/icon.ico");
        }
        res.set("ProductName", "LMCODE");
        res.set("FileDescription", "LMCODE Native Rust Desktop");
        res.set("CompanyName", "Liumir");
        if let Err(error) = res.compile() {
            println!("cargo:warning=failed to embed Windows resource: {error}");
        }
    }
}
