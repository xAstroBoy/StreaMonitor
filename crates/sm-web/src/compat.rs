//! JSON shapes of the C++ web API, so clients written for it (the old
//! Next.js dashboard, the browser extension, scripts) keep working.
//!
//! The REST model list uses the old field set (`status` as a label,
//! `statusCode`, `site`, `recording_stats`, ...) and adds the new fields.
//! Settings are readable and writable under both the app_config.json keys
//! (snake_case) and the old camelCase names.

use serde_json::{json, Map, Value};
use sm_core::{BotState, Gender, Status};

/// Labels of the C++ `statusToString`.
pub fn status_label(s: Status) -> &'static str {
    match s {
        Status::Unknown => "Unknown",
        Status::NotRunning => "Paused",
        Status::Error => "Error",
        Status::ConnectionError => "Connection Error",
        Status::Restricted => "Restricted",
        Status::Online => "Online",
        Status::Public => "Public",
        Status::NotExist => "Not Found",
        Status::Private => "Private",
        Status::Offline => "Offline",
        Status::LongOffline => "Long Offline",
        Status::Deleted => "Deleted",
        Status::RateLimit => "Rate Limited",
        Status::Cloudflare => "Cloudflare",
    }
}

pub fn gender_label(g: Gender) -> &'static str {
    match g {
        Gender::Unknown => "Unknown",
        Gender::Female => "Female",
        Gender::Male => "Male",
        Gender::Couple => "Couple",
        Gender::TransWoman => "Trans Woman",
        Gender::TransMan => "Trans Man",
        Gender::Trans => "Trans",
        Gender::FemaleCouple => "Female Couple",
        Gender::MaleCouple => "Male Couple",
    }
}

/// One model as `GET /api/models` of the C++ server returned it, plus
/// the new fields (`id`, `previewVersion`, `lastStatusChangeMs`, ...).
pub fn legacy_bot(b: &BotState) -> Value {
    let mut m = match serde_json::to_value(b) {
        Ok(Value::Object(m)) => m,
        _ => Map::new(),
    };
    let since = ((chrono::Utc::now().timestamp_millis() - b.last_status_change_ms) / 1000).max(0);
    m.insert("site".into(), json!(b.site_name));
    m.insert("status".into(), json!(status_label(b.status)));
    m.insert("statusCode".into(), json!(b.status as i32));
    m.insert("prevStatus".into(), json!(status_label(b.prev_status)));
    m.insert("gender".into(), json!(gender_label(b.gender)));
    m.insert("genderCode".into(), json!(b.gender as i32));
    m.insert("timeSinceStatusChange".into(), json!(since));
    // BotState has no start time; the time in the current status is the
    // closest value there is.
    m.insert("uptimeSeconds".into(), json!(since));
    if let Some(stats) = m.get("recordingStats").cloned() {
        m.insert("recording_stats".into(), stats);
    }
    Value::Object(m)
}

fn snake_to_camel(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut up = false;
    for c in s.chars() {
        if c == '_' {
            up = true;
        } else if up {
            out.extend(c.to_uppercase());
            up = false;
        } else {
            out.push(c);
        }
    }
    out
}

fn camel_to_snake(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 4);
    for c in s.chars() {
        if c.is_ascii_uppercase() {
            out.push('_');
            out.push(c.to_ascii_lowercase());
        } else {
            out.push(c);
        }
    }
    out
}

/// Old names that are not a plain case conversion: (old, new).
const SPECIAL: &[(&str, &str)] = &[
    ("wantedResolution", "resolution"),
    ("chunkSizeMB", "chunk_size_mb"),
    ("stripchatCookiesSet", "stripchat_cookies_set"),
];

/// Names older clients send that are only read, never written back: the
/// recorder tuning object was called after the tool it used to drive.
const READ_ONLY_ALIASES: &[(&str, &str)] = &[("ffmpegTuning", "recorder"), ("ffmpeg", "recorder")];

const ENCODERS: &[&str] = &["copy", "x265", "x264", "nvenc_hevc", "nvenc_h264"];

/// Adds the camelCase names to a serialized `AppConfig`.
pub fn add_legacy_config_keys(cfg: &mut Map<String, Value>) {
    let mut extra = Map::new();
    for (k, v) in cfg.iter() {
        match SPECIAL.iter().find(|(_, new)| new == k) {
            Some((old, _)) => extra.insert(old.to_string(), v.clone()),
            None if k.contains('_') => extra.insert(snake_to_camel(k), v.clone()),
            None => None,
        };
    }
    let count = cfg.get("proxies").and_then(Value::as_array).map(|a| a.len()).unwrap_or(0);
    extra.insert("proxyCount".into(), json!(count));
    for (k, v) in extra {
        cfg.entry(k).or_insert(v);
    }
}

/// Turns a settings patch that may use the old names into one with the
/// app_config.json keys.
pub fn normalize_config_patch(patch: Map<String, Value>) -> Map<String, Value> {
    let mut out = Map::new();
    for (k, mut v) in patch {
        let key = match SPECIAL.iter().chain(READ_ONLY_ALIASES).find(|(old, _)| *old == k) {
            Some((_, new)) => new.to_string(),
            None if k.chars().any(|c| c.is_ascii_uppercase()) => camel_to_snake(&k),
            None => k,
        };
        match key.as_str() {
            "recorder" => {
                if let Value::Object(o) = v {
                    v = Value::Object(o.into_iter().map(|(k, v)| (camel_to_snake(&k), v)).collect());
                }
            }
            "encoding" => {
                // the old API sent the encoder as its enum index
                if let Some(n) = v.get("encoder").and_then(Value::as_u64) {
                    v["encoder"] = json!(ENCODERS.get(n as usize).copied().unwrap_or("copy"));
                }
            }
            "proxies" => {
                if let Value::Array(a) = v {
                    v = Value::Array(a.into_iter().map(|p| if p.is_string() { json!({ "url": p }) } else { p }).collect());
                }
            }
            _ => {}
        }
        out.insert(key, v);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names() {
        assert_eq!(snake_to_camel("min_free_disk_percent"), "minFreeDiskPercent");
        assert_eq!(camel_to_snake("minFreeDiskPercent"), "min_free_disk_percent");
    }

    #[test]
    fn patch() {
        let p = json!({ "wantedResolution": 720, "chunkSizeMB": 100, "debug": true, "ffmpegTuning": { "maxRestarts": 3 },
            "encoding": { "encoder": 1 }, "proxies": ["http://a"], "downloads_dir": "x" });
        let n = normalize_config_patch(p.as_object().unwrap().clone());
        assert_eq!(n["resolution"], 720);
        assert_eq!(n["chunk_size_mb"], 100);
        assert_eq!(n["recorder"]["max_restarts"], 3);
        assert_eq!(n["encoding"]["encoder"], "x265");
        assert_eq!(n["proxies"][0]["url"], "http://a");
        assert_eq!(n["downloads_dir"], "x");
        let n = normalize_config_patch(json!({ "ffmpeg": { "rw_timeout_sec": 4 } }).as_object().unwrap().clone());
        assert_eq!(n["recorder"]["rw_timeout_sec"], 4);
    }
}
