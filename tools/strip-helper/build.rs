// Embeds the application icon and version info into StripHelper.exe.
// Windows targets only; a no-op everywhere else.
fn main() {
    #[cfg(windows)]
    embed("../../assets/striphelper.ico", "StripHelper", "StripHelper - remux and merge pipeline for StreaMonitor recordings", "StripHelper.exe");
}

#[cfg(windows)]
fn embed(icon_rel: &str, product: &str, description: &str, exe: &str) {
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    // Read at run time: `env!` would bake in the directory the script was
    // compiled in, which goes stale (and silently drops the icon) when the
    // workspace moves and the cached script is reused.
    let manifest = std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR");
    let icon = std::path::Path::new(&manifest).join(icon_rel);
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed={}", icon.display());
    assert!(icon.exists(), "icon not found: {}", icon.display());
    let mut res = winresource::WindowsResource::new();
    res.set_icon(&icon.to_string_lossy());
    res.set("ProductName", product);
    res.set("FileDescription", description);
    res.set("InternalName", product);
    res.set("OriginalFilename", exe);
    res.compile().expect("embedding the icon failed");
}
