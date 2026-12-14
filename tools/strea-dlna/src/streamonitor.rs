//! Talking to a running StreaMonitor: which files it is recording right now
//! (`GET /api/models`), and where its downloads go (`GET /api/config`, or its
//! `app_config.json` when the web API is not reachable).
//!
//! The API uses session tokens: `POST /api/auth/login {username,password}`
//! returns `{token}`, sent back as `Authorization: Bearer <token>`.

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::Value;

use crate::config::StreaMonitorConfig;

#[derive(Debug, Clone, PartialEq, Default)]
pub struct SmSettings {
    pub file: PathBuf,
    pub downloads_dir: Option<PathBuf>,
    pub web_port: Option<u16>,
    pub username: Option<String>,
    pub password: Option<String>,
}

/// Parse StreaMonitor's `app_config.json`. A relative `downloads_dir` is
/// relative to the file's directory (StreaMonitor runs with its exe dir as cwd).
pub fn parse_settings(json: &str, file: &Path) -> Option<SmSettings> {
    let v: Value = serde_json::from_str(json).ok()?;
    let s = |k: &str| v.get(k).and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string);
    let base = file.parent().unwrap_or(Path::new("."));
    Some(SmSettings {
        file: file.to_path_buf(),
        downloads_dir: s("downloads_dir").map(PathBuf::from).map(|d| if d.is_absolute() { d } else { base.join(d) }),
        web_port: v.get("web_port").and_then(Value::as_u64).and_then(|p| u16::try_from(p).ok()),
        username: s("web_username"),
        password: s("web_password"),
    })
}

/// Candidate locations of `app_config.json`: the configured file, then next to
/// this executable, its parent directories (the tools live in a sub-folder of
/// the StreaMonitor install) and the working directory.
pub fn settings_candidates(cfg: &StreaMonitorConfig) -> Vec<PathBuf> {
    let mut v = Vec::new();
    if let Some(f) = &cfg.settings_file {
        v.push(f.clone());
    }
    if let Ok(exe) = std::env::current_exe() {
        v.extend(exe.ancestors().skip(1).take(3).map(|d| d.join("app_config.json")));
    }
    v.push(PathBuf::from("app_config.json"));
    v
}

pub fn find_settings(cfg: &StreaMonitorConfig) -> Option<SmSettings> {
    settings_candidates(cfg).into_iter().find_map(|f| parse_settings(&std::fs::read_to_string(&f).ok()?, &f))
}

/// Files being written, from the `/api/models` array: bots with
/// `recording == true`; the recorder's own `recording_stats.currentFile` wins
/// over the bot-level `currentFile`.
pub fn recording_files(models: &Value) -> Vec<String> {
    let Some(arr) = models.as_array() else { return Vec::new() };
    let mut out: Vec<String> = arr
        .iter()
        .filter(|m| m.get("recording").and_then(Value::as_bool).unwrap_or(false))
        .filter_map(|m| {
            let stats = m.get("recording_stats").or_else(|| m.get("recordingStats"));
            stats
                .and_then(|s| s.get("currentFile"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .or_else(|| m.get("currentFile").and_then(Value::as_str).filter(|s| !s.is_empty()))
                .map(str::to_string)
        })
        .collect();
    out.sort();
    out.dedup();
    out
}

/// A recording in progress, as StreaMonitor describes it.
#[derive(Debug, Clone, PartialEq)]
pub struct Recording {
    pub file: String,
    pub username: String,
    pub site: String,
}

/// Like [`recording_files`], with the model and site of each file.
pub fn recordings(models: &Value) -> Vec<Recording> {
    let Some(arr) = models.as_array() else { return Vec::new() };
    let s = |m: &Value, k: &str| m.get(k).and_then(Value::as_str).unwrap_or("").to_string();
    arr.iter()
        .filter(|m| m.get("recording").and_then(Value::as_bool).unwrap_or(false))
        .filter_map(|m| {
            let file = recording_files(&Value::Array(vec![m.clone()])).pop()?;
            Some(Recording { file, username: s(m, "username"), site: s(m, "site") })
        })
        .collect()
}

#[derive(Debug, Clone, PartialEq)]
pub enum SmStatus {
    Disabled,
    Connecting,
    Connected { bots: usize, recording: usize },
    /// Nothing listens at a local address: no StreaMonitor on this PC.
    NotRunning,
    Error(String),
}

/// The poll error when the link points at this PC and nothing answers there.
pub const NOT_RUNNING: &str = "StreaMonitor is not running on this PC";

/// Does the URL name this machine (127.x, ::1, localhost)?
pub fn is_loopback_url(url: &str) -> bool {
    let rest = url.split_once("://").map_or(url, |(_, r)| r);
    let authority = rest.split('/').next().unwrap_or("");
    let host = match authority.strip_prefix('[') {
        Some(v6) => v6.split(']').next().unwrap_or(""),
        None => authority.split(':').next().unwrap_or(""),
    };
    host.eq_ignore_ascii_case("localhost") || host.parse::<std::net::IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

pub struct Client {
    base_url: String,
    username: String,
    password: String,
    token: Option<String>,
    agent: ureq::Agent,
}

impl Client {
    pub fn new(cfg: &StreaMonitorConfig) -> Client {
        Client {
            base_url: cfg.base_url.trim_end_matches('/').to_string(),
            username: cfg.username.clone(),
            password: cfg.password.clone(),
            token: None,
            agent: ureq::AgentBuilder::new().timeout(Duration::from_secs(4)).timeout_connect(Duration::from_secs(2)).build(),
        }
    }

    /// Same endpoint + credentials as `cfg`? (otherwise the client is rebuilt)
    pub fn matches(&self, cfg: &StreaMonitorConfig) -> bool {
        self.base_url == cfg.base_url.trim_end_matches('/') && self.username == cfg.username && self.password == cfg.password
    }

    fn transport(&self, t: ureq::Transport) -> String {
        if t.kind() == ureq::ErrorKind::ConnectionFailed && is_loopback_url(&self.base_url) {
            NOT_RUNNING.to_string()
        } else {
            format!("not reachable: {t}")
        }
    }

    fn login(&mut self) -> Result<(), String> {
        let resp = self
            .agent
            .post(&format!("{}/api/auth/login", self.base_url))
            .send_json(serde_json::json!({ "username": self.username, "password": self.password }))
            .map_err(|e| match e {
                ureq::Error::Status(401, _) => "login rejected (check username/password)".to_string(),
                ureq::Error::Status(c, _) => format!("login: HTTP {c}"),
                ureq::Error::Transport(t) => self.transport(t),
            })?;
        let v: Value = resp.into_json().map_err(|e| format!("login: {e}"))?;
        self.token = Some(v.get("token").and_then(Value::as_str).ok_or("login: no token in reply")?.to_string());
        Ok(())
    }

    fn get(&mut self, path: &str) -> Result<Value, String> {
        for attempt in 0..2 {
            if self.token.is_none() {
                self.login()?;
            }
            let token = self.token.clone().unwrap_or_default();
            match self.agent.get(&format!("{}{path}", self.base_url)).set("Authorization", &format!("Bearer {token}")).call() {
                Ok(r) => return r.into_json().map_err(|e| format!("{path}: {e}")),
                // token expired (StreaMonitor restarted): log in again once
                Err(ureq::Error::Status(401, _)) if attempt == 0 => self.token = None,
                Err(ureq::Error::Status(c, _)) => return Err(format!("{path}: HTTP {c}")),
                Err(ureq::Error::Transport(t)) => return Err(self.transport(t)),
            }
        }
        Err(format!("{path}: unauthorized"))
    }

    /// (number of bots, files being recorded)
    pub fn poll(&mut self) -> Result<(usize, Vec<Recording>), String> {
        let models = self.get("/api/models")?;
        Ok((models.as_array().map_or(0, Vec::len), recordings(&models)))
    }

    /// Latest preview frame of a bot (`GET /api/preview/{username}/{site}`, JPEG).
    pub fn preview(&mut self, username: &str, site: &str) -> Option<Vec<u8>> {
        use std::io::Read;
        if self.token.is_none() {
            self.login().ok()?;
        }
        let enc = |s: &str| crate::didl::escape_data_string(s);
        let url = format!("{}/api/preview/{}/{}", self.base_url, enc(username), enc(site));
        let resp = match self.agent.get(&url).set("Authorization", &format!("Bearer {}", self.token.as_deref().unwrap_or(""))).call() {
            Ok(r) => r,
            Err(ureq::Error::Status(401, _)) => {
                self.token = None;
                return None;
            }
            Err(_) => return None,
        };
        let mut bytes = Vec::new();
        resp.into_reader().take(8 * 1024 * 1024).read_to_end(&mut bytes).ok()?;
        bytes.starts_with(&[0xFF, 0xD8]).then_some(bytes)
    }

    pub fn downloads_dir(&mut self) -> Result<Option<String>, String> {
        let cfg = self.get("/api/config")?;
        Ok(cfg.get("downloadsDir").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_file() {
        let f = Path::new(r"D:\SM\app_config.json");
        let s = parse_settings(r#"{"downloads_dir":"downloads","web_port":5001,"web_username":"u","web_password":"p"}"#, f).unwrap();
        assert_eq!(s.downloads_dir, Some(PathBuf::from(r"D:\SM").join("downloads")));
        assert_eq!((s.web_port, s.username.as_deref(), s.password.as_deref()), (Some(5001), Some("u"), Some("p")));
        let abs = if cfg!(windows) { r"F:\Unsorted" } else { "/srv/unsorted" };
        let s = parse_settings(&serde_json::json!({ "downloads_dir": abs }).to_string(), f).unwrap();
        assert_eq!(s.downloads_dir, Some(PathBuf::from(abs)));
        assert_eq!(s.web_port, None);
        assert!(parse_settings("not json", f).is_none());
    }

    #[test]
    fn recording_files_from_models() {
        let models = serde_json::json!([
            { "username": "a", "recording": true, "currentFile": "", "recording_stats": { "currentFile": "downloads/a [SC]/a-1.mkv" } },
            { "username": "b", "recording": true, "currentFile": "F:\\dl\\b.mkv", "recording_stats": { "currentFile": "" } },
            { "username": "c", "recording": false, "currentFile": "F:\\dl\\old.mkv", "recording_stats": { "currentFile": "F:\\dl\\old.mkv" } },
            { "username": "d", "recording": true, "currentFile": "", "recording_stats": { "currentFile": "" } }
        ]);
        assert_eq!(recording_files(&models), vec!["F:\\dl\\b.mkv".to_string(), "downloads/a [SC]/a-1.mkv".to_string()]);
        assert!(recording_files(&serde_json::json!({ "error": "Authentication required" })).is_empty());
        let recs = recordings(&models);
        assert_eq!(recs.len(), 2);
        assert_eq!((recs[0].username.as_str(), recs[0].file.as_str()), ("a", "downloads/a [SC]/a-1.mkv"));
    }

    /// A tiny fake StreaMonitor: login, then /api/models and /api/config behind the token.
    #[test]
    fn client_logs_in_and_polls() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for mut s in listener.incoming().flatten() {
                let mut buf = vec![0u8; 8192];
                let mut n = 0;
                // read headers (+ body for the login POST)
                loop {
                    let r = s.read(&mut buf[n..]).unwrap_or(0);
                    n += r;
                    let text = String::from_utf8_lossy(&buf[..n]).to_string();
                    if r == 0 || (text.contains("\r\n\r\n") && (!text.starts_with("POST") || text.ends_with('}'))) {
                        break;
                    }
                }
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                let authed = req.contains("Bearer tok123") || req.contains("bearer tok123");
                let (code, body) = if req.starts_with("POST /api/auth/login") {
                    if req.contains(r#""password":"pw""#) { (200, r#"{"success":true,"token":"tok123"}"#) } else { (401, r#"{"error":"Invalid credentials"}"#) }
                } else if !authed {
                    (401, r#"{"error":"Authentication required"}"#)
                } else if req.starts_with("GET /api/models") {
                    (200, r#"[{"recording":true,"currentFile":"C:\\dl\\x.mkv","recording_stats":{"currentFile":"C:\\dl\\x.mkv"}},{"recording":false}]"#)
                } else {
                    (200, r#"{"downloadsDir":"C:\\dl","container":"mkv"}"#)
                };
                let _ = write!(s, "HTTP/1.1 {code} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
            }
        });
        let mut cfg = StreaMonitorConfig { base_url: format!("http://127.0.0.1:{port}/"), username: "admin".into(), password: "pw".into(), ..Default::default() };
        let mut c = Client::new(&cfg);
        assert!(c.matches(&cfg));
        assert_eq!(c.poll().unwrap(), (2, vec![Recording { file: r"C:\dl\x.mkv".into(), username: String::new(), site: String::new() }]));
        assert_eq!(c.downloads_dir().unwrap().as_deref(), Some(r"C:\dl"));
        cfg.password = "wrong".into();
        assert!(!c.matches(&cfg));
        let err = Client::new(&cfg).poll().unwrap_err();
        assert!(err.contains("login rejected"), "{err}");
    }

    #[test]
    fn nothing_listening_on_this_pc_is_not_running() {
        let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let cfg = StreaMonitorConfig { base_url: format!("http://127.0.0.1:{port}"), ..Default::default() };
        assert_eq!(Client::new(&cfg).poll().unwrap_err(), NOT_RUNNING);
    }

    #[test]
    fn loopback_urls() {
        for url in ["http://127.0.0.1:5000", "http://localhost:5000/", "http://[::1]:5000", "127.0.0.2:5000", "http://LOCALHOST"] {
            assert!(is_loopback_url(url), "{url}");
        }
        for url in ["http://192.168.10.1:5000", "http://laptop:5000", "http://[fe80::1]:5000", ""] {
            assert!(!is_loopback_url(url), "{url}");
        }
    }
}
