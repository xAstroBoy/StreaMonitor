//! Live checks of the site APIs: status of an online model, status of a
//! name that does not exist, and the whole stream path (master playlist,
//! variant selection, media playlist, one segment).
//!
//! Used by `examples/probe.rs` and the ignored tests in `tests/live.rs`.
//! Everything here talks to the real sites.

use crate::{discover, SiteEntry};
use sm_core::config::ResolutionSelect;
use sm_core::site::{SiteContext, SitePlugin, StreamSource};
use sm_core::types::ResolutionPref;
use sm_core::Status;
use sm_net::{m3u8, HttpClient, HttpRequest, HttpResponse};
use std::fmt;

/// A username no site has.
pub const MISSING_USERNAME: &str = "zz_no_such_model_q7x4k2w9";

/// How many discovered models to try before giving up on finding one
/// that is in public chat.
const MAX_CANDIDATES: usize = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Pass,
    Fail,
    /// Could not be checked (nobody online, earlier step failed).
    Skip,
}

#[derive(Debug, Clone)]
pub struct Step {
    pub name: &'static str,
    pub outcome: Outcome,
    pub detail: String,
}

impl Step {
    fn new(name: &'static str, outcome: Outcome, detail: impl Into<String>) -> Self {
        Self { name, outcome, detail: detail.into() }
    }
    fn pass(name: &'static str, detail: impl Into<String>) -> Self {
        Self::new(name, Outcome::Pass, detail)
    }
    fn fail(name: &'static str, detail: impl Into<String>) -> Self {
        Self::new(name, Outcome::Fail, detail)
    }
    fn skip(name: &'static str, detail: impl Into<String>) -> Self {
        Self::new(name, Outcome::Skip, detail)
    }
}

#[derive(Debug, Clone)]
pub struct ProbeReport {
    pub site: &'static str,
    pub slug: &'static str,
    /// The model the online checks ran against ("" when none was found).
    pub username: String,
    pub steps: Vec<Step>,
}

impl ProbeReport {
    pub fn count(&self, outcome: Outcome) -> usize {
        self.steps.iter().filter(|s| s.outcome == outcome).count()
    }
    /// No step failed (skipped steps do not count as failures).
    pub fn ok(&self) -> bool {
        self.count(Outcome::Fail) == 0
    }
    /// Every step passed.
    pub fn complete(&self) -> bool {
        self.steps.iter().all(|s| s.outcome == Outcome::Pass)
    }
    pub fn step(&self, name: &str) -> Option<&Step> {
        self.steps.iter().find(|s| s.name == name)
    }
}

impl fmt::Display for ProbeReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let user = if self.username.is_empty() { "-" } else { &self.username };
        writeln!(f, "{} [{}] model: {}", self.site, self.slug, user)?;
        for step in &self.steps {
            let mark = match step.outcome {
                Outcome::Pass => "PASS",
                Outcome::Fail => "FAIL",
                Outcome::Skip => "SKIP",
            };
            writeln!(f, "  {mark}  {:<9} {}", step.name, step.detail)?;
        }
        Ok(())
    }
}

/// Context with default settings (direct connection, best resolution).
pub fn default_context() -> SiteContext {
    SiteContext { config: Default::default() }
}

fn best() -> ResolutionSelect {
    ResolutionSelect { wanted_height: 1080, pref: ResolutionPref::Closest }
}

fn describe_error(plugin: &dyn SitePlugin) -> String {
    let diag = plugin.diagnostics();
    if diag.last_error.is_empty() {
        String::new()
    } else {
        format!(" ({}; HTTP {})", diag.last_error, diag.last_http_code)
    }
}

/// A name that does not exist must come back as NotExist (or Offline for
/// sites that cannot tell), never as an error.
pub async fn probe_missing(entry: &SiteEntry, ctx: &SiteContext) -> Step {
    let plugin = (entry.factory)(MISSING_USERNAME, ctx);
    let status = plugin.check_status().await;
    let detail = format!("{}{}", status.as_str(), describe_error(plugin.as_ref()));
    match status {
        Status::NotExist | Status::Offline | Status::Deleted => Step::pass("missing", detail),
        _ => Step::fail("missing", detail),
    }
}

fn short(url: &str) -> String {
    let no_query = url.split('?').next().unwrap_or(url);
    if no_query.len() > 90 {
        let mut cut = 90;
        while !no_query.is_char_boundary(cut) {
            cut -= 1;
        }
        format!("{}…", &no_query[..cut])
    } else {
        no_query.to_string()
    }
}

async fn fetch(http: &HttpClient, source: &StreamSource, url: &str, range: Option<String>) -> HttpResponse {
    let mut req = HttpRequest::get(url).timeout(30);
    for (name, value) in &source.headers {
        req = req.header(name, value.clone());
    }
    if let Some(range) = range {
        req = req.header("Range", range);
    }
    http.execute(&req).await
}

fn http_failure(resp: &HttpResponse) -> String {
    if resp.is_connection_error() {
        resp.error.clone()
    } else {
        let body: String = resp.text().chars().take(80).filter(|c| !c.is_control()).collect();
        format!("HTTP {} {}", resp.status, body)
    }
}

/// An endless progressive stream (fMP4/FLV over plain HTTP): read the
/// first bytes and stop.
async fn probe_progressive(
    http: &HttpClient,
    source: &StreamSource,
    url: &str,
    what: &'static str,
) -> Result<(String, String), (&'static str, String)> {
    use futures::StreamExt;
    const ENOUGH: usize = 64 * 1024;

    let mut req = HttpRequest::get(url).timeout(20);
    for (name, value) in &source.headers {
        req = req.header(name, value.clone());
    }
    let mut resp = match http.open_stream(&req).await {
        Ok(resp) => resp,
        Err(e) => return Err(("segment", format!("{what} {}: {e}", short(url)))),
    };
    if !resp.ok() {
        return Err(("segment", format!("{what} {}: HTTP {}", short(url), resp.status)));
    }
    let mut bytes = 0usize;
    let read = async {
        while let Some(chunk) = resp.body.next().await {
            match chunk {
                Ok(chunk) => bytes += chunk.len(),
                Err(_) => break,
            }
            if bytes >= ENOUGH {
                break;
            }
        }
    };
    // A timeout with data already read is still a working stream
    let _ = tokio::time::timeout(std::time::Duration::from_secs(15), read).await;
    if bytes == 0 {
        return Err(("segment", format!("{what} {}: no data", short(url))));
    }
    Ok((format!("{what}: progressive stream, no playlist"), format!("{what}: first {bytes} bytes")))
}

/// Media playlist → one init segment (if any) and the newest segment.
async fn probe_media(
    plugin: &dyn SitePlugin,
    http: &HttpClient,
    source: &StreamSource,
    url: &str,
    what: &'static str,
) -> Result<(String, String), (&'static str, String)> {
    let path = url.split('?').next().unwrap_or(url);
    if path.ends_with(".mp4") || path.ends_with(".flv") {
        return probe_progressive(http, source, url, what).await;
    }
    let resp = fetch(http, source, url, None).await;
    if !resp.ok() {
        return Err(("playlist", format!("{what} {}: {}", short(url), http_failure(&resp))));
    }
    let mut body = resp.text();
    if source.needs_playlist_rewrite {
        body = plugin.rewrite_playlist(&body);
    }
    if m3u8::is_master_playlist(&body) {
        return Err(("playlist", format!("{what} {} is a master playlist, not a variant", short(url))));
    }
    if !body.trim_start().starts_with("#EXTM3U") {
        let head: String = body.chars().take(60).filter(|c| !c.is_control()).collect();
        return Err(("playlist", format!("{what} {} is not a playlist: {head}", short(url))));
    }

    let media = m3u8::parse_media(&body, url);
    let segments: Vec<_> = media.media_segments().collect();
    let playlist_detail = format!(
        "{what}: {} segments{}{}",
        segments.len(),
        if media.is_low_latency() { ", LL-HLS" } else { "" },
        if media.map_uri.is_empty() { "" } else { ", fMP4" },
    );

    // Newest full segment, or the newest part while the first is building
    let (seg_url, seg_range) = match segments.last() {
        Some(seg) => (seg.uri.clone(), seg.byterange.map(|r| r.http_range())),
        None => match media.trailing_parts.last() {
            Some(part) => (part.uri.clone(), part.byterange.map(|r| r.http_range())),
            None => return Err(("playlist", format!("{what} {} lists no segments", short(url)))),
        },
    };
    if seg_url.contains("media.mp4") && source.needs_playlist_rewrite {
        return Err(("segment", format!("{what} segment name was not decoded: {}", short(&seg_url))));
    }

    let mut bytes = 0usize;
    if !media.map_uri.is_empty() {
        let range = media.map_byterange.map(|r| r.http_range());
        let init = fetch(http, source, &media.map_uri, range).await;
        if !init.ok() {
            return Err(("segment", format!("{what} init {}: {}", short(&media.map_uri), http_failure(&init))));
        }
        bytes += init.body.len();
    }
    let seg = fetch(http, source, &seg_url, seg_range).await;
    if !seg.ok() {
        return Err(("segment", format!("{what} {}: {}", short(&seg_url), http_failure(&seg))));
    }
    if seg.body.is_empty() {
        return Err(("segment", format!("{what} {} is empty", short(&seg_url))));
    }
    bytes += seg.body.len();
    Ok((playlist_detail, format!("{what}: {bytes} bytes")))
}

/// Resolve the stream of a model the plugin has just reported as public,
/// then fetch the media playlist(s) and one segment.
pub async fn probe_stream(plugin: &dyn SitePlugin) -> Vec<Step> {
    let mut steps = Vec::new();
    let Some(source) = plugin.get_stream(&best()).await else {
        steps.push(Step::fail("stream", format!("no stream{}", describe_error(plugin))));
        steps.push(Step::skip("playlist", "no stream"));
        steps.push(Step::skip("segment", "no stream"));
        return steps;
    };
    let mut detail = format!("{}x{} {}", source.width, source.height, short(&source.media_url));
    if source.audio_url.is_some() {
        detail.push_str(" + audio");
    }
    if source.needs_playlist_rewrite {
        detail.push_str(" (mouflon)");
    }
    steps.push(Step::pass("stream", detail));

    if !source.media_url.starts_with("http") {
        let scheme = source.media_url.split("://").next().unwrap_or("?");
        let why = format!("{scheme}:// stream (fMP4 over WebSocket), not HLS");
        steps.push(Step::skip("playlist", why.clone()));
        steps.push(Step::skip("segment", why));
        return steps;
    }

    // The recorder fetches through the same impersonating client
    let http = HttpClient::new();
    let mut playlist_details = Vec::new();
    let mut segment_details = Vec::new();
    let mut urls = vec![(source.media_url.clone(), "video")];
    if let Some(audio) = &source.audio_url {
        urls.push((audio.clone(), "audio"));
    }
    for (url, what) in urls {
        match probe_media(plugin, &http, &source, &url, what).await {
            Ok((playlist, segment)) => {
                playlist_details.push(playlist);
                segment_details.push(segment);
            }
            Err(("playlist", detail)) => {
                steps.push(Step::fail("playlist", detail));
                steps.push(Step::skip("segment", "no playlist"));
                return steps;
            }
            Err((_, detail)) => {
                steps.push(Step::pass("playlist", playlist_details.join("; ")));
                steps.push(Step::fail("segment", detail));
                return steps;
            }
        }
    }
    steps.push(Step::pass("playlist", playlist_details.join("; ")));
    steps.push(Step::pass("segment", segment_details.join("; ")));
    steps.push(probe_fetcher(plugin, &source).await);
    steps
}

/// The recorder's path: the media playlist through the plugin's own
/// client (`SitePlugin::fetcher`) with the source's headers.
async fn probe_fetcher(plugin: &dyn SitePlugin, source: &StreamSource) -> Step {
    let path = source.media_url.split('?').next().unwrap_or(&source.media_url);
    if path.ends_with(".mp4") || path.ends_with(".flv") {
        return Step::skip("fetcher", "progressive stream, no playlist");
    }
    let Some(fetcher) = plugin.fetcher() else {
        return Step::fail("fetcher", "plugin has no fetcher");
    };
    let got = fetcher.get(&source.media_url, &source.headers, std::time::Duration::from_secs(30)).await;
    if got.ok() && got.text().trim_start().starts_with("#EXTM3U") {
        Step::pass("fetcher", format!("media playlist, {} bytes, {} extra headers", got.body.len(), source.headers.len()))
    } else {
        let head: String = got.text().chars().take(60).filter(|c| !c.is_control()).collect();
        Step::fail("fetcher", format!("HTTP {} {head}", got.status))
    }
}

/// Status and stream checks for one named model.
pub async fn probe_model(entry: &SiteEntry, username: &str, ctx: &SiteContext) -> ProbeReport {
    let plugin = (entry.factory)(username, ctx);
    let status = plugin.check_status().await;
    let mut report = ProbeReport {
        site: entry.info.name,
        slug: entry.info.slug,
        username: plugin.username(),
        steps: Vec::new(),
    };
    let detail = format!("{}{}", status.as_str(), describe_error(plugin.as_ref()));
    if status.is_recordable() {
        report.steps.push(Step::pass("status", detail));
        report.steps.extend(probe_stream(plugin.as_ref()).await);
    } else if status.is_temporary_error() || status == Status::Unknown {
        report.steps.push(Step::fail("status", detail));
    } else {
        report.steps.push(Step::skip("status", format!("{detail}: not in public chat")));
    }
    report
}

/// The full check of one site: find a model in public chat through the
/// site's own listing, check its status and stream, then check a name
/// that does not exist.
pub async fn probe_site(entry: &SiteEntry, ctx: &SiteContext) -> ProbeReport {
    let mut report =
        ProbeReport { site: entry.info.name, slug: entry.info.slug, username: String::new(), steps: Vec::new() };

    match discover::online_models(entry.info.name, &HttpClient::new()).await {
        Err(e) => {
            report.steps.push(Step::fail("discover", e));
            report.steps.push(Step::skip("status", "no model to check"));
        }
        Ok(candidates) if candidates.is_empty() => {
            report.steps.push(Step::skip("discover", "listing works, nobody is online"));
            report.steps.push(Step::skip("status", "no model to check"));
        }
        Ok(candidates) => {
            report.steps.push(Step::pass("discover", format!("{} models online", candidates.len())));
            // Listings lag: a model may have gone private or offline since
            let mut last: Option<ProbeReport> = None;
            for username in candidates.iter().take(MAX_CANDIDATES) {
                let attempt = probe_model(entry, username, ctx).await;
                let public = attempt.step("status").is_some_and(|s| s.outcome == Outcome::Pass);
                let done = public && attempt.ok();
                // Keep the most informative attempt: a public one over others
                if public || last.is_none() {
                    last = Some(attempt);
                }
                if done {
                    break;
                }
            }
            if let Some(attempt) = last {
                report.username = attempt.username;
                report.steps.extend(attempt.steps);
            }
        }
    }

    report.steps.push(probe_missing(entry, ctx).await);
    report
}
