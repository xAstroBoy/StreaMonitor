//! StripChat "Mouflon" key extraction and playlist decryption
//! (port of src/net/mouflon.{h,cpp}).
//!
//! - fetch the Doppio player JS from the MMP CDN
//! - extract pkey/pdkey pairs (v2.1.3, v2.1.1, legacy layouts)
//! - decrypt Mouflon-obfuscated HLS playlists (SHA-256 keyed XOR)
//! - rewrite media-hls URLs to the direct b-hls CDN with auth params

use crate::http_client::HttpClient;
use base64::Engine;
use once_cell::sync::Lazy;
use parking_lot::Mutex;
use regex::Regex;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;

const MOUFLON_NEEDLE: &str = "#EXT-X-MOUFLON:";
const MOUFLON_FILE_ATTR: &str = "#EXT-X-MOUFLON:FILE:";
const MOUFLON_URI_ATTR: &str = "#EXT-X-MOUFLON:URI:";
const MOUFLON_FILENAME: &str = "media.mp4";
const CACHE_FILE: &str = "stripchat_mouflon_keys.json";

/// Marker of the advert playlist the CDN serves when keys are missing
/// or expired.
pub const MOUFLON_ADVERT_TAG: &str = "#EXT-X-MOUFLON-ADVERT";

/// Scheme and key pair of a Mouflon playlist.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MouflonInfo {
    /// "v1" or "v2"
    pub psch: String,
    /// public key
    pub pkey: String,
    /// decryption key
    pub pdkey: String,
}

impl MouflonInfo {
    /// Keys carried as `psch` / `pkey` / `pdkey` query parameters.
    pub fn from_url(url: &str) -> Self {
        let q = |name| crate::m3u8::query_param(url, name).unwrap_or_default();
        Self { psch: q("psch"), pkey: q("pkey"), pdkey: q("pdkey") }
    }
}

struct KeyState {
    /// pkey → pdkey
    keys: BTreeMap<String, String>,
    initialized: bool,
    /// Kept for on-demand `"pkey:pdkey"` lookups.
    doppio_js: String,
}

/// Process-wide Mouflon key store.
pub struct MouflonKeys {
    state: Mutex<KeyState>,
    /// Serialises initialize()/reinitialize(); the network fetch runs
    /// under this lock only, never under `state`.
    init_lock: tokio::sync::Mutex<()>,
    cache_path: Option<PathBuf>,
}

static GLOBAL: Lazy<MouflonKeys> = Lazy::new(|| {
    let path = std::env::current_dir().map(|d| d.join(CACHE_FILE)).ok();
    MouflonKeys::new(path)
});

impl MouflonKeys {
    /// The shared instance (key cache in the working directory).
    pub fn global() -> &'static MouflonKeys {
        &GLOBAL
    }

    /// Key store with the built-in fallback keys plus those cached at
    /// `cache_path` (None = no persistence).
    pub fn new(cache_path: Option<PathBuf>) -> Self {
        let mut keys = BTreeMap::new();
        for (k, v) in [
            ("Zeechoej4aleeshi", "ubahjae7goPoodi6"),
            ("Zokee2OhPh9kugh4", "Quean4cai9boJa5a"),
            ("Ook7quaiNgiyuhai", "EQueeGh2kaewa3ch"),
            // player v2.7.2
            ("Fq6m2TO2ZeBkRPm9", "xb6di1NF9EFXHUwb"),
            // player v2.8.3
            ("1Dzcc6OjP73LKbtI", "Y64UVwX5RrIWnOLp"),
        ] {
            keys.insert(k.to_string(), v.to_string());
        }
        let this = Self {
            state: Mutex::new(KeyState { keys, initialized: false, doppio_js: String::new() }),
            init_lock: tokio::sync::Mutex::new(()),
            cache_path,
        };
        this.load_from_cache();
        this
    }

    // ── Public API ──────────────────────────────────────────────────

    /// Fetch static config → main.js → Doppio JS and extract keys. Runs
    /// once; later calls return immediately.
    pub async fn initialize(&self, http: &HttpClient) {
        let _guard = self.init_lock.lock().await;
        if self.state.lock().initialized {
            return;
        }
        tracing::info!("[Mouflon] Initializing key extraction...");
        let js = fetch_doppio_js(http).await;
        let mut s = self.state.lock();
        match js {
            Some(js) => {
                s.doppio_js = js;
                parse_keys(&mut s);
                self.save_to_cache(&s.keys);
                tracing::info!("[Mouflon] Keys extracted successfully ({} keys)", s.keys.len());
            }
            None => tracing::warn!(
                "[Mouflon] Failed to fetch Doppio JS — using cached/default keys ({} keys)",
                s.keys.len()
            ),
        }
        s.initialized = true;
    }

    /// Force a re-fetch. Existing keys stay usable while it runs.
    pub async fn reinitialize(&self, http: &HttpClient) {
        let _guard = self.init_lock.lock().await;
        tracing::info!("[Mouflon] Re-initializing key extraction...");
        let js = fetch_doppio_js(http).await;
        let mut s = self.state.lock();
        match js {
            Some(js) => {
                s.doppio_js = js;
                parse_keys(&mut s);
                self.save_to_cache(&s.keys);
                tracing::info!("[Mouflon] Keys re-extracted successfully ({} keys)", s.keys.len());
            }
            None => tracing::warn!(
                "[Mouflon] Re-fetch failed — keeping existing keys ({} keys)",
                s.keys.len()
            ),
        }
        s.initialized = true;
    }

    pub fn is_initialized(&self) -> bool {
        self.state.lock().initialized
    }

    pub fn has_keys(&self) -> bool {
        !self.state.lock().keys.is_empty()
    }

    pub fn keys(&self) -> BTreeMap<String, String> {
        self.state.lock().keys.clone()
    }

    /// Add a pkey → pdkey pair and persist the cache.
    pub fn add_key(&self, pkey: &str, pdkey: &str) {
        let mut s = self.state.lock();
        s.keys.insert(pkey.to_string(), pdkey.to_string());
        self.save_to_cache(&s.keys);
        tracing::info!("[Mouflon] Added key: {} → {} ({} keys total)", pkey, pdkey, s.keys.len());
    }

    /// Remove a key and persist the cache.
    pub fn remove_key(&self, pkey: &str) {
        let mut s = self.state.lock();
        if s.keys.remove(pkey).is_some() {
            self.save_to_cache(&s.keys);
            tracing::info!("[Mouflon] Removed key: {} ({} keys remaining)", pkey, s.keys.len());
        }
    }

    /// Merge a JSON object `{pkey: pdkey}` fetched from `url` (opt-in
    /// setting). Only pkeys that are not known yet are added: entries the
    /// user edited or added stay as they are. Returns how many were added.
    pub async fn merge_from_url(&self, http: &HttpClient, url: &str) -> Result<usize, String> {
        let resp = http.get(url, 20).await;
        if !resp.ok() {
            return Err(http_failure("key list", &resp));
        }
        let pairs = parse_key_map(&resp.text())?;
        let added = self.merge_new(pairs);
        tracing::info!("[Mouflon] Key list from URL: {added} new keys");
        Ok(added)
    }

    /// Add the pairs whose pkey is not known yet; persist when any was.
    pub fn merge_new(&self, pairs: impl IntoIterator<Item = (String, String)>) -> usize {
        let mut s = self.state.lock();
        let mut added = 0;
        for (pkey, pdkey) in pairs {
            if let std::collections::btree_map::Entry::Vacant(slot) = s.keys.entry(pkey) {
                slot.insert(pdkey);
                added += 1;
            }
        }
        if added > 0 {
            self.save_to_cache(&s.keys);
        }
        added
    }

    /// pdkey for a pkey: known keys first, then a `"pkey:pdkey"` string
    /// in the Doppio JS.
    pub fn dec_key(&self, pkey: &str) -> Option<String> {
        let mut s = self.state.lock();
        if let Some(k) = s.keys.get(pkey) {
            return Some(k.clone());
        }
        if s.doppio_js.is_empty() {
            return None;
        }
        let pattern = format!("\"{pkey}:");
        let start = s.doppio_js.find(&pattern)? + pattern.len();
        let end = s.doppio_js[start..].find('"')? + start;
        let key = s.doppio_js[start..end].to_string();
        s.keys.insert(pkey.to_string(), key.clone());
        Some(key)
    }

    /// psch/pkey/pdkey from a playlist's `#EXT-X-MOUFLON:` lines (the
    /// first line whose pkey we can decrypt). Empty when none match.
    pub fn extract_from_playlist(&self, m3u8: &str) -> MouflonInfo {
        for (idx, _) in m3u8.match_indices(MOUFLON_NEEDLE) {
            let rest = &m3u8[idx..];
            let line = rest.split('\n').next().unwrap_or(rest).trim_end_matches('\r');
            // "#EXT-X-MOUFLON:PSCH:v2:<pkey>" → [tag, attr, psch, pkey, ...]
            let parts: Vec<&str> = line.split(':').collect();
            if parts.len() >= 4 {
                if let Some(pdkey) = self.dec_key(parts[3]) {
                    return MouflonInfo {
                        psch: parts[2].to_string(),
                        pkey: parts[3].to_string(),
                        pdkey,
                    };
                }
            }
        }
        MouflonInfo::default()
    }

    /// First pkey a playlist announces, whether or not we hold its pdkey.
    pub fn announced_pkey(m3u8: &str) -> Option<(String, String)> {
        m3u8.match_indices(MOUFLON_NEEDLE).find_map(|(idx, _)| {
            let rest = &m3u8[idx..];
            let line = rest.split('\n').next().unwrap_or(rest).trim_end_matches('\r');
            let parts: Vec<&str> = line.split(':').collect();
            (parts.len() >= 4 && parts[1] == "PSCH")
                .then(|| (parts[2].to_string(), parts[3].to_string()))
        })
    }

    /// Decode a Mouflon playlist; content without Mouflon data is
    /// returned unchanged.
    pub fn decode_playlist(&self, content: &str) -> String {
        self.decode_playlist_with(content, &MouflonInfo::default())
    }

    /// Like [`decode_playlist`](Self::decode_playlist), with keys to use
    /// when the content has no `#EXT-X-MOUFLON:` key line of its own
    /// (media playlists: the keys are only in the master).
    pub fn decode_playlist_with(&self, content: &str, fallback: &MouflonInfo) -> String {
        let mut info = self.extract_from_playlist(content);
        if info.pdkey.is_empty() && !fallback.pdkey.is_empty() {
            tracing::debug!(
                "[Mouflon] No keys in content, using fallback (psch={}, pkey={})",
                fallback.psch,
                fallback.pkey
            );
            info = fallback.clone();
        }
        if info.pdkey.is_empty() {
            return content.to_string();
        }
        decode_with_key(content, &info.psch, &info.pdkey).unwrap_or_else(|| content.to_string())
    }

    /// Rewrite a variant URL to the direct CDN with auth keys.
    ///
    /// `https://media-hls.doppiocdn.com/b-hls-25/189420462/189420462.m3u8`
    /// → `https://b-hls-25.doppiocdn.live/hls/189420462/189420462.m3u8?psch=v2&pkey=X&pdkey=Y`
    pub fn rewrite_variant_url(url: &str, psch: &str, pkey: &str, pdkey: &str) -> String {
        static MEDIA_HLS_RE: Lazy<Regex> = Lazy::new(|| {
            Regex::new(r"^https://media-hls\.doppiocdn\.\w+/(b-hls-\d+)/([^/]+)/(.+)$")
                .expect("static regex")
        });
        if let Some(m) = MEDIA_HLS_RE.captures(url) {
            let filename = m[3].split('?').next().unwrap_or(&m[3]);
            return format!(
                "https://{}.doppiocdn.live/hls/{}/{}?psch={psch}&pkey={pkey}&pdkey={pdkey}",
                &m[1], &m[2], filename
            );
        }
        // Not the expected shape: just append the keys.
        if !url.contains("pkey=") || !url.contains("pdkey=") {
            let sep = if url.contains('?') { '&' } else { '?' };
            return format!("{url}{sep}psch={psch}&pkey={pkey}&pdkey={pdkey}");
        }
        url.to_string()
    }

    // ── Key cache ───────────────────────────────────────────────────

    fn load_from_cache(&self) {
        let Some(path) = &self.cache_path else { return };
        let Ok(text) = std::fs::read_to_string(path) else { return };
        match serde_json::from_str::<serde_json::Value>(&text) {
            Ok(serde_json::Value::Object(map)) => {
                let mut s = self.state.lock();
                let mut n = 0;
                for (k, v) in map {
                    if let serde_json::Value::String(v) = v {
                        s.keys.insert(k, v);
                        n += 1;
                    }
                }
                tracing::debug!("[Mouflon] Loaded {n} keys from cache");
            }
            Ok(_) => tracing::warn!(
                "[Mouflon] Key cache {} is not a JSON object and was ignored",
                path.display()
            ),
            Err(e) => tracing::warn!(
                "[Mouflon] Key cache {} is corrupt and was ignored: {e}",
                path.display()
            ),
        }
    }

    fn save_to_cache(&self, keys: &BTreeMap<String, String>) {
        let Some(path) = &self.cache_path else { return };
        let result = serde_json::to_string_pretty(keys)
            .map_err(|e| e.to_string())
            .and_then(|text| std::fs::write(path, text).map_err(|e| e.to_string()));
        match result {
            Ok(()) => tracing::debug!("[Mouflon] Saved {} keys to cache", keys.len()),
            Err(e) => tracing::debug!("[Mouflon] Cache save failed: {e}"),
        }
    }
}

/// `{pkey: pdkey}` JSON object → pairs (non-string values are skipped).
pub fn parse_key_map(text: &str) -> Result<Vec<(String, String)>, String> {
    match serde_json::from_str::<serde_json::Value>(text) {
        Ok(serde_json::Value::Object(map)) => Ok(map
            .into_iter()
            .filter_map(|(k, v)| Some((k, v.as_str()?.to_string())))
            .filter(|(k, v)| !k.is_empty() && !v.is_empty())
            .collect()),
        Ok(_) => Err("key list is not a JSON object".into()),
        Err(e) => Err(format!("key list is not valid JSON: {e}")),
    }
}

/// The CDN's promo clip instead of the stream: a playlist tagged
/// `#EXT-X-MOUFLON-ADVERT` or pointing into `/cpa/` (any version).
pub fn is_cpa_advert(body: &str) -> bool {
    body.contains(MOUFLON_ADVERT_TAG) || body.contains("/cpa/")
}

// ── Playlist decoding ───────────────────────────────────────────────

/// Decode with an explicit scheme and pdkey. None for an unknown scheme.
pub fn decode_with_key(content: &str, psch: &str, pdkey: &str) -> Option<String> {
    let hash = Sha256::digest(pdkey.as_bytes());
    let lines: Vec<&str> = content.lines().map(|l| l.trim_end_matches('\r')).collect();
    let mut decoded: Vec<String> = Vec::with_capacity(lines.len());

    match psch {
        // v1: "#EXT-X-MOUFLON:FILE:<b64>" names the following media.mp4
        "v1" => {
            let mut last_decoded = String::new();
            for line in &lines {
                if let Some(encrypted) = line.strip_prefix(MOUFLON_FILE_ATTR) {
                    let data = base64_decode(encrypted);
                    last_decoded = String::from_utf8_lossy(&xor(&data, &hash)).into_owned();
                } else if !last_decoded.is_empty() && line.contains(MOUFLON_FILENAME) {
                    decoded.push(line.replacen(MOUFLON_FILENAME, &last_decoded, 1));
                    last_decoded.clear();
                } else {
                    decoded.push((*line).to_string());
                }
            }
        }
        // v2: "#EXT-X-MOUFLON:URI:<url>" replaces the following media.mp4
        "v2" => {
            let mut i = 0;
            while i < lines.len() {
                let line = lines[i];

                // A placeholder that no URI line consumed.
                if line == MOUFLON_FILENAME {
                    i += 1;
                    continue;
                }

                // The init segment URI is a plain CDN name, not encrypted;
                // pass it through unless it is the placeholder itself.
                if line.contains("#EXT-X-MAP:URI") {
                    if line.contains("\"media.mp4\"") {
                        tracing::debug!("[Mouflon] v2 skipping EXT-X-MAP with placeholder URI: {line}");
                    } else {
                        decoded.push(line.to_string());
                    }
                    i += 1;
                    continue;
                }

                if let Some(uri_value) = line.strip_prefix(MOUFLON_URI_ATTR) {
                    decoded.push(decode_v2_uri(uri_value, &hash));
                    // Always consume the following placeholder line.
                    i += 1;
                    if i < lines.len() && lines[i].contains(MOUFLON_FILENAME) {
                        i += 1;
                    }
                    continue;
                }

                decoded.push(line.to_string());
                i += 1;
            }
        }
        _ => return None,
    }

    Some(decoded.join("\n"))
}

/// `<prefix>_<reversed b64 of xored name>_<timestamp>.mp4` →
/// `<prefix>_<name>_<timestamp>.mp4`. Anything unparsable is kept as is.
fn decode_v2_uri(uri_value: &str, hash: &[u8]) -> String {
    let parsed = (|| {
        if !uri_value.contains(".mp4") {
            return None;
        }
        let (without_ts, timestamp) = uri_value.rsplit_once('_').filter(|(a, _)| !a.is_empty())?;
        let (before_enc, encrypted) = without_ts.rsplit_once('_').filter(|(a, _)| !a.is_empty())?;
        Some((before_enc, encrypted, timestamp))
    })();
    let Some((before_enc, encrypted, timestamp)) = parsed else {
        tracing::debug!("[Mouflon] v2 could not parse URI: {uri_value}");
        return uri_value.to_string();
    };

    let reversed: String = encrypted.chars().rev().collect();
    let plain = xor(&base64_decode(&reversed), hash);
    // The decrypted part must be printable ASCII.
    if !plain.is_empty() && plain.iter().all(|c| (0x20..=0x7E).contains(c)) {
        format!("{before_enc}_{}_{timestamp}", String::from_utf8_lossy(&plain))
    } else {
        tracing::debug!("[Mouflon] v2 decrypt produced non-ASCII for segment, using original URI");
        uri_value.to_string()
    }
}

// ── Doppio JS fetch ─────────────────────────────────────────────────

async fn fetch_doppio_js(http: &HttpClient) -> Option<String> {
    const MAX_RETRIES: u64 = 3;
    for attempt in 1..=MAX_RETRIES {
        if attempt > 1 {
            tracing::info!("[Mouflon] Retrying in {attempt}s (attempt {attempt}/{MAX_RETRIES})...");
            if !http.sleep(Duration::from_secs(attempt)).await {
                return None;
            }
        }
        match fetch_doppio_js_once(http).await {
            Ok(js) => return Some(js),
            Err(e) => tracing::warn!("[Mouflon] {e}"),
        }
    }
    tracing::warn!("[Mouflon] All {MAX_RETRIES} fetch attempts failed");
    None
}

fn http_failure(what: &str, resp: &crate::http_client::HttpResponse) -> String {
    format!(
        "{what} fetch failed: HTTP {} ({})",
        resp.status,
        if resp.error.is_empty() { "no details" } else { &resp.error }
    )
}

/// `playerModuleExternalLoading.mmpVersion` from a config document. The
/// feature map has been published as `static.featuresV2` (static config),
/// as `featureSettings` (Feb 2026 rename) and as `features` (feature
/// config).
pub fn mmp_version_from_config(json: &serde_json::Value) -> Option<String> {
    let root = json.get("static").unwrap_or(json);
    ["featuresV2", "featureSettings", "features"]
        .iter()
        .filter_map(|key| root.get(*key))
        .find_map(|features| {
            features.get("playerModuleExternalLoading")?.get("mmpVersion")?.as_str()
        })
        .filter(|v| !v.is_empty())
        .map(str::to_string)
}

/// `"mmpVersion":"v2.16.1"` in the state embedded in a site page.
pub fn mmp_version_from_html(html: &str) -> Option<String> {
    static VERSION_RE: Lazy<Regex> = Lazy::new(|| {
        Regex::new(r#""mmpVersion"\s*:\s*"(v?[0-9][0-9A-Za-z.\-]*)""#).expect("static regex")
    });
    VERSION_RE.captures(html).map(|m| m[1].to_string())
}

/// Version of the player module the site loads right now. The static
/// config stopped carrying it (Dec 2026); the feature config and the
/// state embedded in the home page still do.
async fn fetch_mmp_version(http: &HttpClient) -> Result<String, String> {
    const CONFIG_URLS: [&str; 2] = [
        "https://hu.stripchat.com/api/front/v3/config/static",
        "https://stripchat.com/api/front/features",
    ];
    let mut failures = Vec::new();
    for url in CONFIG_URLS {
        let resp = http.get(url, 15).await;
        if !resp.ok() {
            failures.push(http_failure(url, &resp));
            continue;
        }
        match resp.json() {
            Ok(json) => match mmp_version_from_config(&json) {
                Some(version) => return Ok(version),
                None => failures.push(format!("no mmpVersion in {url}")),
            },
            Err(e) => failures.push(format!("{url}: {e}")),
        }
    }

    let resp = http.get("https://stripchat.com/", 20).await;
    if resp.ok() {
        if let Some(version) = mmp_version_from_html(&resp.text()) {
            return Ok(version);
        }
        failures.push("no mmpVersion in the home page".to_string());
    } else {
        failures.push(http_failure("home page", &resp));
    }
    Err(format!("Could not find the player version: {}", failures.join("; ")))
}

async fn fetch_doppio_js_once(http: &HttpClient) -> Result<String, String> {
    // Step 1: MMP version
    let mmp_version = fetch_mmp_version(http).await?;
    let mmp_base = format!("https://mmp.doppiocdn.com/player/mmp/{mmp_version}");
    tracing::debug!("[Mouflon] MMP base: {mmp_base}");

    // Step 2: main.js
    let resp = http.get(&format!("{mmp_base}/main.js"), 15).await;
    if !resp.ok() {
        return Err(http_failure("main.js", &resp));
    }
    let main_js = resp.text();

    // Step 3: Doppio chunk names
    let names = find_doppio_js_names(&main_js);
    if names.is_empty() {
        return Err("Could not find Doppio JS file in main.js".to_string());
    }
    tracing::debug!("[Mouflon] Doppio JS: {}", names.join(", "));

    // Step 4: Doppio JS (all chunks of the wrapper, concatenated)
    let mut js = String::new();
    for name in &names {
        let resp = http.get(&format!("{mmp_base}/{name}"), 15).await;
        if !resp.ok() {
            return Err(http_failure("Doppio JS", &resp));
        }
        js.push_str(&resp.text());
        js.push('\n');
    }
    Ok(js)
}

/// File names of every chunk the player loads for the Doppio wrapper.
/// Newer players (v2.16) split it over several webpack chunks:
/// `Promise.all([r.e(650),r.e(328),r.e(671)]).then(()=>r(4671))).DoppioWrapper`.
pub fn find_doppio_js_names(main_js: &str) -> Vec<String> {
    static ALL_RE: Lazy<Regex> = Lazy::new(|| {
        Regex::new(
            r"Promise\.all\(\[((?:\w+\.e\(\d+\),?)+)\]\)\.then\(\(\)=>\w+\(\d+\)\)\)\.DoppioWrapper",
        )
        .expect("static regex")
    });
    static ID_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r"\.e\((\d+)\)").expect("static regex"));
    static MAP_RE: Lazy<Regex> = Lazy::new(|| {
        Regex::new(r#"\w+\.u=\w+=>"chunk-"\+\{([^}]+)\}\[\w+\]\+"\.js""#).expect("static regex")
    });

    if let (Some(all), Some(map)) = (ALL_RE.captures(main_js), MAP_RE.captures(main_js)) {
        let hashes: BTreeMap<&str, String> = map[1]
            .split(',')
            .filter_map(|entry| {
                let (id, hash) = entry.split_once(':')?;
                let hash: String = hash.chars().filter(|c| *c != '"' && *c != '\'').collect();
                Some((id.trim(), hash.trim().to_string()))
            })
            .collect();
        let names: Vec<String> = ID_RE
            .captures_iter(&all[1])
            .filter_map(|id| hashes.get(&id[1]).map(|hash| format!("chunk-{hash}.js")))
            .collect();
        if !names.is_empty() {
            return names;
        }
    }
    find_doppio_js_name(main_js).into_iter().collect()
}

/// File name of the Doppio chunk referenced by the player's main.js.
pub fn find_doppio_js_name(main_js: &str) -> Option<String> {
    static REQUIRE_RE: Lazy<Regex> = Lazy::new(|| {
        Regex::new(r#"require\(["']\./(Doppio[^"']+\.js)["']\)"#).expect("static regex")
    });
    // webpack: n.e(184)]).then(n.bind(n,123))).DoppioWrapper
    static CHUNK_RE: Lazy<Regex> = Lazy::new(|| {
        Regex::new(r"n\.e\((\d+)\)\]\)\.then\(n\.bind\(n,\d+\)\)\)\.DoppioWrapper")
            .expect("static regex")
    });
    static CHUNK_HASH_RE: Lazy<Regex> = Lazy::new(|| {
        Regex::new(r#"n\.u=e=>"chunk-"\+\{([^}]+)\}\[e\]\+"\.js""#).expect("static regex")
    });
    static INDEX_RE: Lazy<Regex> =
        Lazy::new(|| Regex::new(r#"([0-9]+):"Doppio""#).expect("static regex"));

    if let Some(m) = REQUIRE_RE.captures(main_js) {
        return Some(m[1].to_string());
    }
    if let Some(m) = CHUNK_RE.captures(main_js) {
        let chunk_id = &m[1];
        let mapping = CHUNK_HASH_RE.captures(main_js)?;
        // 149:"hash1",184:"hash2",...
        return mapping[1].split(',').find_map(|entry| {
            let (cid, hash) = entry.split_once(':')?;
            (cid.trim() == chunk_id).then(|| {
                let hash: String = hash.chars().filter(|c| *c != '"' && *c != '\'').collect();
                format!("chunk-{}.js", hash.trim())
            })
        });
    }
    if let Some(m) = INDEX_RE.captures(main_js) {
        let idx = regex::escape(&m[1]);
        let patterns = [
            format!(r#"{idx}:\\"([a-zA-Z0-9]{{20}})\\""#),
            format!(r#"{idx}:"([a-zA-Z0-9]{{20}})""#),
            format!(r#""{idx}":"([a-zA-Z0-9]{{20}})""#),
        ];
        return patterns.iter().find_map(|pat| {
            let re = Regex::new(pat).ok()?;
            re.captures(main_js).map(|hm| format!("chunk-Doppio-{}.js", &hm[1]))
        });
    }
    None
}

// ── Key parsing ─────────────────────────────────────────────────────

fn parse_keys(s: &mut KeyState) {
    if s.doppio_js.is_empty() {
        return;
    }
    type Extractor = fn(&str) -> Option<(String, String)>;
    let extractors: [(&str, Extractor); 3] = [
        ("v2.1.3", extract_keys_v213),
        ("v2.1.1", extract_keys_v211),
        ("legacy", extract_keys_legacy),
    ];
    // Extraction only adds pkeys that are not known yet: a pair from the
    // user's key file or the defaults is never replaced by what a regex
    // found in an obfuscated player (which carries decoy values).
    for (label, extract) in extractors {
        if let Some((pkey, pdkey)) = extract(&s.doppio_js) {
            tracing::info!("[Mouflon] Extracted {label} keys: pkey={pkey}, pdkey={pdkey}");
            keep_or_insert(&mut s.keys, pkey, pdkey);
            return;
        }
    }
    // Fallback: plain "pkey:pdkey" strings
    for (pkey, pdkey) in parse_legacy_key_pairs(&s.doppio_js) {
        keep_or_insert(&mut s.keys, pkey, pdkey);
    }
}

fn keep_or_insert(keys: &mut BTreeMap<String, String>, pkey: String, pdkey: String) {
    match keys.get(&pkey) {
        Some(known) if *known != pdkey => {
            tracing::debug!("[Mouflon] Keeping the known pdkey for {pkey} (extraction found another)")
        }
        Some(_) => {}
        None => {
            keys.insert(pkey, pdkey);
        }
    }
}

static IIFE_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"\}\((\d+(?:,\d+)+)\)").expect("static regex"));

fn parse_args(list: &str) -> Option<Vec<i64>> {
    list.split(',').map(|a| a.parse::<i64>().ok()).collect()
}

/// Up to `max` bytes of `js` from `start`, cut on a char boundary.
fn chunk_at(js: &str, start: usize, max: usize) -> &str {
    let mut end = (start + max).min(js.len());
    while !js.is_char_boundary(end) {
        end -= 1;
    }
    &js[start..end]
}

/// All IIFE argument lists; None when one has an out-of-range number
/// (the C++ treats that as a failed extraction).
fn find_iifes(chunk: &str) -> Option<Vec<Vec<i64>>> {
    IIFE_RE.captures_iter(chunk).map(|m| parse_args(&m[1])).collect()
}

/// v2.1.3 layout (`const Jn=`).
pub fn extract_keys_v213(js: &str) -> Option<(String, String)> {
    let start = js.find("const Jn=")?;
    let chunk = chunk_at(js, start, 3000);
    let iifes = find_iifes(chunk)?;

    // First IIFE (10-16 args, first arg 40-50) → pkey part 1
    let pkey_part1 = iifes
        .iter()
        .find(|a| (10..=16).contains(&a.len()) && (40..=50).contains(&a[0]))
        .map(|a| decode_iife(a, 38))
        .unwrap_or_default();
    // 36918..toString(36) → "shi"
    let pkey_part2 = if chunk.contains("36918") { to_base36(36918) } else { String::new() };

    // pdkey part 1: a hex literal, else a large decimal
    static HEX_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r"0x([0-9a-fA-F]+)").expect("static regex"));
    static LARGE_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r"\b(\d{12,16})\b").expect("static regex"));
    let pdkey_part1 = match HEX_RE.captures(chunk) {
        Some(m) => to_base36(i64::from_str_radix(&m[1], 16).ok()?),
        None => {
            let mut found = String::new();
            for m in LARGE_RE.captures_iter(chunk) {
                let n = m[1].parse::<i64>().ok()?;
                if n > 100_000_000_000 {
                    found = to_base36(n);
                    break;
                }
            }
            found
        }
    };
    // 32 → "w" shifted by -39 → 'P'
    let pdkey_part2 = if chunk.contains("32") { shift_chars(&to_base36(32), -39) } else { String::new() };
    // 24..toString(36) → 'o'
    let pdkey_part3 = if chunk.contains("24") { to_base36(24) } else { String::new() };
    // Second IIFE (18-22 args, first arg 40-45) → first 4 chars
    let pdkey_part4 = iifes
        .iter()
        .find(|a| (18..=22).contains(&a.len()) && (40..=45).contains(&a[0]))
        .map(|a| decode_iife(a, 39))
        .filter(|d| d.chars().count() >= 4)
        .map(|d| d.chars().take(4).collect::<String>())
        .unwrap_or_default();

    let pkey = format!("{pkey_part1}{pkey_part2}");
    let pdkey = format!("{pdkey_part1}{pdkey_part2}{pdkey_part3}{pdkey_part4}");
    (pkey.len() >= 12 && pdkey.len() >= 12).then_some((pkey, pdkey))
}

/// v2.1.1 layout (`const ss=`).
pub fn extract_keys_v211(js: &str) -> Option<(String, String)> {
    let start = js.find("const ss=(").or_else(|| js.find("const ss="))?;
    let chunk = chunk_at(js, start, 10000);

    // Numbers used in toString(36) calls
    static NUM1_RE: Lazy<Regex> =
        Lazy::new(|| Regex::new(r"(\d+)\.\.toString\(36\)").expect("static regex"));
    static NUM2_RE: Lazy<Regex> =
        Lazy::new(|| Regex::new(r"(\d+)\[[A-Za-z]+\([^)]+\)\]\(36\)").expect("static regex"));
    let mut numbers: BTreeMap<i64, String> = BTreeMap::new();
    for re in [&*NUM1_RE, &*NUM2_RE] {
        for m in re.captures_iter(chunk) {
            let n = m[1].parse::<i64>().ok()?;
            numbers.insert(n, to_base36(n));
        }
    }

    let iifes: Vec<Vec<i64>> = find_iifes(chunk_at(chunk, 0, 5000))?
        .into_iter()
        .filter(|a| (2..=15).contains(&a.len()))
        .collect();

    let number = |n: i64| numbers.get(&n).cloned().unwrap_or_default();
    let lower_iife = |len: usize, lo: i64, hi: i64, offset: i64| -> String {
        iifes
            .iter()
            .filter(|a| a.len() == len && (lo..=hi).contains(&a[0]))
            .map(|a| decode_iife(a, offset))
            .find(|d| !d.is_empty() && d.chars().all(|c| c.is_ascii_lowercase()))
            .unwrap_or_default()
    };

    // pkey
    let p1 = if numbers.contains_key(&16) { shift_chars(&to_base36(16), -13) } else { String::new() };
    let p2 = numbers
        .iter()
        .find(|(n, _)| **n > 1_000_000_000_000)
        .map(|(_, s)| s.clone())
        .unwrap_or_default();
    let p3 = lower_iife(4, 30, 40, 11);
    let p4 = number(690102);
    // pdkey
    let p5 = number(39286);
    let p6 = lower_iife(5, 60, 65, 10);
    let p7 = number(9672);
    let p8 = if numbers.contains_key(&32) { shift_chars(&to_base36(32), -39) } else { String::new() };
    let p9 = number(888);
    let p10 = lower_iife(3, 40, 50, 39);
    let p11 = number(6);

    let pkey = format!("{p1}{p2}{p3}{p4}");
    let pdkey = format!("{p5}{p6}{p7}{p8}{p9}{p10}{p11}");
    (pkey.len() >= 12 && pdkey.len() >= 12).then_some((pkey, pdkey))
}

/// Legacy layout (`const ns=`).
pub fn extract_keys_legacy(js: &str) -> Option<(String, String)> {
    if !js.contains("const ns=") {
        return None;
    }
    static IIFE1_RE: Lazy<Regex> =
        Lazy::new(|| Regex::new(r"\}\((\d+(?:,\d+){8,12})\)").expect("static regex"));
    static IIFE2_RE: Lazy<Regex> =
        Lazy::new(|| Regex::new(r"\}\((\d{2},\d{3},\d{3})\)").expect("static regex"));
    let args1 = parse_args(&IIFE1_RE.captures(js)?[1])?;
    let args2 = parse_args(&IIFE2_RE.captures(js)?[1])?;

    let p1 = shift_chars(&to_base36(16), -13);
    let p2 = to_base36(0x531f77594da7d);
    let p3 = to_base36(18676);
    let p4 = decode_iife(&args1, 26);
    let p5 = to_base36(662856);
    let p6 = shift_chars(&to_base36(32), -39);
    let p7 = to_base36(31981);
    let p8 = decode_iife(&args2, 56);

    let key_string = format!("{p1}{p2}{p3}{p4}{p5}{p6}{p7}{p8}");
    let (pkey, pdkey) = key_string.split_once(':')?;
    (pkey.len() >= 8 && pdkey.len() >= 8).then(|| (pkey.to_string(), pdkey.to_string()))
}

/// Plain `"pkey:pdkey"` string literals.
pub fn parse_legacy_key_pairs(js: &str) -> Vec<(String, String)> {
    static PAIR_RE: Lazy<Regex> =
        Lazy::new(|| Regex::new(r#""(\w{8,24}):(\w{8,24})""#).expect("static regex"));
    PAIR_RE.captures_iter(js).map(|m| (m[1].to_string(), m[2].to_string())).collect()
}

// ── Crypto / encoding helpers ───────────────────────────────────────

/// Lenient base64: padding is optional and URL-safe characters are
/// accepted. Undecodable input yields no bytes.
fn base64_decode(input: &str) -> Vec<u8> {
    use base64::engine::{general_purpose, DecodePaddingMode, GeneralPurpose};
    const ENGINE: GeneralPurpose = GeneralPurpose::new(
        &base64::alphabet::STANDARD,
        general_purpose::NO_PAD
            .with_decode_padding_mode(DecodePaddingMode::Indifferent)
            .with_decode_allow_trailing_bits(true),
    );
    let normalised: String = input
        .trim_end_matches('=')
        .chars()
        .map(|c| match c {
            '-' => '+',
            '_' => '/',
            c => c,
        })
        .collect();
    ENGINE.decode(normalised.as_bytes()).unwrap_or_default()
}

fn xor(data: &[u8], key: &[u8]) -> Vec<u8> {
    if key.is_empty() {
        return data.to_vec();
    }
    data.iter().zip(key.iter().cycle()).map(|(d, k)| d ^ k).collect()
}

fn to_base36(n: i64) -> String {
    const CHARS: &[u8; 36] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    if n == 0 {
        return "0".into();
    }
    let mut v = n.unsigned_abs();
    let mut out = Vec::new();
    while v > 0 {
        out.push(CHARS[(v % 36) as usize]);
        v /= 36;
    }
    if n < 0 {
        out.push(b'-');
    }
    out.reverse();
    String::from_utf8_lossy(&out).into_owned()
}

fn shift_chars(s: &str, offset: i64) -> String {
    s.bytes().map(|c| char::from((i64::from(c) + offset) as u8)).collect()
}

/// The obfuscator's IIFE: `(first, c_n, ..., c_0)` where
/// `char_i = c_i - first - offset - i`.
fn decode_iife(args: &[i64], offset: i64) -> String {
    let Some((first, rest)) = args.split_first() else {
        return String::new();
    };
    rest.iter()
        .rev()
        .enumerate()
        .map(|(i, v)| char::from((v - first - offset - i as i64) as u8))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> MouflonKeys {
        MouflonKeys::new(None)
    }

    /// Inverse of `decode_iife`, to build obfuscated samples.
    fn encode_iife(first: i64, offset: i64, text: &str) -> String {
        let mut vals: Vec<i64> =
            text.bytes().enumerate().map(|(i, c)| i64::from(c) + first + offset + i as i64).collect();
        vals.reverse();
        let mut all = vec![first.to_string()];
        all.extend(vals.iter().map(|v| v.to_string()));
        all.join(",")
    }

    const MASTER: &str = "#EXTM3U\n#EXT-X-VERSION:6\n#EXT-X-MOUFLON:PSCH:v2:Zokee2OhPh9kugh4\n\
#EXT-X-STREAM-INF:BANDWIDTH=3396151,CODECS=\"avc1.64001f,mp4a.40.2\",RESOLUTION=1280x720,FRAME-RATE=30.000,NAME=\"720p\"\n\
https://media-hls.doppiocdn.com/b-hls-25/189420462/189420462_720p.m3u8\n\
#EXT-X-STREAM-INF:BANDWIDTH=1109196,CODECS=\"avc1.4d401f,mp4a.40.2\",RESOLUTION=854x480,FRAME-RATE=30.000,NAME=\"480p\"\n\
https://media-hls.doppiocdn.com/b-hls-25/189420462/189420462_480p.m3u8\n";

    // Encrypted names made independently (Python: reverse(b64(xor(name,
    // sha256("Quean4cai9boJa5a"))))): "4217" → QWeLa1, "4218" → gVeLa1.
    const MEDIA_V2: &str = "#EXTM3U\r\n#EXT-X-VERSION:6\r\n#EXT-X-TARGETDURATION:2\r\n#EXT-X-MEDIA-SEQUENCE:4217\r\n\
#EXT-X-MAP:URI=\"https://media-hls.doppiocdn.com/b-hls-25/189420462/189420462_720p_init_Xk29dLq.mp4\"\r\n\
#EXT-X-PROGRAM-DATE-TIME:2026-12-12T13:49:48.284+00:00\r\n\
#EXTINF:2.000,\r\n\
#EXT-X-MOUFLON:URI:https://media-hls.doppiocdn.com/b-hls-25/189420462/189420462_720p_h264_QWeLa1_1765547388.mp4\r\n\
media.mp4\r\n\
#EXTINF:2.000,\r\n\
#EXT-X-MOUFLON:URI:https://media-hls.doppiocdn.com/b-hls-25/189420462/189420462_720p_h264_gVeLa1_1765547390.mp4\r\n\
media.mp4\r\n";

    #[test]
    fn extracts_key_info_from_master() {
        let k = store();
        let info = k.extract_from_playlist(MASTER);
        assert_eq!(info.psch, "v2");
        assert_eq!(info.pkey, "Zokee2OhPh9kugh4");
        assert_eq!(info.pdkey, "Quean4cai9boJa5a");
        assert_eq!(
            MouflonKeys::announced_pkey(MASTER),
            Some(("v2".to_string(), "Zokee2OhPh9kugh4".to_string()))
        );
        // Unknown pkey: nothing usable.
        let unknown = MASTER.replace("Zokee2OhPh9kugh4", "Aaaaaaaaaaaaaaaa");
        assert_eq!(k.extract_from_playlist(&unknown), MouflonInfo::default());
        assert!(MouflonKeys::announced_pkey(&unknown).is_some());
        assert_eq!(k.extract_from_playlist("#EXTM3U\n"), MouflonInfo::default());
    }

    #[test]
    fn skips_undecryptable_key_lines() {
        let k = store();
        let text = "#EXT-X-MOUFLON:PSCH:v1:Unknownkey000000\n#EXT-X-MOUFLON:PSCH:v2:Ook7quaiNgiyuhai\n";
        let info = k.extract_from_playlist(text);
        assert_eq!((info.psch.as_str(), info.pdkey.as_str()), ("v2", "EQueeGh2kaewa3ch"));
    }

    #[test]
    fn decodes_v2_media_playlist_with_fallback_keys() {
        let k = store();
        // No key line in the media playlist: undecoded without a fallback.
        assert_eq!(k.decode_playlist(MEDIA_V2), MEDIA_V2);

        let fallback = MouflonInfo::from_url(
            "https://b-hls-25.doppiocdn.live/hls/189420462/189420462_720p.m3u8?psch=v2&pkey=Zokee2OhPh9kugh4&pdkey=Quean4cai9boJa5a",
        );
        assert_eq!(fallback.pdkey, "Quean4cai9boJa5a");
        let out = k.decode_playlist_with(MEDIA_V2, &fallback);
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(
            lines,
            [
                "#EXTM3U",
                "#EXT-X-VERSION:6",
                "#EXT-X-TARGETDURATION:2",
                "#EXT-X-MEDIA-SEQUENCE:4217",
                "#EXT-X-MAP:URI=\"https://media-hls.doppiocdn.com/b-hls-25/189420462/189420462_720p_init_Xk29dLq.mp4\"",
                "#EXT-X-PROGRAM-DATE-TIME:2026-12-12T13:49:48.284+00:00",
                "#EXTINF:2.000,",
                "https://media-hls.doppiocdn.com/b-hls-25/189420462/189420462_720p_h264_4217_1765547388.mp4",
                "#EXTINF:2.000,",
                "https://media-hls.doppiocdn.com/b-hls-25/189420462/189420462_720p_h264_4218_1765547390.mp4",
            ]
        );
        // The decoded text is a normal media playlist.
        let parsed = crate::m3u8::parse_media(&out, "https://b-hls-25.doppiocdn.live/hls/189420462/189420462_720p.m3u8");
        assert_eq!(parsed.media_segments().count(), 2);
        assert!(parsed.map_uri.ends_with("_init_Xk29dLq.mp4"));
    }

    #[test]
    fn v2_uses_keys_in_content_and_drops_placeholders() {
        let k = store();
        let text = "#EXTM3U\n#EXT-X-MOUFLON:PSCH:v2:Zokee2OhPh9kugh4\n\
#EXT-X-MAP:URI=\"media.mp4\"\n\
media.mp4\n\
#EXTINF:2.0,\n\
#EXT-X-MOUFLON:URI:https://h/p/1_720p_h264_QWeLa1_1765547388.mp4\n\
media.mp4\n\
#EXTINF:2.0,\n\
#EXT-X-MOUFLON:URI:https://h/p/1_720p_h264_!!!!_1765547390.mp4\n\
media.mp4\n\
#EXTINF:2.0,\n\
#EXT-X-MOUFLON:URI:https://h/p/nounderscore.ts\n\
media.mp4";
        let out = k.decode_playlist(text);
        assert_eq!(
            out,
            "#EXTM3U\n#EXT-X-MOUFLON:PSCH:v2:Zokee2OhPh9kugh4\n\
#EXTINF:2.0,\n\
https://h/p/1_720p_h264_4217_1765547388.mp4\n\
#EXTINF:2.0,\n\
https://h/p/1_720p_h264_!!!!_1765547390.mp4\n\
#EXTINF:2.0,\n\
https://h/p/nounderscore.ts"
        );
    }

    #[test]
    fn decodes_v1_file_attribute() {
        let k = store();
        // b64(xor("189420462_720p_4217_xYz81.mp4", sha256(pdkey))), unpadded
        let text = "#EXTM3U\n#EXT-X-MOUFLON:PSCH:v1:Zokee2OhPh9kugh4\n#EXTINF:2.0,\n\
#EXT-X-MOUFLON:FILE:0KjWWje7QCGWl6vhv3Wff6cnF/OJhLvo/5KMcoY\n\
https://media-hls.doppiocdn.com/b-hls-25/189420462/media.mp4\n\
#EXTINF:2.0,\nplain.mp4\n";
        let out = k.decode_playlist(text);
        assert_eq!(
            out,
            "#EXTM3U\n#EXT-X-MOUFLON:PSCH:v1:Zokee2OhPh9kugh4\n#EXTINF:2.0,\n\
https://media-hls.doppiocdn.com/b-hls-25/189420462/189420462_720p_4217_xYz81.mp4\n\
#EXTINF:2.0,\nplain.mp4"
        );
    }

    #[test]
    fn unknown_scheme_is_left_alone() {
        let k = store();
        let info = MouflonInfo { psch: "v9".into(), pkey: "x".into(), pdkey: "y".into() };
        assert_eq!(k.decode_playlist_with(MEDIA_V2, &info), MEDIA_V2);
        assert!(decode_with_key("#EXTM3U", "v3", "k").is_none());
    }

    #[test]
    fn rewrites_variant_urls() {
        assert_eq!(
            MouflonKeys::rewrite_variant_url(
                "https://media-hls.doppiocdn.com/b-hls-25/189420462/189420462_720p.m3u8?old=1",
                "v2", "PK", "PD"
            ),
            "https://b-hls-25.doppiocdn.live/hls/189420462/189420462_720p.m3u8?psch=v2&pkey=PK&pdkey=PD"
        );
        assert_eq!(
            MouflonKeys::rewrite_variant_url(
                "https://media-hls.doppiocdn.org/b-hls-32/147917182_vr/147917182_vr.m3u8",
                "v2", "PK", "PD"
            ),
            "https://b-hls-32.doppiocdn.live/hls/147917182_vr/147917182_vr.m3u8?psch=v2&pkey=PK&pdkey=PD"
        );
        assert_eq!(
            MouflonKeys::rewrite_variant_url("https://edge-hls.doppiocdn.media/hls/1/1.m3u8?a=b", "v2", "PK", "PD"),
            "https://edge-hls.doppiocdn.media/hls/1/1.m3u8?a=b&psch=v2&pkey=PK&pdkey=PD"
        );
        let done = "https://x/1.m3u8?psch=v2&pkey=PK&pdkey=PD";
        assert_eq!(MouflonKeys::rewrite_variant_url(done, "v2", "A", "B"), done);
    }

    #[test]
    fn key_management_and_js_lookup() {
        let k = store();
        assert!(k.has_keys());
        assert_eq!(k.keys().len(), 5);
        assert_eq!(k.dec_key("Zeechoej4aleeshi").as_deref(), Some("ubahjae7goPoodi6"));
        assert_eq!(k.dec_key("Nope"), None);
        k.add_key("Newpkey000000000", "Newpdkey00000000");
        assert_eq!(k.dec_key("Newpkey000000000").as_deref(), Some("Newpdkey00000000"));
        k.remove_key("Newpkey000000000");
        assert_eq!(k.dec_key("Newpkey000000000"), None);

        k.state.lock().doppio_js = r#"x=["Abcdefgh12345678:Zyxwvuts87654321","other"]"#.into();
        assert_eq!(k.dec_key("Abcdefgh12345678").as_deref(), Some("Zyxwvuts87654321"));
        assert_eq!(k.keys().len(), 6);
    }

    #[test]
    fn cache_round_trip() {
        let dir = std::env::temp_dir().join(format!("sm_mouflon_test_{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let path = dir.join(CACHE_FILE);
        {
            let k = MouflonKeys::new(Some(path.clone()));
            k.add_key("Cachedpkey000000", "Cachedpdkey00000");
        }
        let k = MouflonKeys::new(Some(path));
        assert_eq!(k.dec_key("Cachedpkey000000").as_deref(), Some("Cachedpdkey00000"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn helpers() {
        assert_eq!(to_base36(36918), "shi");
        assert_eq!(to_base36(0x531f77594da7d), "eechoej4al");
        assert_eq!(to_base36(0), "0");
        assert_eq!(to_base36(-36), "-10");
        assert_eq!(shift_chars(&to_base36(16), -13), "Z");
        assert_eq!(shift_chars(&to_base36(32), -39), "P");
        assert_eq!(decode_iife(&parse_args(&encode_iife(44, 38, "Zeechoej")).unwrap(), 38), "Zeechoej");
        assert_eq!(decode_iife(&[5], 1), "");
        assert_eq!(base64_decode("aGVsbG8"), b"hello");
        assert_eq!(base64_decode("aGVsbG8="), b"hello");
        assert_eq!(base64_decode("aGVsbG8==="), b"hello");
        assert_eq!(base64_decode("_-8"), [0xff, 0xef]);
        assert!(base64_decode("!!!!").is_empty());
        assert_eq!(xor(b"abc", b""), b"abc");
        assert_eq!(xor(&xor(b"hello world", b"key"), b"key"), b"hello world");
    }

    #[test]
    fn extracts_legacy_keys() {
        // key string: Z + eechoej4al + ees + <iife1> + e7go + P + ood + <iife2>
        //           = "Zeechoej4aleeshi:ubahjae7goPoodi6"
        let js = format!(
            "var a=1;const ns=function(){{return x}}({});var q=function(){{}}({});",
            encode_iife(20, 26, "hi:ubahja"),
            encode_iife(10, 56, "i6"),
        );
        assert_eq!(
            extract_keys_legacy(&js),
            Some(("Zeechoej4aleeshi".to_string(), "ubahjae7goPoodi6".to_string()))
        );
        assert_eq!(extract_keys_legacy("no marker"), None);
        assert_eq!(extract_keys_v213(&js), None);
        assert_eq!(extract_keys_v211(&js), None);
    }

    #[test]
    fn extracts_v213_keys() {
        // pkey  = <iife 38> + 36918.toString(36)             = Zeechoej4alee + shi
        // pdkey = hex.toString(36) + 'P' + 'o' + <iife 39>[..4] = ubahjae7go + P + o + odi6
        let hex = format!("{:x}", i64::from_str_radix("ubahjae7go", 36).unwrap());
        let js = format!(
            "x;const Jn=function(){{}}({})+36918..toString(36);const b=0x{hex}..toString(36)+f(32)+24..toString(36)+function(){{}}({});",
            encode_iife(44, 38, "Zeechoej4alee"),
            encode_iife(41, 39, "odi6aaaaaaaaaaaaaaa"),
        );
        assert_eq!(
            extract_keys_v213(&js),
            Some(("Zeechoej4aleeshi".to_string(), "ubahjae7goPoodi6".to_string()))
        );
        let mut s = KeyState { keys: BTreeMap::new(), initialized: false, doppio_js: js };
        parse_keys(&mut s);
        assert_eq!(s.keys.get("Zeechoej4aleeshi").map(String::as_str), Some("ubahjae7goPoodi6"));
    }

    #[test]
    fn extracts_v211_keys() {
        // pkey  = Z + <big>.toString(36) + iife(4 args,+11) + 690102.toString(36)
        // pdkey = 39286 + iife(5 args,+10) + 9672 + P + 888 + iife(3 args,+39) + 6
        let big = i64::from_str_radix("okee2ohph", 36).unwrap();
        assert!(big > 1_000_000_000_000);
        let js = format!(
            "const ss=(a,b)=>16..toString(36)+{big}..toString(36)+function(){{}}({})+690102..toString(36)\
+39286..toString(36)+function(){{}}({})+9672..toString(36)+32..toString(36)+888..toString(36)\
+function(){{}}({})+6..toString(36);",
            encode_iife(35, 11, "abc"),
            encode_iife(62, 10, "wxyz"),
            encode_iife(45, 39, "qr"),
        );
        let (pkey, pdkey) = extract_keys_v211(&js).expect("keys");
        assert_eq!(pkey, format!("Zokee2ohphabc{}", to_base36(690102)));
        assert_eq!(
            pdkey,
            format!("{}wxyz{}P{}qr6", to_base36(39286), to_base36(9672), to_base36(888))
        );
    }

    #[test]
    fn legacy_pairs_fallback() {
        let js = r#"a="Zokee2OhPh9kugh4:Quean4cai9boJa5a";b="short:x";c="Ook7quaiNgiyuhai:EQueeGh2kaewa3ch""#;
        let pairs = parse_legacy_key_pairs(js);
        assert_eq!(pairs.len(), 2);
        assert_eq!(pairs[0].1, "Quean4cai9boJa5a");
        let mut s = KeyState { keys: BTreeMap::new(), initialized: false, doppio_js: js.into() };
        parse_keys(&mut s);
        assert_eq!(s.keys.len(), 2);
    }

    #[test]
    fn known_keys_survive_extraction_and_merges() {
        let keys = MouflonKeys::new(None);
        assert_eq!(keys.dec_key("Fq6m2TO2ZeBkRPm9").as_deref(), Some("xb6di1NF9EFXHUwb"));
        assert_eq!(keys.dec_key("1Dzcc6OjP73LKbtI").as_deref(), Some("Y64UVwX5RrIWnOLp"));
        assert_eq!(keys.dec_key("Ook7quaiNgiyuhai").as_deref(), Some("EQueeGh2kaewa3ch"));

        // A decoy pdkey in the player must not replace the known one.
        {
            let mut s = keys.state.lock();
            s.doppio_js = r#"a="Ook7quaiNgiyuhai:8iPRUU0AnxoOSif9";b="Aaaaaaaaaaaaaaa1:Bbbbbbbbbbbbbbb2""#.into();
            parse_keys(&mut s);
        }
        assert_eq!(keys.dec_key("Ook7quaiNgiyuhai").as_deref(), Some("EQueeGh2kaewa3ch"));
        assert_eq!(keys.dec_key("Aaaaaaaaaaaaaaa1").as_deref(), Some("Bbbbbbbbbbbbbbb2"));

        let pairs = parse_key_map(r#"{"Ook7quaiNgiyuhai": "other", "NewKey0000000001": "pd", "n": 1}"#).unwrap();
        assert_eq!(keys.merge_new(pairs), 1);
        assert_eq!(keys.dec_key("Ook7quaiNgiyuhai").as_deref(), Some("EQueeGh2kaewa3ch"));
        assert_eq!(keys.dec_key("NewKey0000000001").as_deref(), Some("pd"));
        assert!(parse_key_map("[1]").is_err() && parse_key_map("{\"a\":\"b\"}{").is_err());

        keys.remove_key("NewKey0000000001");
        assert_eq!(keys.dec_key("NewKey0000000001"), None);
    }

    #[test]
    fn corrupt_cache_is_ignored() {
        let dir = std::env::temp_dir().join(format!("sm-net-mouflon-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("keys.json");
        std::fs::write(&path, "{\"a\": \"b\"} trailing").unwrap();
        let keys = MouflonKeys::new(Some(path.clone()));
        assert_eq!(keys.dec_key("Ook7quaiNgiyuhai").as_deref(), Some("EQueeGh2kaewa3ch"));
        assert_eq!(keys.dec_key("a"), None);
        std::fs::write(&path, "{\"Ook7quaiNgiyuhai\": \"mine\"}").unwrap();
        let keys = MouflonKeys::new(Some(path));
        assert_eq!(keys.dec_key("Ook7quaiNgiyuhai").as_deref(), Some("mine"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn detects_adverts() {
        assert!(is_cpa_advert("#EXTM3U\n#EXT-X-MOUFLON-ADVERT\n"));
        assert!(is_cpa_advert("#EXTM3U\n#EXT-X-MAP:URI=\"https://x/cpa/v3/init.mp4\"\n"));
        assert!(!is_cpa_advert("#EXTM3U\n#EXTINF:2,\nseg.mp4\n"));
    }

    #[test]
    fn finds_player_version() {
        let legacy = serde_json::json!({"static": {"featuresV2": {
            "playerModuleExternalLoading": {"mmpVersion": "v2.1.3"}}}});
        assert_eq!(mmp_version_from_config(&legacy).as_deref(), Some("v2.1.3"));
        let features = serde_json::json!({"serverTime": "2026-12-11T13:46:21.000Z", "version": 1262,
            "features": {"playerModuleExternalLoading": {
                "mmpVersion": "v2.16.1", "previewMMPVersion": "v2.16.1", "version": "1.5.1"}}});
        assert_eq!(mmp_version_from_config(&features).as_deref(), Some("v2.16.1"));
        let without = serde_json::json!({"static": {"featureSettings": {}}});
        assert_eq!(mmp_version_from_config(&without), None);
        let renamed = serde_json::json!({"static": {"featureSettings": {
            "playerModuleExternalLoading": {"mmpVersion": "v2.3.0"}}}});
        assert_eq!(mmp_version_from_config(&renamed).as_deref(), Some("v2.3.0"));

        let html = r#"{"isEnabled":true},"playerModuleExternalLoading":{"mmpVersion":"v2.16.1","previewMMPVersion":"v2.16.1"}"#;
        assert_eq!(mmp_version_from_html(html).as_deref(), Some("v2.16.1"));
        assert_eq!(mmp_version_from_html("mmpVersion:nr,"), None);
    }

    #[test]
    fn finds_split_doppio_chunks() {
        // main.js of player v2.16.1
        let main_js = r#"r.u=e=>"chunk-"+{83:"d7bf68505a2aa6cdf886",328:"b362166bbda6dfa693bb",650:"799e4249bf01e65f0bd5",671:"2f73887e9486950ead17"}[e]+".js",async _resolveDoppioWrapper(){return this._doppioWrapperConstructor||(this._doppioWrapperConstructor=(await Promise.all([r.e(650),r.e(328),r.e(671)]).then(()=>r(4671))).DoppioWrapper),this._doppioWrapperConstructor}"#;
        assert_eq!(
            find_doppio_js_names(main_js),
            [
                "chunk-799e4249bf01e65f0bd5.js",
                "chunk-b362166bbda6dfa693bb.js",
                "chunk-2f73887e9486950ead17.js"
            ]
        );
        assert_eq!(find_doppio_js_names(r#"x=require("./Doppio.abc123.js");"#), ["Doppio.abc123.js"]);
        assert!(find_doppio_js_names("nothing here").is_empty());
    }

    #[test]
    fn finds_doppio_chunk_name() {
        assert_eq!(
            find_doppio_js_name(r#"x=require("./Doppio.abc123.js");"#).as_deref(),
            Some("Doppio.abc123.js")
        );
        let webpack = r#"n.u=e=>"chunk-"+{149:"0a1b2c3d4e5f6a7b8c9d",184:"f0e1d2c3b4a5f6e7d8c9"}[e]+".js";q=(await Promise.all([n.e(149),n.e(184)]).then(n.bind(n,6184))).DoppioWrapper"#;
        assert_eq!(find_doppio_js_name(webpack).as_deref(), Some("chunk-f0e1d2c3b4a5f6e7d8c9.js"));
        let index = r#"{12:"Doppio",13:"Other"}[e]+"-"+{12:"aBcDeFgHiJ0123456789",13:"zzzzzzzzzzzzzzzzzzzz"}[e]"#;
        assert_eq!(find_doppio_js_name(index).as_deref(), Some("chunk-Doppio-aBcDeFgHiJ0123456789.js"));
        assert_eq!(find_doppio_js_name("nothing here"), None);
    }
}
