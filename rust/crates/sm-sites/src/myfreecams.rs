//! MyFreeCams — share page scraping + model id arithmetic (port of
//! src/sites/myfreecams.cpp).

use crate::base::{jx, site_info, Plugin, Site, SiteBase};
use async_trait::async_trait;
use parking_lot::Mutex;
use sm_core::config::ResolutionSelect;
use sm_core::site::{SiteContext, SiteInfo, SitePlugin, SiteTimings, StreamSource};
use sm_core::Status;

pub struct MyFreeCams {
    b: SiteBase,
    /// Playlist verified by the last status check.
    playlist_url: Mutex<String>,
}

/// Value of `data-cam-preview-<name>-value="..."`, "" when absent.
fn extract_attribute<'a>(html: &'a str, name: &str) -> &'a str {
    let needle = format!("data-cam-preview-{name}-value=\"");
    let Some(pos) = html.find(&needle) else { return "" };
    let rest = &html[pos + needle.len()..];
    rest.find('"').map_or("", |end| &rest[..end])
}

/// Current master: CMAF with separate audio and video chunklists.
/// `prefix` is "a_" for streams on the newer ingest (wzobs / phase "a").
fn cmaf_playlist_url(server: &str, mid: i64, prefix: &str) -> String {
    format!(
        "https://edgevideo.myfreecams.com/llhls/NxServer/{server}/ngrp:mfc_{prefix}{mid}.f4v_cmaf/playlist_cmaf.m3u8"
    )
}

/// Playlists to try for a share-page server/model pair, newest first
/// (empty when either is unusable).
fn build_playlist_urls(server_id: &str, model_id: &str, is_wzobs: &str) -> Vec<String> {
    if server_id.is_empty() || model_id.is_empty() {
        return Vec::new();
    }
    let Some(mid) = jx::leading_int(model_id) else { return Vec::new() };
    let a_prefix = if is_wzobs == "true" { "a_" } else { "" };
    let mid = 100_000_000 + mid;
    vec![
        cmaf_playlist_url(server_id, mid, a_prefix),
        format!(
            "https://previews.myfreecams.com/hls/NxServer/{server_id}/ngrp:mfc_{a_prefix}{mid}.f4v_mobile_mhp1080_previewurl/playlist.m3u8"
        ),
    ]
}

/// The HTML around the campreview element (500 bytes before, 2000 after).
fn campreview_chunk(body: &str) -> Option<&str> {
    let pos = body.find("class=\"campreview\"").or_else(|| body.find("class='campreview'"))?;
    let mut start = pos.saturating_sub(500);
    while !body.is_char_boundary(start) {
        start -= 1;
    }
    let mut end = (pos + 2000).min(body.len());
    while !body.is_char_boundary(end) {
        end += 1;
    }
    Some(&body[start..end])
}

/// What the share page says about a model.
#[derive(Debug, PartialEq, Eq)]
enum SharePage {
    NotExist,
    Offline,
    /// Online, with the playlists to try (newest form first).
    Playlist(Vec<String>),
}

fn parse_share_page(body: &str) -> SharePage {
    // The tracking URL carries the model id for every real account
    let Some(track_pos) = body.find("https://www.myfreecams.com/php/tracking.php?") else {
        return SharePage::NotExist;
    };
    let track = &body[track_pos..];
    let Some(track_end) = track.find('"') else { return SharePage::NotExist };
    if !track[..track_end].contains("model_id=") {
        return SharePage::NotExist;
    }

    let Some(chunk) = campreview_chunk(body) else { return SharePage::Offline };
    let model_id = extract_attribute(chunk, "model-id");
    if model_id.is_empty() {
        return SharePage::Offline;
    }
    let urls = build_playlist_urls(
        extract_attribute(chunk, "server-id"),
        model_id,
        extract_attribute(chunk, "is-wzobs"),
    );
    if urls.is_empty() {
        SharePage::Offline
    } else {
        SharePage::Playlist(urls)
    }
}

/// Where a `usernameLookup` answer puts the model.
#[derive(Debug, PartialEq, Eq)]
enum LookupState {
    NotExist,
    Offline,
    Private,
    /// In public chat (`vstate` 0), with the playlists to try.
    Public(Vec<String>),
}

#[derive(Debug, PartialEq, Eq)]
struct Lookup {
    state: LookupState,
    id: i64,
    /// Canonical spelling ("" when unknown).
    username: String,
}

/// Edge playlists of a model on video server `server`, newest form first
/// (`a_` marks streams on the newer ingest, which the API calls phase
/// "a"). The second one is the muxed HLS master from before the move to
/// CMAF.
fn edge_playlist_urls(server: i64, model_id: i64, phase: &str) -> Vec<String> {
    let prefix = if phase.is_empty() { String::new() } else { format!("{phase}_") };
    let mid = 100_000_000 + model_id;
    vec![
        cmaf_playlist_url(&server.to_string(), mid, &prefix),
        format!(
            "https://edgevideo.myfreecams.com/hls/NxServer/{server}/ngrp:mfc_{prefix}{mid}.f4v_mobile/playlist.m3u8"
        ),
    ]
}

/// Read `{"result": {"success": 1, "user": {"id", "username", "sessions": [..]}}}`.
/// A session's `vstate` is the classic MFC video state: 0 public,
/// 2 away, 12 private, 13 group show, 14 club show, 90 camera off,
/// 127 offline.
fn parse_lookup(json: &serde_json::Value) -> jx::JResult<Lookup> {
    let result = jx::obj(json, "result")?;
    let missing = Lookup { state: LookupState::NotExist, id: 0, username: String::new() };
    if !result.is_object() || jx::int_or(&result, "success", 0)? == 0 {
        // An API-level error is not an answer about the model
        return match json.get("err").and_then(jx::as_int) {
            Some(err) if err != 0 => Err(jx::JsonError(format!("API error {err}"))),
            _ => Ok(missing),
        };
    }
    let Some(user) = result.get("user").filter(|u| u.is_object()) else {
        return Ok(missing);
    };
    let id = user.get("id").and_then(jx::int_lenient).unwrap_or(0);
    let username = user.get("username").and_then(serde_json::Value::as_str).unwrap_or("").to_string();
    let done = |state| Ok(Lookup { state, id, username: username.clone() });

    let sessions = user.get("sessions").and_then(serde_json::Value::as_array);
    // The session that carries video, else the first one
    let session = sessions.and_then(|list| {
        list.iter()
            .find(|s| s.get("server_name").and_then(serde_json::Value::as_str).is_some_and(|n| n.starts_with("video")))
            .or_else(|| list.first())
    });
    let Some(session) = session else {
        return done(LookupState::Offline);
    };

    match session.get("vstate").and_then(jx::int_lenient).unwrap_or(127) {
        0 => {}
        12 | 13 | 14 | 91 => return done(LookupState::Private),
        _ => return done(LookupState::Offline),
    }

    // "video628" → 628; older answers only have the camserv number
    let server = session
        .get("server_name")
        .and_then(serde_json::Value::as_str)
        .and_then(|name| jx::leading_int(name.trim_start_matches(|c: char| !c.is_ascii_digit())))
        .or_else(|| {
            let camserv = session.get("vidserver_id").or_else(|| user.get("camserv")).and_then(jx::int_lenient)?;
            Some(if camserv >= 500 { camserv - 500 } else { camserv })
        });
    let (Some(server), true) = (server, id != 0) else {
        return done(LookupState::Offline);
    };
    let phase = session.get("phase").and_then(serde_json::Value::as_str).unwrap_or("");
    done(LookupState::Public(edge_playlist_urls(server, id, phase)))
}

impl MyFreeCams {
    /// FFmpeg fails TLS verification on edgevideo.myfreecams.com on some
    /// machines, so the stream stays on the plugin's client.
    pub const INFO: SiteInfo =
        SiteInfo { allow_ffmpeg_network_fetch: false, ..site_info("MyFreeCams", "MFC", 0xFFFFFF) };

    pub fn new(username: &str, ctx: &SiteContext) -> Self {
        let timings = SiteTimings {
            sleep_on_offline: 10,
            sleep_on_rate_limit: 60,
            max_consecutive_errors: 100,
            ..Default::default()
        };
        Self { b: SiteBase::new(Self::INFO, timings, username, ctx), playlist_url: Mutex::new(String::new()) }
    }

    pub fn create(username: &str, ctx: &SiteContext) -> Box<dyn SitePlugin> {
        Plugin::boxed(Self::new(username, ctx))
    }
}

#[async_trait]
impl Site for MyFreeCams {
    fn base(&self) -> &SiteBase {
        &self.b
    }

    fn website_url(&self) -> String {
        format!("https://www.myfreecams.com/#{}", self.b.username())
    }

    async fn check_status(&self) -> Status {
        self.playlist_url.lock().clear();
        let candidates = match self.lookup().await {
            Some(Ok(urls)) => urls,
            Some(Err(status)) => return status,
            // The lookup API is unusable: fall back to the share page
            None => match self.share_page().await {
                Ok(urls) => urls,
                Err(status) => return status,
            },
        };

        let mut last = (0u16, String::new());
        for url in &candidates {
            let resp = self.b.http().get(url, 30).await;
            if resp.ok() {
                *self.playlist_url.lock() = url.clone();
                return Status::Public;
            }
            log_debug!(self.b, "Playlist HTTP {} {} for {}", resp.status, resp.error, url);
            last = (resp.status, resp.error);
        }
        // Private shows are known from `vstate`, so a model that got here
        // is in public chat and the playlist is what failed: that is not
        // "private" (the old URL made every live model look private).
        if last.0 == 0 {
            self.b.set_last_error(format!("Playlist connection error: {}", last.1), 0);
            return Status::ConnectionError;
        }
        self.b.set_last_error(format!("Playlist HTTP {}", last.0), last.0);
        Status::Offline
    }

    async fn get_stream(&self, sel: &ResolutionSelect) -> Option<StreamSource> {
        let url = self.playlist_url.lock().clone();
        if url.is_empty() {
            return None;
        }
        Some(self.b.select_resolution(&url, sel).await)
    }
}

impl MyFreeCams {
    /// Status through the `usernameLookup` API: the playlists to try
    /// for a model in public chat, a final status otherwise. `None` when
    /// the API gave no usable answer.
    async fn lookup(&self) -> Option<Result<Vec<String>, Status>> {
        let username = self.b.username();
        let url = format!("https://api-edge.myfreecams.com/usernameLookup/{}", sm_net::url_encode(&username));
        let resp = self.b.http().get(&url, 30).await;
        if resp.is_rate_limit() {
            self.b.set_last_error("Rate limited (429)", resp.status);
            return Some(Err(Status::RateLimit));
        }
        if !resp.ok() {
            log_debug!(self.b, "usernameLookup HTTP {} {}", resp.status, resp.error);
            return None;
        }
        let lookup = match jx::parse(&resp.body).and_then(|json| parse_lookup(&json)) {
            Ok(lookup) => lookup,
            Err(e) => {
                log_debug!(self.b, "usernameLookup parse error: {}", e);
                return None;
            }
        };
        self.b.set_last_api_response(resp.text());

        if lookup.id != 0 {
            self.b.set_room_id(&lookup.id.to_string());
        }
        if !lookup.username.is_empty() && lookup.username != username {
            log_info!(self.b, "Username case fix: {} \u{2192} {}", username, lookup.username);
            self.b.set_username(&lookup.username);
        }
        Some(match lookup.state {
            LookupState::NotExist => {
                self.b.set_last_error("User not found", resp.status);
                Err(Status::NotExist)
            }
            LookupState::Offline => Err(Status::Offline),
            LookupState::Private => Err(Status::Private),
            LookupState::Public(urls) => Ok(urls),
        })
    }

    /// The share page scrape the C++ build used. The page only has the
    /// campreview element for visitors who accepted the 18+ prompt, which
    /// the server reads from the presence of the `gw` cookie.
    async fn share_page(&self) -> Result<Vec<String>, Status> {
        let username = self.b.username();
        let req = sm_net::HttpRequest::get(format!(
            "https://share.myfreecams.com/{}",
            sm_net::url_encode(&username)
        ))
        .timeout(30)
        .cookies("gw=true");
        let resp = self.b.http().execute(&req).await;
        if resp.is_not_found() {
            self.b.set_last_error("Not found (404)", resp.status);
            return Err(Status::NotExist);
        }
        if !resp.ok() {
            log_warn!(self.b, "HTTP {} for {}", resp.status, username);
            self.b.set_last_error(format!("HTTP {}", resp.status), resp.status);
            return Err(Status::RateLimit);
        }

        let body = resp.text();
        // First 2 KB of the page for the diagnostics view
        let mut cut = body.len().min(2048);
        while !body.is_char_boundary(cut) {
            cut -= 1;
        }
        self.b.set_last_api_response(&body[..cut]);

        match parse_share_page(&body) {
            SharePage::NotExist => Err(Status::NotExist),
            SharePage::Offline => Err(Status::Offline),
            SharePage::Playlist(urls) => Ok(urls),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lookup_states() {
        use serde_json::json;
        let user = |sessions: serde_json::Value| {
            json!({"id": "0 0", "result": {"success": 1, "message": "user found",
                "user": {"id": 46979996, "username": "Lunabeya", "camserv": 1128, "sessions": sessions}}, "err": 0})
        };
        let public = parse_lookup(&user(json!([{"session_id": 1, "vstate": 0, "vidserver_id": 1128,
            "server_name": "video628", "server_type": "v", "phase": ""}])))
        .unwrap();
        assert_eq!(
            public,
            Lookup {
                state: LookupState::Public(vec![
                    "https://edgevideo.myfreecams.com/llhls/NxServer/628/ngrp:mfc_146979996.f4v_cmaf/playlist_cmaf.m3u8"
                        .to_string(),
                    "https://edgevideo.myfreecams.com/hls/NxServer/628/ngrp:mfc_146979996.f4v_mobile/playlist.m3u8"
                        .to_string(),
                ]),
                id: 46979996,
                username: "Lunabeya".to_string(),
            }
        );
        let phased = parse_lookup(&user(json!([{"vstate": 0, "vidserver_id": 1545, "phase": "a"}]))).unwrap();
        assert_eq!(
            phased.state,
            LookupState::Public(vec![
                "https://edgevideo.myfreecams.com/llhls/NxServer/1045/ngrp:mfc_a_146979996.f4v_cmaf/playlist_cmaf.m3u8"
                    .to_string(),
                "https://edgevideo.myfreecams.com/hls/NxServer/1045/ngrp:mfc_a_146979996.f4v_mobile/playlist.m3u8"
                    .to_string(),
            ])
        );
        assert_eq!(parse_lookup(&user(json!([{"vstate": 12, "server_name": "video1"}]))).unwrap().state, LookupState::Private);
        assert_eq!(parse_lookup(&user(json!([{"vstate": 90, "server_name": "video1"}]))).unwrap().state, LookupState::Offline);
        assert_eq!(parse_lookup(&user(json!([]))).unwrap().state, LookupState::Offline);

        let missing = json!({"id": "0 0", "result": {"success": 0, "message": "user not found"}, "err": 0});
        assert_eq!(parse_lookup(&missing).unwrap().state, LookupState::NotExist);
        let broken = json!({"result": null, "err": 2, "errmsg": "Method not found."});
        assert!(parse_lookup(&broken).is_err());
    }

    #[test]
    fn share_page_states() {
        assert_eq!(parse_share_page("<html>nothing</html>"), SharePage::NotExist);

        let track = r#"<img src="https://www.myfreecams.com/php/tracking.php?model_id=31337&x=1">"#;
        assert_eq!(parse_share_page(track), SharePage::Offline);

        let online = format!(
            r#"{track}<div class="campreview" data-cam-preview-model-id-value="31337" data-cam-preview-server-id-value="1234" data-cam-preview-is-wzobs-value="true"></div>"#
        );
        assert_eq!(
            parse_share_page(&online),
            SharePage::Playlist(vec![
                "https://edgevideo.myfreecams.com/llhls/NxServer/1234/ngrp:mfc_a_100031337.f4v_cmaf/playlist_cmaf.m3u8"
                    .to_string(),
                "https://previews.myfreecams.com/hls/NxServer/1234/ngrp:mfc_a_100031337.f4v_mobile_mhp1080_previewurl/playlist.m3u8"
                    .to_string(),
            ])
        );

        let no_server = format!(
            r#"{track}<div class='campreview' data-cam-preview-model-id-value="31337" data-cam-preview-server-id-value=""></div>"#
        );
        assert_eq!(parse_share_page(&no_server), SharePage::Offline);
        assert_eq!(
            build_playlist_urls("9", "5", "false"),
            [
                "https://edgevideo.myfreecams.com/llhls/NxServer/9/ngrp:mfc_100000005.f4v_cmaf/playlist_cmaf.m3u8",
                "https://previews.myfreecams.com/hls/NxServer/9/ngrp:mfc_100000005.f4v_mobile_mhp1080_previewurl/playlist.m3u8"
            ]
        );
        assert!(build_playlist_urls("9", "abc", "").is_empty());
    }
}
