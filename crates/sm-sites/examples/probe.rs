//! Live probe of the site APIs.
//!
//! ```text
//! cargo run -p sm-sites --example probe -- --all
//! cargo run -p sm-sites --example probe -- <site>             discover a model, full check
//! cargo run -p sm-sites --example probe -- <site> <username>  check one model
//! cargo run -p sm-sites --example probe -- --list <site>      models the listing reports online
//! cargo run -p sm-sites --example probe -- --fetch <url> ["Name: value"]... [data=<form body>]
//! ```
//! `--fetch` sends one request through the impersonating client (a POST
//! when `data=` is given) and prints the body.
//! `-v` anywhere turns on debug logging. The exit code is 1 when any
//! check failed.

use sm_net::HttpClient;
use sm_sites::probe::{self, Outcome, ProbeReport};
use sm_sites::{discover, find, registry};

fn mark(report: &ProbeReport, name: &str) -> &'static str {
    match report.step(name).map(|s| s.outcome) {
        Some(Outcome::Pass) => "pass",
        Some(Outcome::Fail) => "FAIL",
        Some(Outcome::Skip) => "skip",
        None => "-",
    }
}

fn print_table(reports: &[ProbeReport]) {
    println!(
        "\n{:<12} {:<22} {:<8} {:<6} {:<6} {:<8} {:<7} {:<7} {:<7}",
        "site", "model", "discover", "status", "stream", "playlist", "segment", "fetcher", "missing"
    );
    for r in reports {
        let model: String = r.username.chars().take(22).collect();
        println!(
            "{:<12} {:<22} {:<8} {:<6} {:<6} {:<8} {:<7} {:<7} {:<7}",
            r.site,
            if model.is_empty() { "-" } else { &model },
            mark(r, "discover"),
            mark(r, "status"),
            mark(r, "stream"),
            mark(r, "playlist"),
            mark(r, "segment"),
            mark(r, "fetcher"),
            mark(r, "missing"),
        );
    }
    println!();
    for r in reports {
        for step in r.steps.iter().filter(|s| s.outcome != Outcome::Pass) {
            let what = if step.outcome == Outcome::Fail { "FAIL" } else { "skip" };
            println!("{what} {} {}: {}", r.site, step.name, step.detail);
        }
    }
}

#[tokio::main]
async fn main() {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let verbose = args.iter().any(|a| a == "-v");
    args.retain(|a| a != "-v");

    tracing_subscriber::fmt()
        .with_max_level(if verbose { tracing::Level::DEBUG } else { tracing::Level::WARN })
        .with_writer(std::io::stderr)
        .init();
    HttpClient::global_init();
    let ctx = probe::default_context();

    let arg = |i: usize| args.get(i).map(String::as_str);
    let site_or_exit = |name: &str| {
        find(name).unwrap_or_else(|| {
            let names: Vec<_> = registry().iter().map(|e| e.info.name).collect();
            eprintln!("unknown site '{name}'. Sites: {}", names.join(", "));
            std::process::exit(2);
        })
    };

    let reports: Vec<ProbeReport> = match (arg(0), arg(1)) {
        (Some("--fetch"), Some(url)) => {
            // Extra arguments: "Name: value" headers, "data=<form body>" to POST
            let mut req = sm_net::HttpRequest::get(url).timeout(30);
            for extra in args.iter().skip(2) {
                if let Some(body) = extra.strip_prefix("data=") {
                    let headers = std::mem::take(&mut req.headers);
                    req = sm_net::HttpRequest::post(url, body.to_string(), "application/x-www-form-urlencoded")
                        .timeout(30);
                    req.headers = headers;
                } else if let Some((name, value)) = extra.split_once(':') {
                    req = req.header(name.trim(), value.trim());
                }
            }
            let resp = HttpClient::new().execute(&req).await;
            eprintln!("HTTP {} {} ({} bytes) {}", resp.status, resp.url, resp.body.len(), resp.error);
            println!("{}", resp.text());
            return;
        }
        (Some("--list"), Some(site)) => {
            let entry = site_or_exit(site);
            match discover::online_models(entry.info.name, &HttpClient::new()).await {
                Ok(models) => println!("{}", models.join("\n")),
                Err(e) => {
                    eprintln!("{e}");
                    std::process::exit(1);
                }
            }
            return;
        }
        (Some("--all"), _) => {
            // Sites are independent: probe them side by side
            let tasks: Vec<_> = registry()
                .iter()
                .map(|entry| {
                    let ctx = ctx.clone();
                    tokio::spawn(async move { probe::probe_site(entry, &ctx).await })
                })
                .collect();
            let mut reports = Vec::new();
            for task in tasks {
                match task.await {
                    Ok(report) => reports.push(report),
                    Err(e) => eprintln!("probe task failed: {e}"),
                }
            }
            reports
        }
        (Some(site), Some(username)) => {
            vec![probe::probe_model(site_or_exit(site), username, &ctx).await]
        }
        (Some(site), None) => vec![probe::probe_site(site_or_exit(site), &ctx).await],
        _ => {
            eprintln!("usage: probe [-v] --all | <site> [username] | --list <site> | --fetch <url>");
            std::process::exit(2);
        }
    };

    for report in &reports {
        print!("{report}");
    }
    if reports.len() > 1 {
        print_table(&reports);
    }
    if reports.iter().any(|r| !r.ok()) {
        std::process::exit(1);
    }
}
