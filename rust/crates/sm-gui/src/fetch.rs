//! Default source of site preview images: a small blocking HTTP client.
//! It only ever runs on the tokio blocking pool (see `textures::Thumbs`).

use crate::ImageFetcher;
use std::io::Read;
use std::time::Duration;

/// Larger responses are not thumbnails.
pub const MAX_IMAGE_BYTES: u64 = 8 * 1024 * 1024;

pub struct HttpFetcher {
    agent: ureq::Agent,
}

impl HttpFetcher {
    pub fn new() -> Self {
        let agent = ureq::AgentBuilder::new()
            .timeout_connect(Duration::from_secs(6))
            .timeout(Duration::from_secs(15))
            .redirects(4)
            .user_agent("Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36")
            .build();
        Self { agent }
    }
}

impl ImageFetcher for HttpFetcher {
    fn fetch(&self, url: &str) -> anyhow::Result<Vec<u8>> {
        let resp = self.agent.get(url).set("Accept", "image/avif,image/webp,image/*,*/*;q=0.8").call()?;
        let mut buf = Vec::new();
        resp.into_reader().take(MAX_IMAGE_BYTES + 1).read_to_end(&mut buf)?;
        anyhow::ensure!(buf.len() as u64 <= MAX_IMAGE_BYTES, "image larger than {MAX_IMAGE_BYTES} bytes");
        anyhow::ensure!(!buf.is_empty(), "empty response");
        Ok(buf)
    }
}

/// Used in dry runs without an explicit fetcher: never touches the network.
pub struct NoFetcher;

impl ImageFetcher for NoFetcher {
    fn fetch(&self, _url: &str) -> anyhow::Result<Vec<u8>> {
        anyhow::bail!("network access is disabled")
    }
}

/// Make a site's preview URL fetchable: `//host/x` becomes https, anything
/// that is not http(s) is rejected.
pub fn normalize_url(url: &str) -> Option<String> {
    let url = url.trim();
    if let Some(rest) = url.strip_prefix("//") {
        return (!rest.is_empty()).then(|| format!("https://{rest}"));
    }
    let lower = url.get(..8).unwrap_or(url).to_ascii_lowercase();
    (lower.starts_with("https://") || lower.starts_with("http://")).then(|| url.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn urls_are_normalized_and_filtered() {
        assert_eq!(normalize_url(" //cdn.example/a.jpg ").as_deref(), Some("https://cdn.example/a.jpg"));
        assert_eq!(normalize_url("HTTPS://x/y").as_deref(), Some("HTTPS://x/y"));
        assert_eq!(normalize_url("http://x/y").as_deref(), Some("http://x/y"));
        assert_eq!(normalize_url("file:///c:/x.jpg"), None);
        assert_eq!(normalize_url("javascript:alert(1)"), None);
        assert_eq!(normalize_url(""), None);
        assert_eq!(normalize_url("//"), None);
    }

    /// One-shot HTTP server on the loopback interface.
    fn serve(status: &'static str, body: Vec<u8>) -> String {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            if let Ok((mut s, _)) = listener.accept() {
                let mut req = [0u8; 2048];
                let _ = s.read(&mut req);
                let head = format!("HTTP/1.1 {status}\r\nContent-Type: image/jpeg\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
                let _ = s.write_all(head.as_bytes());
                let _ = s.write_all(&body);
            }
        });
        format!("http://{addr}/thumb.jpg")
    }

    #[test]
    fn http_fetcher_downloads_and_reports_errors() {
        let body: Vec<u8> = (0..5000u32).map(|i| (i % 251) as u8).collect();
        let f = HttpFetcher::new();
        assert_eq!(f.fetch(&serve("200 OK", body.clone())).unwrap(), body);
        assert!(f.fetch(&serve("404 Not Found", b"nope".to_vec())).is_err(), "HTTP errors are errors");
        assert!(f.fetch(&serve("200 OK", Vec::new())).is_err(), "empty bodies are errors");
        assert!(NoFetcher.fetch("http://127.0.0.1:9/").is_err());
    }
}
