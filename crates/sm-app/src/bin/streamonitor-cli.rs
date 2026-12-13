//! Headless StreaMonitor: monitoring and recording with an interactive
//! console, no GUI.
//!
//! Web dashboard: this binary does not link the web server. To serve the
//! dashboard, pass a `sm_app::cli::WebStarter` to `run_cli` instead of
//! `None`: a closure that receives the manager as `Arc<dyn Control>` plus
//! the current settings, starts the server and returns a `WebHandle`.

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let runtime = match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("Cannot start the async runtime: {e}");
            std::process::exit(1);
        }
    };
    let code = runtime.block_on(sm_app::cli::run_cli(args, None));
    // The stdin reader thread may still be blocked in a read
    runtime.shutdown_background();
    std::process::exit(code);
}
