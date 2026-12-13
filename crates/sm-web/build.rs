//! Makes sure the folder rust-embed reads (`ui/`) exists, so the crate
//! builds on a machine without node. The real dashboard is produced by
//! `npm run build` in `frontend/` (set SM_WEB_BUILD_UI=1 to have cargo run
//! it).

use std::path::Path;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-env-changed=SM_WEB_BUILD_UI");
    println!("cargo:rerun-if-changed=ui");
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let ui = root.join("ui");

    if std::env::var("SM_WEB_BUILD_UI").map(|v| v == "1").unwrap_or(false) {
        let npm = if cfg!(windows) { "npm.cmd" } else { "npm" };
        let fe = root.join("frontend");
        if !fe.join("node_modules").exists() {
            let _ = Command::new(npm).arg("install").current_dir(&fe).status();
        }
        let ok = Command::new(npm).args(["run", "build"]).current_dir(&fe).status().map(|s| s.success()).unwrap_or(false);
        if !ok {
            println!("cargo:warning=sm-web: `npm run build` failed; keeping the existing ui/");
        }
    }

    if !ui.join("index.html").exists() {
        let _ = std::fs::create_dir_all(&ui);
        let _ = std::fs::write(
            ui.join("index.html"),
            "<!doctype html><meta charset=utf-8><title>StreaMonitor</title>\
             <body style=\"font-family:system-ui;background:#0b0d12;color:#e6e8ee;padding:40px\">\
             <h1>StreaMonitor</h1><p>The dashboard was not built into this binary. \
             Run <code>npm install &amp;&amp; npm run build</code> in <code>rust/crates/sm-web/frontend</code> and rebuild.</p>\
             <p><a style=\"color:#7aa2ff\" href=\"/api/status\">API status</a></p>",
        );
        println!("cargo:warning=sm-web: ui/ was missing, embedded a placeholder page");
    }
}
