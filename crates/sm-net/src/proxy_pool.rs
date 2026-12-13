//! Proxy pool with round-robin selection and health tracking
//! (port of src/net/proxy_pool.{h,cpp}).

use parking_lot::Mutex;
use sm_core::config::{AppConfig, ProxyEntry, ProxyType};
use std::time::{Duration, Instant};

pub fn proxy_type_to_str(t: ProxyType) -> &'static str {
    match t {
        ProxyType::Http => "http",
        ProxyType::Https => "https",
        ProxyType::Socks4 => "socks4",
        ProxyType::Socks4a => "socks4a",
        ProxyType::Socks5 => "socks5",
        ProxyType::Socks5h => "socks5h",
        ProxyType::None => "none",
    }
}

pub fn parse_proxy_type(s: &str) -> ProxyType {
    match s {
        "http" => ProxyType::Http,
        "https" => ProxyType::Https,
        "socks4" => ProxyType::Socks4,
        "socks4a" => ProxyType::Socks4a,
        "socks5" => ProxyType::Socks5,
        "socks5h" => ProxyType::Socks5h,
        _ => ProxyType::None,
    }
}

/// A configured proxy plus its (unpersisted) health counters.
#[derive(Debug, Clone)]
pub struct PooledProxy {
    pub entry: ProxyEntry,
    pub failure_count: u32,
    pub success_count: u32,
    pub last_used: Option<Instant>,
    pub last_failure: Option<Instant>,
    pub disabled_until: Option<Instant>,
}

impl PooledProxy {
    pub fn new(entry: ProxyEntry) -> Self {
        Self {
            entry,
            failure_count: 0,
            success_count: 0,
            last_used: None,
            last_failure: None,
            disabled_until: None,
        }
    }

    pub fn is_temporarily_disabled(&self) -> bool {
        self.disabled_at(Instant::now())
    }

    fn disabled_at(&self, now: Instant) -> bool {
        self.disabled_until.is_some_and(|t| t > now)
    }

    fn usable_at(&self, now: Instant) -> bool {
        self.entry.enabled && !self.disabled_at(now)
    }
}

struct PoolState {
    proxies: Vec<PooledProxy>,
    current_index: usize,
    max_failures_before_disable: u32,
    disable_duration: Duration,
    auto_disable: bool,
}

/// Round-robin proxy pool. Failing proxies are parked for a while.
pub struct ProxyPool {
    state: Mutex<PoolState>,
}

impl Default for ProxyPool {
    fn default() -> Self {
        Self::new()
    }
}

impl ProxyPool {
    pub fn new() -> Self {
        Self {
            state: Mutex::new(PoolState {
                proxies: Vec::new(),
                current_index: 0,
                max_failures_before_disable: 5,
                disable_duration: Duration::from_secs(60),
                auto_disable: true,
            }),
        }
    }

    /// Pool with the proxies and health settings from the app config.
    pub fn from_config(cfg: &AppConfig) -> Self {
        let pool = Self::new();
        pool.configure(cfg);
        pool
    }

    /// Replace the proxies and health settings from the app config.
    pub fn configure(&self, cfg: &AppConfig) {
        self.set_proxies(cfg.proxies.clone());
        self.set_max_failures_before_disable(cfg.proxy_max_failures.max(0) as u32);
        self.set_disable_duration_sec(cfg.proxy_disable_sec.max(0) as u64);
        self.set_auto_disable(cfg.proxy_auto_disable);
    }

    pub fn set_proxies(&self, proxies: Vec<ProxyEntry>) {
        let mut s = self.state.lock();
        s.proxies = proxies.into_iter().map(PooledProxy::new).collect();
        s.current_index = 0;
    }

    /// Add a proxy unless one with the same URL exists.
    pub fn add_proxy(&self, proxy: ProxyEntry) {
        let mut s = self.state.lock();
        if s.proxies.iter().any(|p| p.entry.url == proxy.url) {
            return;
        }
        s.proxies.push(PooledProxy::new(proxy));
    }

    pub fn remove_proxy(&self, url: &str) {
        let mut s = self.state.lock();
        s.proxies.retain(|p| p.entry.url != url);
        if s.current_index >= s.proxies.len() {
            s.current_index = 0;
        }
    }

    pub fn clear(&self) {
        let mut s = self.state.lock();
        s.proxies.clear();
        s.current_index = 0;
    }

    /// Next enabled, not temporarily disabled proxy (round-robin).
    pub fn get_next(&self) -> Option<ProxyEntry> {
        let mut s = self.state.lock();
        let len = s.proxies.len();
        let now = Instant::now();
        for _ in 0..len {
            let idx = s.current_index;
            s.current_index = (idx + 1) % len;
            let proxy = &mut s.proxies[idx];
            if proxy.usable_at(now) {
                proxy.last_used = Some(now);
                return Some(proxy.entry.clone());
            }
        }
        None
    }

    pub fn get_by_index(&self, index: usize) -> Option<ProxyEntry> {
        self.state.lock().proxies.get(index).map(|p| p.entry.clone())
    }

    pub fn report_success(&self, proxy_url: &str) {
        let mut s = self.state.lock();
        if let Some(p) = s.proxies.iter_mut().find(|p| p.entry.url == proxy_url) {
            p.success_count += 1;
            p.failure_count = 0;
            p.disabled_until = None;
        }
    }

    pub fn report_failure(&self, proxy_url: &str) {
        let mut s = self.state.lock();
        let (auto, max, dur) = (s.auto_disable, s.max_failures_before_disable, s.disable_duration);
        if let Some(p) = s.proxies.iter_mut().find(|p| p.entry.url == proxy_url) {
            let now = Instant::now();
            p.failure_count += 1;
            p.last_failure = Some(now);
            if auto && p.failure_count >= max {
                p.disabled_until = Some(now + dur);
            }
        }
    }

    /// Re-enable every temporarily disabled proxy.
    pub fn reset_health(&self) {
        for p in &mut self.state.lock().proxies {
            p.failure_count = 0;
            p.disabled_until = None;
        }
    }

    pub fn get_all(&self) -> Vec<PooledProxy> {
        self.state.lock().proxies.clone()
    }

    pub fn len(&self) -> usize {
        self.state.lock().proxies.len()
    }

    pub fn is_empty(&self) -> bool {
        self.state.lock().proxies.is_empty()
    }

    pub fn has_healthy_proxy(&self) -> bool {
        let now = Instant::now();
        self.state.lock().proxies.iter().any(|p| p.usable_at(now))
    }

    pub fn set_max_failures_before_disable(&self, n: u32) {
        self.state.lock().max_failures_before_disable = n;
    }
    pub fn set_disable_duration_sec(&self, sec: u64) {
        self.state.lock().disable_duration = Duration::from_secs(sec);
    }
    pub fn set_auto_disable(&self, enable: bool) {
        self.state.lock().auto_disable = enable;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(url: &str) -> ProxyEntry {
        ProxyEntry { url: url.into(), ..Default::default() }
    }

    #[test]
    fn round_robin_skips_disabled() {
        let pool = ProxyPool::new();
        let mut b = entry("b");
        b.enabled = false;
        pool.set_proxies(vec![entry("a"), b, entry("c")]);
        let got: Vec<_> = (0..4).filter_map(|_| pool.get_next()).map(|p| p.url).collect();
        assert_eq!(got, ["a", "c", "a", "c"]);
    }

    #[test]
    fn failures_disable_and_success_restores() {
        let pool = ProxyPool::new();
        pool.set_proxies(vec![entry("a"), entry("b")]);
        pool.set_max_failures_before_disable(2);
        pool.report_failure("a");
        assert_eq!(pool.get_next().map(|p| p.url).as_deref(), Some("a"));
        pool.report_failure("a");
        assert!(pool.get_all()[0].is_temporarily_disabled());
        for _ in 0..3 {
            assert_eq!(pool.get_next().map(|p| p.url).as_deref(), Some("b"));
        }
        pool.report_success("a");
        assert!(!pool.get_all()[0].is_temporarily_disabled());
        assert_eq!(pool.get_all()[0].failure_count, 0);

        pool.report_failure("b");
        pool.report_failure("b");
        pool.report_failure("a");
        pool.report_failure("a");
        assert!(!pool.has_healthy_proxy());
        assert!(pool.get_next().is_none());
        pool.reset_health();
        assert!(pool.has_healthy_proxy());
    }

    #[test]
    fn add_remove() {
        let pool = ProxyPool::new();
        pool.add_proxy(entry("a"));
        pool.add_proxy(entry("a"));
        assert_eq!(pool.len(), 1);
        pool.remove_proxy("a");
        assert!(pool.is_empty());
        assert!(pool.get_next().is_none());
        assert_eq!(parse_proxy_type("socks5h"), ProxyType::Socks5h);
        assert_eq!(proxy_type_to_str(ProxyType::Socks4a), "socks4a");
        assert_eq!(parse_proxy_type("bogus"), ProxyType::None);
    }
}
