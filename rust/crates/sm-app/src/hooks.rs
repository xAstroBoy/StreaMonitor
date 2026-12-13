//! Calls to the outside world on events: webhooks and user commands.
//!
//! Nothing here runs on a bot's task. Notices go into a queue and one
//! worker delivers them in order.

use async_trait::async_trait;
use parking_lot::Mutex;
use sm_core::config::SharedConfig;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;

/// Time limit for one webhook request.
pub const WEBHOOK_TIMEOUT: Duration = Duration::from_secs(10);
/// Time limit for one notification command.
pub const NOTIFY_COMMAND_TIMEOUT: Duration = Duration::from_secs(60);

/// The two ways out: an HTTP POST and a child process. Tests replace it.
#[async_trait]
pub trait Outside: Send + Sync + 'static {
    /// POST `body` as JSON. Ok for any 2xx answer.
    async fn post_json(&self, url: &str, body: &serde_json::Value) -> Result<(), String>;
    /// Run `argv[0]` with the remaining arguments and wait for it. Ok when
    /// it exits with code 0.
    async fn run(&self, argv: &[String]) -> Result<(), String>;
}

/// Real HTTP and real processes.
pub struct RealOutside {
    http: reqwest::Client,
}

impl RealOutside {
    pub fn new() -> Self {
        let http = reqwest::Client::builder()
            .timeout(WEBHOOK_TIMEOUT)
            .user_agent(concat!("StreaMonitor/", env!("CARGO_PKG_VERSION")))
            .build()
            .unwrap_or_default();
        Self { http }
    }
}

impl Default for RealOutside {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl Outside for RealOutside {
    async fn post_json(&self, url: &str, body: &serde_json::Value) -> Result<(), String> {
        let res = self
            .http
            .post(url)
            .header("Content-Type", "application/json")
            .body(body.to_string())
            .send()
            .await
            .map_err(|e| e.without_url().to_string())?;
        if res.status().is_success() {
            Ok(())
        } else {
            Err(format!("HTTP {}", res.status().as_u16()))
        }
    }

    async fn run(&self, argv: &[String]) -> Result<(), String> {
        let Some((program, args)) = argv.split_first() else { return Err("empty command".into()) };
        let mut cmd = tokio::process::Command::new(program);
        cmd.args(args).stdin(std::process::Stdio::null()).kill_on_drop(true);
        #[cfg(windows)]
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        let status = cmd.status().await.map_err(|e| format!("cannot start {program}: {e}"))?;
        if status.success() {
            Ok(())
        } else {
            Err(match status.code() {
                Some(code) => format!("{program} exited with code {code}"),
                None => format!("{program} was terminated"),
            })
        }
    }
}

// ── Command and URL templates ─────────────────────────────────────

/// Split a command line into arguments: blanks separate, double or single
/// quotes keep blanks together. There is no escape character, so Windows
/// paths can be written as they are.
pub fn split_command(line: &str) -> Vec<String> {
    let mut args = Vec::new();
    let mut current = String::new();
    let mut in_arg = false;
    let mut quote: Option<char> = None;
    for c in line.chars() {
        match quote {
            Some(q) if c == q => quote = None,
            Some(_) => current.push(c),
            None if c == '"' || c == '\'' => {
                quote = Some(c);
                in_arg = true;
            }
            None if c.is_whitespace() => {
                if in_arg {
                    args.push(std::mem::take(&mut current));
                    in_arg = false;
                }
            }
            None => {
                current.push(c);
                in_arg = true;
            }
        }
    }
    if in_arg {
        args.push(current);
    }
    args
}

/// Replace `{name}` placeholders. Unknown names are left as they are.
pub fn fill(template: &str, values: &[(&str, &str)]) -> String {
    let mut out = template.to_owned();
    for (name, value) in values {
        out = out.replace(&format!("{{{name}}}"), value);
    }
    out
}

/// Turn a command template into the argument list to run. The template is
/// split first and filled afterwards: a value with blanks or quotes in it
/// is always exactly one argument, and no shell ever sees it.
pub fn command_argv(template: &str, values: &[(&str, &str)]) -> Vec<String> {
    split_command(template).iter().map(|arg| fill(arg, values)).collect()
}

/// Percent-encode a value for use inside a URL.
pub fn url_encode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for b in value.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

// ── Notifications ─────────────────────────────────────────────────

/// One event to tell the hooks about.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Notice {
    /// One of `sm_core::config::NOTIFY_EVENTS`.
    pub event: &'static str,
    /// Site name, e.g. "Chaturbate".
    pub site: String,
    pub username: String,
    /// Status label, e.g. "Public".
    pub status: String,
    /// Recording file, for the recording events; empty otherwise.
    pub file: String,
    /// Unix time in seconds.
    pub ts: i64,
}

impl Notice {
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "event": self.event,
            "site": self.site,
            "username": self.username,
            "status": self.status,
            "file": self.file,
            "ts": self.ts,
        })
    }

    fn values(&self) -> [(&'static str, String); 6] {
        [
            ("event", self.event.to_owned()),
            ("site", self.site.clone()),
            ("username", self.username.clone()),
            ("status", self.status.clone()),
            ("file", self.file.clone()),
            ("ts", self.ts.to_string()),
        ]
    }
}

/// Delivers notices to the hooks in the settings, in order, one at a time.
pub struct Notifier {
    config: Arc<SharedConfig>,
    outside: Arc<dyn Outside>,
    tx: mpsc::UnboundedSender<Notice>,
    /// The queue's other end, until the worker is started.
    rx: Mutex<Option<mpsc::UnboundedReceiver<Notice>>>,
}

impl Notifier {
    pub fn new(config: Arc<SharedConfig>, outside: Arc<dyn Outside>) -> Arc<Self> {
        let (tx, rx) = mpsc::unbounded_channel();
        Arc::new(Self { config, outside, tx, rx: Mutex::new(Some(rx)) })
    }

    /// Queue a notice. Returns at once; does nothing when no hook wants
    /// the event.
    pub fn send(self: &Arc<Self>, notice: Notice) {
        if !self.config.read().notifications.iter().any(|h| h.wants(notice.event)) {
            return;
        }
        // The worker starts with the first notice, on the runtime in use
        let pending = self.rx.lock().take();
        if let Some(mut rx) = pending {
            let Ok(runtime) = tokio::runtime::Handle::try_current() else {
                *self.rx.lock() = Some(rx);
                return;
            };
            let me = self.clone();
            runtime.spawn(async move {
                while let Some(notice) = rx.recv().await {
                    me.deliver(&notice).await;
                }
            });
        }
        let _ = self.tx.send(notice);
    }

    async fn deliver(&self, notice: &Notice) {
        let hooks: Vec<_> =
            self.config.read().notifications.iter().filter(|h| h.wants(notice.event)).cloned().collect();
        let values = notice.values();
        for hook in hooks {
            if !hook.url.is_empty() {
                let encoded: Vec<(&str, String)> = values.iter().map(|(k, v)| (*k, url_encode(v))).collect();
                let refs: Vec<(&str, &str)> = encoded.iter().map(|(k, v)| (*k, v.as_str())).collect();
                let url = fill(&hook.url, &refs);
                let body = notice.to_json();
                let call = self.outside.post_json(&url, &body);
                match tokio::time::timeout(WEBHOOK_TIMEOUT, call).await {
                    Ok(Ok(())) => tracing::debug!("Notification '{}' sent for {}", notice.event, notice.username),
                    Ok(Err(e)) => tracing::warn!("Notification webhook failed ({}): {e}", notice.event),
                    Err(_) => tracing::warn!("Notification webhook timed out ({})", notice.event),
                }
            }
            if !hook.command.is_empty() {
                let refs: Vec<(&str, &str)> = values.iter().map(|(k, v)| (*k, v.as_str())).collect();
                let argv = command_argv(&hook.command, &refs);
                match tokio::time::timeout(NOTIFY_COMMAND_TIMEOUT, self.outside.run(&argv)).await {
                    Ok(Ok(())) => {}
                    Ok(Err(e)) => tracing::warn!("Notification command failed ({}): {e}", notice.event),
                    Err(_) => tracing::warn!("Notification command timed out ({})", notice.event),
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_splitting() {
        assert_eq!(split_command("tool a b"), vec!["tool", "a", "b"]);
        assert_eq!(split_command("  tool   a  "), vec!["tool", "a"]);
        assert_eq!(
            split_command(r#""C:\Program Files\x\tool.exe" --in "{file}" 'two words' """#),
            vec![r"C:\Program Files\x\tool.exe", "--in", "{file}", "two words", ""]
        );
        assert_eq!(split_command("pre\"fix ed\"post"), vec!["prefix edpost"]);
        assert!(split_command("   ").is_empty());
    }

    #[test]
    fn values_never_become_extra_arguments() {
        let nasty = r#"a b" & del /q * ; $(rm -rf ~) 'x"#;
        let argv = command_argv("tool --user {username} \"{file}\" {unknown}", &[("username", nasty), ("file", "D:\\rec dir\\1.mkv")]);
        assert_eq!(argv, vec!["tool", "--user", nasty, "D:\\rec dir\\1.mkv", "{unknown}"]);
    }

    #[test]
    fn url_values_are_encoded() {
        assert_eq!(url_encode("a b&c=d/é"), "a%20b%26c%3Dd%2F%C3%A9");
        assert_eq!(url_encode("Az09-_.~"), "Az09-_.~");
    }

    #[test]
    fn notice_json_shape() {
        let n = Notice {
            event: "record_start",
            site: "Chaturbate".into(),
            username: "alice".into(),
            status: "Public".into(),
            file: "D:\\dl\\1.mkv".into(),
            ts: 1_800_000_000,
        };
        let j = n.to_json();
        let mut keys: Vec<&str> = j.as_object().unwrap().keys().map(String::as_str).collect();
        keys.sort();
        assert_eq!(keys, vec!["event", "file", "site", "status", "ts", "username"]);
        assert_eq!(j["event"], "record_start");
        assert_eq!(j["file"], "D:\\dl\\1.mkv");
        assert_eq!(j["ts"], 1_800_000_000i64);
    }

    /// The real transport against a local socket: method, content type and
    /// body of the request, and how an error answer is reported.
    #[tokio::test]
    async fn real_webhook_post() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let mut requests = Vec::new();
            for answer in ["HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n", "HTTP/1.1 500 Oops\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"] {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = Vec::new();
                let mut chunk = [0u8; 2048];
                loop {
                    let n = sock.read(&mut chunk).await.unwrap();
                    buf.extend_from_slice(&chunk[..n]);
                    let text = String::from_utf8_lossy(&buf).into_owned();
                    if let Some((head, body)) = text.split_once("\r\n\r\n") {
                        let len: usize = head
                            .lines()
                            .find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length:").map(|v| v.trim().parse().unwrap()))
                            .unwrap_or(0);
                        if body.len() >= len {
                            break;
                        }
                    }
                    if n == 0 {
                        break;
                    }
                }
                sock.write_all(answer.as_bytes()).await.unwrap();
                let _ = sock.shutdown().await;
                requests.push(String::from_utf8_lossy(&buf).into_owned());
            }
            requests
        });

        let outside = RealOutside::new();
        let body = serde_json::json!({"event": "online", "username": "alice"});
        let url = format!("http://127.0.0.1:{port}/hook?x=1");
        assert_eq!(outside.post_json(&url, &body).await, Ok(()));
        assert_eq!(outside.post_json(&url, &body).await, Err("HTTP 500".to_owned()));

        let requests = server.await.unwrap();
        let first = requests[0].to_ascii_lowercase();
        assert!(first.starts_with("post /hook?x=1 http/1.1\r\n"), "{first}");
        assert!(first.contains("content-type: application/json\r\n"));
        assert!(requests[0].ends_with(r#"{"event":"online","username":"alice"}"#));
    }

    #[tokio::test]
    async fn real_command_exit_codes() {
        let outside = RealOutside::new();
        let (ok, fail): (Vec<String>, Vec<String>) = if cfg!(windows) {
            (
                vec!["cmd".into(), "/C".into(), "exit 0".into()],
                vec!["cmd".into(), "/C".into(), "exit 3".into()],
            )
        } else {
            (vec!["true".into()], vec!["sh".into(), "-c".into(), "exit 3".into()])
        };
        assert_eq!(outside.run(&ok).await, Ok(()));
        assert_eq!(outside.run(&fail).await, Err(format!("{} exited with code 3", fail[0])));
        assert!(outside.run(&["no-such-program-zzz".to_owned()]).await.unwrap_err().starts_with("cannot start"));
        assert_eq!(outside.run(&[]).await, Err("empty command".to_owned()));
    }
}
