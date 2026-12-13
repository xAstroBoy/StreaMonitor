// Embeds the application icon into StreaMonitor.exe on Windows.
fn main() {
    #[cfg(windows)]
    {
        let icon = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../../src/resources/app_icon.ico");
        println!("cargo:rerun-if-changed={}", icon.display());
        if icon.exists() {
            let mut res = winresource::WindowsResource::new();
            res.set_icon(&icon.to_string_lossy());
            if let Err(e) = res.compile() {
                println!("cargo:warning=icon not embedded: {e}");
            }
        }
    }
}
