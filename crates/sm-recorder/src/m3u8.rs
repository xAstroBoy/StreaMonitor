//! Minimal HLS playlist parsing for the segment feeder.
//!
//! Internal on purpose: `sm-net` owns the full parser. This covers only
//! what the feeder needs (segments, EXT-X-MAP, variants with RESOLUTION)
//! and can be replaced by the `sm-net` parser without touching callers.

#[derive(Debug, Clone, PartialEq)]
pub struct Segment {
    /// Absolute URL.
    pub uri: String,
    /// Media sequence number (meaningless for map entries).
    pub seq: i64,
    pub duration: f64,
    /// True for an EXT-X-MAP init segment entry.
    pub is_map: bool,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct MediaPlaylist {
    pub segments: Vec<Segment>,
    pub target_duration: f64,
    pub media_sequence: i64,
    pub ended: bool,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Variant {
    pub url: String,
    pub width: u32,
    pub height: u32,
    /// 0 when the master does not say (BongaCams).
    pub bandwidth: u64,
    /// 0.0 when the master does not say.
    pub frame_rate: f32,
}

pub fn is_master(body: &str) -> bool {
    body.contains("#EXT-X-STREAM-INF")
}

/// Highest variant: tallest, then (same height, MyFreeCams lists 1080p
/// twice) the higher frame rate, then the higher bandwidth.
pub fn best_variant(variants: &[Variant]) -> Option<&Variant> {
    variants.iter().max_by(|a, b| {
        a.height.cmp(&b.height).then(a.frame_rate.partial_cmp(&b.frame_rate).unwrap_or(std::cmp::Ordering::Equal)).then(a.bandwidth.cmp(&b.bandwidth))
    })
}

/// Segment encryption announced by a media playlist.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Encryption {
    /// DRM (Widevine / FairPlay / PlayReady, sample encryption). Cannot
    /// be recorded; the text names what was found.
    Drm(String),
    /// Plain HLS AES-128 with a key URI. Not decrypted by the feeder.
    Aes128,
}

/// What `#EXT-X-KEY` / `#EXT-X-SESSION-KEY` lines of `body` say. A
/// `METHOD=NONE` line switches encryption off again; the last word wins.
pub fn encryption(body: &str) -> Option<Encryption> {
    let mut found = None;
    for raw in body.lines() {
        let line = raw.trim();
        if !(line.starts_with("#EXT-X-KEY:") || line.starts_with("#EXT-X-SESSION-KEY:")) {
            continue;
        }
        let method = attribute(line, "METHOD").unwrap_or_default().to_ascii_uppercase();
        let format = attribute(line, "KEYFORMAT").unwrap_or_default().to_ascii_lowercase();
        let uri = attribute(line, "URI").unwrap_or_default().to_ascii_lowercase();
        let drm_system = ["widevine", "playready", "streamingkeydelivery", "urn:uuid:", "fairplay"].iter().any(|k| format.contains(k)) || uri.starts_with("skd://");
        found = if method == "NONE" || method.is_empty() {
            None
        } else if method.starts_with("SAMPLE-AES") || method.contains("23001-7") || method.contains("CENC") || method.contains("CBCS") || drm_system {
            Some(Encryption::Drm(format!("{method}{}", if format.is_empty() { String::new() } else { format!(", {format}") })))
        } else {
            Some(Encryption::Aes128)
        };
    }
    found
}

/// Value of `KEY=` in an attribute list, with quotes removed.
pub fn attribute(line: &str, key: &str) -> Option<String> {
    let attrs = line.split_once(':').map(|(_, a)| a).unwrap_or(line);
    let mut rest = attrs;
    loop {
        let rest_trim = rest.trim_start_matches([',', ' ']);
        if rest_trim.is_empty() {
            return None;
        }
        let eq = rest_trim.find('=')?;
        let name = &rest_trim[..eq];
        let after = &rest_trim[eq + 1..];
        let (value, next) = if let Some(stripped) = after.strip_prefix('"') {
            match stripped.find('"') {
                Some(end) => (&stripped[..end], &stripped[end + 1..]),
                None => (stripped, ""),
            }
        } else {
            match after.find(',') {
                Some(end) => (&after[..end], &after[end..]),
                None => (after, ""),
            }
        };
        if name.trim().eq_ignore_ascii_case(key) {
            return Some(value.to_string());
        }
        rest = next;
    }
}

pub fn resolve_url(base: &str, uri: &str) -> String {
    if uri.starts_with("http://") || uri.starts_with("https://") {
        return uri.to_string();
    }
    match url::Url::parse(base).and_then(|b| b.join(uri)) {
        Ok(u) => u.to_string(),
        Err(_) => uri.to_string(),
    }
}

/// Append the query parameters of `source` that `target` does not carry
/// (signed tokens on the playlist URL must follow to segments).
pub fn inherit_query(source: &str, target: &str) -> String {
    let Some((_, source_query)) = source.split_once('?') else {
        return target.to_string();
    };
    let existing: Vec<&str> = match target.split_once('?') {
        Some((_, q)) => q.split('&').map(|p| p.split('=').next().unwrap_or(p)).collect(),
        None => Vec::new(),
    };
    let mut out = target.to_string();
    let mut has_query = target.contains('?');
    for param in source_query.split('&') {
        if param.is_empty() {
            continue;
        }
        let key = param.split('=').next().unwrap_or(param);
        if existing.contains(&key) {
            continue;
        }
        out.push(if has_query { '&' } else { '?' });
        out.push_str(param);
        has_query = true;
    }
    out
}

pub fn parse_media(body: &str, base: &str) -> MediaPlaylist {
    let mut pl = MediaPlaylist::default();
    let mut seq: i64 = 0;
    let mut duration = 0.0;
    for raw in body.lines() {
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        if let Some(rest) = line.strip_prefix("#EXT-X-TARGETDURATION:") {
            pl.target_duration = rest.trim().parse().unwrap_or(0.0);
        } else if let Some(rest) = line.strip_prefix("#EXT-X-MEDIA-SEQUENCE:") {
            if let Ok(v) = rest.trim().parse::<i64>() {
                pl.media_sequence = v;
                seq = v;
            }
        } else if let Some(rest) = line.strip_prefix("#EXTINF:") {
            let d = rest.split(',').next().unwrap_or("");
            duration = d.trim().parse().unwrap_or(0.0);
        } else if line.starts_with("#EXT-X-ENDLIST") {
            pl.ended = true;
        } else if line.starts_with("#EXT-X-MAP") {
            if let Some(uri) = attribute(line, "URI").filter(|u| !u.is_empty()) {
                pl.segments.push(Segment { uri: resolve_url(base, &uri), seq, duration: 0.0, is_map: true });
            }
        } else if !line.starts_with('#') {
            pl.segments.push(Segment { uri: resolve_url(base, line), seq, duration, is_map: false });
            seq += 1;
            duration = 0.0;
        }
    }
    pl
}

pub fn parse_master(body: &str, base: &str) -> Vec<Variant> {
    let mut out = Vec::new();
    let mut pending: Option<Variant> = None;
    for raw in body.lines() {
        let line = raw.trim();
        if line.starts_with("#EXT-X-STREAM-INF") {
            let mut v = Variant::default();
            if let Some(res) = attribute(line, "RESOLUTION") {
                if let Some((w, h)) = res.split_once(['x', 'X']) {
                    v.width = w.trim().parse().unwrap_or(0);
                    v.height = h.trim().parse().unwrap_or(0);
                }
            }
            v.bandwidth = attribute(line, "BANDWIDTH").and_then(|b| b.trim().parse().ok()).unwrap_or(0);
            v.frame_rate = attribute(line, "FRAME-RATE").and_then(|f| f.trim().parse().ok()).unwrap_or(0.0);
            pending = Some(v);
        } else if !line.is_empty() && !line.starts_with('#') {
            if let Some(mut v) = pending.take() {
                v.url = inherit_query(base, &resolve_url(base, line));
                out.push(v);
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn media_playlist_sequences_and_map() {
        let body = "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:100\n\
                    #EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF:2.000,\nseg100.m4s\n#EXTINF:1.5,\nseg101.m4s\n";
        let pl = parse_media(body, "https://cdn.example/a/b/list.m3u8?tok=1");
        assert_eq!(pl.media_sequence, 100);
        assert_eq!(pl.segments.len(), 3);
        assert!(pl.segments[0].is_map);
        assert_eq!(pl.segments[0].uri, "https://cdn.example/a/b/init.mp4");
        assert_eq!(pl.segments[1].seq, 100);
        assert_eq!(pl.segments[2].seq, 101);
        assert_eq!(pl.segments[2].duration, 1.5);
        assert!(!pl.ended);
    }

    #[test]
    fn master_variants() {
        let body = "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=800000,CODECS=\"avc1.4d401f,mp4a.40.2\",RESOLUTION=540x960\nlow.m3u8\n\
                    #EXT-X-STREAM-INF:BANDWIDTH=3000000,RESOLUTION=1080x1920\nhi.m3u8?x=1\n";
        assert!(is_master(body));
        let v = parse_master(body, "https://h.example/m/master.m3u8?t=9");
        assert_eq!(v.len(), 2);
        assert_eq!((v[0].width, v[0].height, v[0].bandwidth), (540, 960, 800000));
        assert_eq!(v[0].url, "https://h.example/m/low.m3u8?t=9");
        assert_eq!(v[1].url, "https://h.example/m/hi.m3u8?x=1&t=9");
    }

    #[test]
    fn best_variant_breaks_height_ties_by_frame_rate_then_bandwidth() {
        // MyFreeCams: two 1080p variants
        let body = "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=4928000,RESOLUTION=1920x1080,FRAME-RATE=30.000\na.m3u8\n\
                    #EXT-X-STREAM-INF:BANDWIDTH=7328000,RESOLUTION=1920x1080,FRAME-RATE=60.000\nb.m3u8\n\
                    #EXT-X-STREAM-INF:BANDWIDTH=9000000,RESOLUTION=1280x720,FRAME-RATE=60.000\nc.m3u8\n";
        let v = parse_master(body, "https://h.example/master.m3u8");
        assert!(best_variant(&v).unwrap().url.ends_with("/b.m3u8"));
        // same height and frame rate: bandwidth decides
        let body = "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=7328000,RESOLUTION=1920x1080\nhi.m3u8\n#EXT-X-STREAM-INF:BANDWIDTH=4928000,RESOLUTION=1920x1080\nlo.m3u8\n";
        assert!(best_variant(&parse_master(body, "https://h.example/m.m3u8")).unwrap().url.ends_with("/hi.m3u8"));
        assert!(best_variant(&[]).is_none());
    }

    #[test]
    fn stream_inf_without_bandwidth() {
        // BongaCams
        let body = "#EXTM3U\n#EXT-X-STREAM-INF:RESOLUTION=1280x720,CODECS=\"avc1.4d401f\"\nchunks_720.m3u8\n#EXT-X-STREAM-INF:PROGRAM-ID=1\nchunks.m3u8\n";
        let v = parse_master(body, "https://h.example/live/master.m3u8");
        assert_eq!(v.len(), 2);
        assert_eq!((v[0].width, v[0].height, v[0].bandwidth, v[0].frame_rate), (1280, 720, 0, 0.0));
        assert_eq!((v[1].width, v[1].bandwidth), (0, 0));
        assert!(best_variant(&v).unwrap().url.ends_with("/chunks_720.m3u8"));
    }

    #[test]
    fn encryption_detection() {
        assert_eq!(encryption("#EXTM3U\n#EXTINF:2,\na.ts\n"), None);
        assert_eq!(encryption("#EXTM3U\n#EXT-X-KEY:METHOD=AES-128,URI=\"https://k/key\"\n"), Some(Encryption::Aes128));
        assert_eq!(encryption("#EXT-X-KEY:METHOD=AES-128,URI=\"k\"\n#EXTINF:1,\na.ts\n#EXT-X-KEY:METHOD=NONE\n#EXTINF:1,\nb.ts\n"), None);
        for drm in [
            "#EXT-X-KEY:METHOD=SAMPLE-AES,URI=\"skd://abc\",KEYFORMAT=\"com.apple.streamingkeydelivery\",KEYFORMATVERSIONS=\"1\"",
            "#EXT-X-KEY:METHOD=SAMPLE-AES-CTR,URI=\"data:text/plain;base64,AAAA\",KEYFORMAT=\"urn:uuid:edef8ba9-79d6-4ace-a3c8-27dcd51d21ed\"",
            "#EXT-X-SESSION-KEY:METHOD=SAMPLE-AES,KEYFORMAT=\"com.microsoft.playready\",URI=\"x\"",
            "#EXT-X-KEY:METHOD=ISO-23001-7,URI=\"x\"",
        ] {
            assert!(matches!(encryption(&format!("#EXTM3U\n{drm}\n#EXTINF:2,\na.m4s\n")), Some(Encryption::Drm(_))), "{drm}");
        }
    }

    #[test]
    fn query_inheritance_skips_duplicates() {
        assert_eq!(inherit_query("http://a/x?a=1&b=2", "http://a/y?b=3"), "http://a/y?b=3&a=1");
        assert_eq!(inherit_query("http://a/x", "http://a/y"), "http://a/y");
    }

    #[test]
    fn quoted_attribute_with_commas() {
        let l = "#EXT-X-STREAM-INF:CODECS=\"a,b\",RESOLUTION=1280x720";
        assert_eq!(attribute(l, "RESOLUTION").as_deref(), Some("1280x720"));
        assert_eq!(attribute(l, "CODECS").as_deref(), Some("a,b"));
        assert_eq!(attribute(l, "NOPE"), None);
    }
}
