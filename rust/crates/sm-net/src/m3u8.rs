//! M3U8 HLS playlist parser (port of src/net/m3u8_parser.{h,cpp}).
//!
//! On top of the C++ parser this one also understands LL-HLS (parts,
//! preload hints, server control), byte ranges, discontinuities and
//! program date-time, which the recorder needs for Chaturbate's split
//! audio/video low-latency streams.

use sm_core::{HlsVariant, ResolutionPref};
use std::collections::{BTreeSet, HashMap};

/// Sub-range of a resource, with the offset already resolved.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ByteRange {
    pub offset: u64,
    pub length: u64,
}

impl ByteRange {
    /// Value for an HTTP `Range` header.
    pub fn http_range(&self) -> String {
        format!("bytes={}-{}", self.offset, self.offset + self.length.saturating_sub(1))
    }
}

/// LL-HLS partial segment (`#EXT-X-PART`).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct HlsPart {
    pub uri: String,
    pub duration: f64,
    pub independent: bool,
    pub gap: bool,
    pub byterange: Option<ByteRange>,
}

/// `#EXT-X-PRELOAD-HINT`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct HlsPreloadHint {
    /// "PART" or "MAP".
    pub hint_type: String,
    pub uri: String,
    pub byterange_start: Option<u64>,
    pub byterange_length: Option<u64>,
}

/// Segment in a media playlist.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct HlsSegment {
    pub uri: String,
    pub duration: f64,
    pub sequence_number: i64,
    /// `#EXT-X-MAP` init segment (listed inline, before the media segments
    /// that use it).
    pub is_map: bool,
    pub key_uri: String,
    /// AES-128, NONE, ...
    pub key_method: String,
    pub key_iv: String,
    pub byterange: Option<ByteRange>,
    /// A `#EXT-X-DISCONTINUITY` precedes this segment.
    pub discontinuity: bool,
    pub gap: bool,
    /// Raw `#EXT-X-PROGRAM-DATE-TIME` value, if tagged.
    pub program_date_time: Option<String>,
    /// LL-HLS parts that make up this segment.
    pub parts: Vec<HlsPart>,
    /// Init segment in effect for this segment ("" when none).
    pub map_uri: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct HlsMediaPlaylist {
    /// Init segments (`is_map`) and media segments, in playlist order.
    pub segments: Vec<HlsSegment>,
    pub target_duration: f64,
    pub media_sequence: i64,
    pub discontinuity_sequence: i64,
    /// VOD or ended stream.
    pub is_end_list: bool,
    pub is_live: bool,
    pub version: i32,
    /// Last `#EXT-X-MAP` URI.
    pub map_uri: String,
    pub map_byterange: Option<ByteRange>,
    /// "VOD" / "EVENT" / "".
    pub playlist_type: String,
    // ── LL-HLS ──────────────────────────────────────────────────────
    /// `#EXT-X-PART-INF:PART-TARGET` (0 when not low-latency).
    pub part_target: f64,
    pub can_block_reload: bool,
    pub part_hold_back: f64,
    pub hold_back: f64,
    pub can_skip_until: f64,
    /// Parts of the segment still being produced (after the last full one).
    pub trailing_parts: Vec<HlsPart>,
    /// Media sequence number the trailing parts belong to.
    pub next_sequence_number: i64,
    pub preload_hints: Vec<HlsPreloadHint>,
}

impl Default for HlsMediaPlaylist {
    fn default() -> Self {
        Self {
            segments: Vec::new(),
            target_duration: 0.0,
            media_sequence: 0,
            discontinuity_sequence: 0,
            is_end_list: false,
            is_live: true,
            version: 0,
            map_uri: String::new(),
            map_byterange: None,
            playlist_type: String::new(),
            part_target: 0.0,
            can_block_reload: false,
            part_hold_back: 0.0,
            hold_back: 0.0,
            can_skip_until: 0.0,
            trailing_parts: Vec::new(),
            next_sequence_number: 0,
            preload_hints: Vec::new(),
        }
    }
}

impl HlsMediaPlaylist {
    /// Media segments only (no init segments).
    pub fn media_segments(&self) -> impl Iterator<Item = &HlsSegment> {
        self.segments.iter().filter(|s| !s.is_map)
    }
    pub fn is_low_latency(&self) -> bool {
        self.part_target > 0.0
    }
}

/// Audio rendition from `#EXT-X-MEDIA`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct HlsAudioRendition {
    pub group_id: String,
    pub name: String,
    /// Absolute URI ("" when the audio is muxed into the variant).
    pub uri: String,
    /// Original `#EXT-X-MEDIA` line.
    pub raw_line: String,
}

#[derive(Debug, Clone, Default)]
pub struct HlsMasterPlaylist {
    /// Sorted by height, highest first.
    pub variants: Vec<HlsVariant>,
    pub audio_renditions: Vec<HlsAudioRendition>,
}

impl HlsMasterPlaylist {
    pub fn has_split_audio(&self) -> bool {
        !self.audio_renditions.is_empty()
    }
    pub fn is_valid(&self) -> bool {
        !self.variants.is_empty()
    }
    /// First audio rendition with a URI in the variant's audio group.
    pub fn audio_for(&self, variant: &HlsVariant) -> Option<&HlsAudioRendition> {
        if variant.audio_group_id.is_empty() {
            return None;
        }
        self.audio_renditions
            .iter()
            .find(|a| a.group_id == variant.audio_group_id && !a.uri.is_empty())
    }
}

// ── URL utilities ───────────────────────────────────────────────────

/// Resolve a possibly relative URL against a base.
pub fn resolve_url(base: &str, relative: &str) -> String {
    if relative.is_empty() {
        return base.to_string();
    }
    if relative.starts_with("http://") || relative.starts_with("https://") {
        return relative.to_string();
    }
    // Protocol-relative
    if relative.starts_with("//") {
        let scheme = base.find("//").map(|p| &base[..p]).unwrap_or("https:");
        return format!("{scheme}{relative}");
    }
    let base_path = base.split(['?', '#']).next().unwrap_or(base);
    // Absolute path on the same host
    if relative.starts_with('/') {
        if let Some(scheme_end) = base.find("://") {
            let host_end =
                base_path[scheme_end + 3..].find('/').map(|p| p + scheme_end + 3).unwrap_or(base_path.len());
            return format!("{}{}", &base_path[..host_end], relative);
        }
        return relative.to_string();
    }
    // Only a slash after the authority counts as a directory separator.
    let authority_start = base_path.find("://").map(|p| p + 3).unwrap_or(0);
    match base_path[authority_start..].rfind('/') {
        Some(p) => format!("{}{}", &base_path[..authority_start + p + 1], relative),
        None => format!("{base_path}/{relative}"),
    }
}

/// Append the query parameters of `source_url` that `target_url` lacks.
pub fn inherit_query_params(source_url: &str, target_url: &str) -> String {
    let Some((_, source_query)) = source_url.split_once('?') else {
        return target_url.to_string();
    };
    let key_of = |param: &str| param.split('=').next().unwrap_or(param).to_string();
    let mut existing: BTreeSet<String> = target_url
        .split_once('?')
        .map(|(_, q)| q.split('&').map(key_of).collect())
        .unwrap_or_default();

    let mut result = target_url.to_string();
    for param in source_query.split('&').filter(|p| !p.is_empty()) {
        if !existing.insert(key_of(param)) {
            continue;
        }
        result.push(if result.contains('?') { '&' } else { '?' });
        result.push_str(param);
    }
    result
}

/// Value of one query parameter (raw, not percent-decoded).
pub fn query_param(url: &str, name: &str) -> Option<String> {
    let (_, query) = url.split_once('?')?;
    let query = query.split('#').next().unwrap_or(query);
    query.split('&').find_map(|p| {
        let (k, v) = p.split_once('=').unwrap_or((p, ""));
        (k == name).then(|| v.to_string())
    })
}

// ── Attribute lists ─────────────────────────────────────────────────

/// Parse an HLS attribute list (`A=1,B="x,y",C=YES`). Quotes are removed.
pub fn parse_attributes(list: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let bytes = list.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        while i < bytes.len() && (bytes[i] == b',' || bytes[i] == b' ') {
            i += 1;
        }
        let key_start = i;
        while i < bytes.len() && bytes[i] != b'=' && bytes[i] != b',' {
            i += 1;
        }
        let key = list[key_start..i].trim().to_string();
        if i >= bytes.len() || bytes[i] == b',' {
            if !key.is_empty() {
                out.push((key, String::new()));
            }
            continue;
        }
        i += 1; // '='
        let value = if i < bytes.len() && bytes[i] == b'"' {
            i += 1;
            let start = i;
            while i < bytes.len() && bytes[i] != b'"' {
                i += 1;
            }
            let v = list[start..i].to_string();
            i = (i + 1).min(bytes.len());
            v
        } else {
            let start = i;
            while i < bytes.len() && bytes[i] != b',' {
                i += 1;
            }
            list[start..i].trim().to_string()
        };
        if !key.is_empty() {
            out.push((key, value));
        }
    }
    out
}

struct Attrs(Vec<(String, String)>);

impl Attrs {
    /// Attributes of a tag line (`#EXT-X-FOO:attrs`).
    fn of_tag(line: &str) -> Self {
        Self(parse_attributes(line.split_once(':').map(|(_, a)| a).unwrap_or("")))
    }
    fn get(&self, name: &str) -> &str {
        self.0.iter().find(|(k, _)| k == name).map(|(_, v)| v.as_str()).unwrap_or("")
    }
    fn f64(&self, name: &str) -> f64 {
        leading_f64(self.get(name))
    }
    fn yes(&self, name: &str) -> bool {
        self.get(name) == "YES"
    }
}

/// Leading integer of a string (like `std::stoll`), 0 on failure.
fn leading_i64(s: &str) -> i64 {
    let s = s.trim_start();
    let end = s
        .char_indices()
        .find(|(i, c)| !(c.is_ascii_digit() || (*i == 0 && (*c == '-' || *c == '+'))))
        .map(|(i, _)| i)
        .unwrap_or(s.len());
    s[..end].parse().unwrap_or(0)
}

/// Leading decimal number of a string (like `std::stod`), 0 on failure.
fn leading_f64(s: &str) -> f64 {
    let s = s.trim_start();
    let mut end = 0;
    let mut seen_dot = false;
    for (i, c) in s.char_indices() {
        let ok = c.is_ascii_digit()
            || (i == 0 && (c == '-' || c == '+'))
            || (c == '.' && !std::mem::replace(&mut seen_dot, true));
        if !ok {
            break;
        }
        end = i + c.len_utf8();
    }
    s[..end].parse().unwrap_or(0.0)
}

/// Value after the colon of a tag line.
fn tag_value(line: &str) -> &str {
    line.split_once(':').map(|(_, v)| v.trim()).unwrap_or("")
}

/// Parse `<length>[@<offset>]`; a missing offset continues after the
/// previous range of the same resource.
fn parse_byterange(spec: &str, uri: &str, last_end: &mut HashMap<String, u64>) -> Option<ByteRange> {
    let spec = spec.trim();
    if spec.is_empty() {
        return None;
    }
    let (len, off) = match spec.split_once('@') {
        Some((l, o)) => (l, Some(o)),
        None => (spec, None),
    };
    let length = len.trim().parse::<u64>().ok()?;
    let offset = match off {
        Some(o) => o.trim().parse::<u64>().ok()?,
        None => last_end.get(uri).copied().unwrap_or(0),
    };
    last_end.insert(uri.to_string(), offset + length);
    Some(ByteRange { offset, length })
}

// ── Detection ───────────────────────────────────────────────────────

pub fn is_master_playlist(content: &str) -> bool {
    content.contains("#EXT-X-STREAM-INF")
}

// ── Master playlist ─────────────────────────────────────────────────

/// Parse a master playlist. Variant and audio URIs are made absolute and
/// inherit the master URL's query parameters (auth tokens).
pub fn parse_master(content: &str, base_url: &str) -> HlsMasterPlaylist {
    let mut master = HlsMasterPlaylist::default();
    let mut lines = content.lines().map(|l| l.trim_end_matches('\r'));

    while let Some(line) = lines.next() {
        if line.starts_with("#EXT-X-MEDIA:") || line.starts_with("#EXT-X-MEDIA :") {
            let a = Attrs::of_tag(line);
            if a.get("TYPE") == "AUDIO" {
                let uri = a.get("URI");
                master.audio_renditions.push(HlsAudioRendition {
                    group_id: a.get("GROUP-ID").to_string(),
                    name: a.get("NAME").to_string(),
                    uri: if uri.is_empty() {
                        String::new()
                    } else {
                        inherit_query_params(base_url, &resolve_url(base_url, uri))
                    },
                    raw_line: line.to_string(),
                });
            }
        }

        if line.starts_with("#EXT-X-STREAM-INF") {
            let a = Attrs::of_tag(line);
            let mut variant = HlsVariant {
                bandwidth: leading_i64(a.get("BANDWIDTH")).max(0) as u64,
                codecs: a.get("CODECS").to_string(),
                audio_group_id: a.get("AUDIO").to_string(),
                frame_rate: leading_f64(a.get("FRAME-RATE")) as f32,
                ..Default::default()
            };
            if let Some((w, h)) = a.get("RESOLUTION").split_once(['x', 'X']) {
                if let (Ok(w), Ok(h)) = (w.trim().parse::<u32>(), h.trim().parse::<u32>()) {
                    variant.width = w;
                    variant.height = h;
                }
            }
            // The next non-blank, non-tag line is the URI.
            let uri = lines.by_ref().map(str::trim).find(|l| !l.is_empty() && !l.starts_with('#'));
            if let Some(uri) = uri {
                variant.url = inherit_query_params(base_url, &resolve_url(base_url, uri));
                master.variants.push(variant);
            }
        }
    }

    // Height descending. Among equal heights the higher frame rate, then
    // the higher bandwidth comes first (MyFreeCams lists two 1080p
    // variants), then playlist order; selection takes the first match.
    master.variants.sort_by(|a, b| {
        b.height
            .cmp(&a.height)
            .then(b.frame_rate.total_cmp(&a.frame_rate))
            .then(b.bandwidth.cmp(&a.bandwidth))
    });
    master
}

// ── Media playlist ──────────────────────────────────────────────────

pub fn parse_media(content: &str, base_url: &str) -> HlsMediaPlaylist {
    let mut playlist = HlsMediaPlaylist::default();
    let mut current_duration = 0.0;
    let mut key_uri = String::new();
    let mut key_method = String::from("NONE");
    let mut key_iv = String::new();
    let mut seq_counter: i64 = 0;
    let mut pending_parts: Vec<HlsPart> = Vec::new();
    let mut pending_range: Option<String> = None;
    let mut pending_discontinuity = false;
    let mut pending_gap = false;
    let mut pending_pdt: Option<String> = None;
    let mut range_ends: HashMap<String, u64> = HashMap::new();

    for raw in content.lines() {
        let line = raw.trim_end_matches('\r');
        if line.is_empty() {
            continue;
        }
        if let Some(tag) = line.strip_prefix('#') {
            if tag.starts_with("EXT-X-VERSION") {
                playlist.version = leading_i64(tag_value(line)) as i32;
            } else if tag.starts_with("EXT-X-TARGETDURATION") {
                playlist.target_duration = leading_f64(tag_value(line));
            } else if tag.starts_with("EXT-X-MEDIA-SEQUENCE") {
                playlist.media_sequence = leading_i64(tag_value(line));
                seq_counter = playlist.media_sequence;
            } else if tag.starts_with("EXT-X-DISCONTINUITY-SEQUENCE") {
                playlist.discontinuity_sequence = leading_i64(tag_value(line));
            } else if tag.starts_with("EXT-X-DISCONTINUITY") {
                pending_discontinuity = true;
            } else if tag.starts_with("EXTINF:") {
                current_duration = leading_f64(tag_value(line));
            } else if tag.starts_with("EXT-X-ENDLIST") {
                playlist.is_end_list = true;
                playlist.is_live = false;
            } else if tag.starts_with("EXT-X-PLAYLIST-TYPE") {
                playlist.playlist_type = tag_value(line).to_string();
            } else if tag.starts_with("EXT-X-KEY") {
                let a = Attrs::of_tag(line);
                key_method = a.get("METHOD").to_string();
                key_iv = a.get("IV").to_string();
                key_uri = match a.get("URI") {
                    "" => String::new(),
                    uri => resolve_url(base_url, uri),
                };
            } else if tag.starts_with("EXT-X-MAP") {
                let a = Attrs::of_tag(line);
                let uri = a.get("URI");
                if !uri.is_empty() {
                    let map_uri = resolve_url(base_url, uri);
                    let byterange = parse_byterange(a.get("BYTERANGE"), &map_uri, &mut range_ends);
                    playlist.map_uri = map_uri.clone();
                    playlist.map_byterange = byterange;
                    playlist.segments.push(HlsSegment {
                        uri: map_uri.clone(),
                        is_map: true,
                        key_method: key_method.clone(),
                        key_uri: key_uri.clone(),
                        key_iv: key_iv.clone(),
                        byterange,
                        map_uri,
                        ..Default::default()
                    });
                }
            } else if tag.starts_with("EXT-X-BYTERANGE") {
                pending_range = Some(tag_value(line).to_string());
            } else if tag.starts_with("EXT-X-GAP") {
                pending_gap = true;
            } else if tag.starts_with("EXT-X-PROGRAM-DATE-TIME") {
                pending_pdt = Some(tag_value(line).to_string());
            } else if tag.starts_with("EXT-X-PART-INF") {
                playlist.part_target = Attrs::of_tag(line).f64("PART-TARGET");
            } else if tag.starts_with("EXT-X-PART:") {
                let a = Attrs::of_tag(line);
                let uri = a.get("URI");
                if !uri.is_empty() {
                    let uri = resolve_url(base_url, uri);
                    let byterange = parse_byterange(a.get("BYTERANGE"), &uri, &mut range_ends);
                    pending_parts.push(HlsPart {
                        uri,
                        duration: a.f64("DURATION"),
                        independent: a.yes("INDEPENDENT"),
                        gap: a.yes("GAP"),
                        byterange,
                    });
                }
            } else if tag.starts_with("EXT-X-PRELOAD-HINT") {
                let a = Attrs::of_tag(line);
                let uri = a.get("URI");
                if !uri.is_empty() {
                    playlist.preload_hints.push(HlsPreloadHint {
                        hint_type: a.get("TYPE").to_string(),
                        uri: resolve_url(base_url, uri),
                        byterange_start: a.get("BYTERANGE-START").parse().ok(),
                        byterange_length: a.get("BYTERANGE-LENGTH").parse().ok(),
                    });
                }
            } else if tag.starts_with("EXT-X-SERVER-CONTROL") {
                let a = Attrs::of_tag(line);
                playlist.can_block_reload = a.yes("CAN-BLOCK-RELOAD");
                playlist.part_hold_back = a.f64("PART-HOLD-BACK");
                playlist.hold_back = a.f64("HOLD-BACK");
                playlist.can_skip_until = a.f64("CAN-SKIP-UNTIL");
            }
            continue;
        }

        // Segment URI line
        let uri = resolve_url(base_url, line.trim());
        let byterange =
            pending_range.take().and_then(|spec| parse_byterange(&spec, &uri, &mut range_ends));
        playlist.segments.push(HlsSegment {
            uri,
            duration: current_duration,
            sequence_number: seq_counter,
            is_map: false,
            key_method: key_method.clone(),
            key_uri: key_uri.clone(),
            key_iv: key_iv.clone(),
            byterange,
            discontinuity: std::mem::take(&mut pending_discontinuity),
            gap: std::mem::take(&mut pending_gap),
            program_date_time: pending_pdt.take(),
            parts: std::mem::take(&mut pending_parts),
            map_uri: playlist.map_uri.clone(),
        });
        seq_counter += 1;
        current_duration = 0.0;
    }

    playlist.trailing_parts = pending_parts;
    playlist.next_sequence_number = seq_counter;
    playlist
}

// ── Variant selection ───────────────────────────────────────────────

/// Pick a variant by height. `master.variants` must be sorted by height
/// descending (as `parse_master` leaves it).
pub fn select_variant(
    master: &HlsMasterPlaylist,
    wanted_height: u32,
    pref: ResolutionPref,
) -> Option<HlsVariant> {
    let variants = &master.variants;
    let first = variants.first()?;
    // "Best" just takes the highest.
    if wanted_height >= 99999 {
        return Some(first.clone());
    }
    match pref {
        ResolutionPref::Exact => variants.iter().find(|v| v.height == wanted_height).cloned(),
        ResolutionPref::Closest => {
            let mut best: Option<&HlsVariant> = None;
            let mut best_diff = u32::MAX;
            for v in variants {
                let diff = v.height.abs_diff(wanted_height);
                if diff < best_diff {
                    best_diff = diff;
                    best = Some(v);
                }
            }
            best.cloned()
        }
        ResolutionPref::ExactOrLeastHigher => {
            // Lowest height that is high enough, then the best variant of
            // that height (the first one).
            let height = variants.iter().rev().find(|v| v.height >= wanted_height).map(|v| v.height);
            variants.iter().find(|v| Some(v.height) == height).or(Some(first)).cloned()
        }
        ResolutionPref::ExactOrHighestLower => variants
            .iter()
            .find(|v| v.height <= wanted_height)
            .or(variants.last())
            .cloned(),
    }
}

/// True for a clearly portrait picture (phone broadcast): taller than
/// wide with an aspect ratio under 0.85. Tiny sizes are codec
/// placeholders and never count.
pub fn is_portrait(width: u32, height: u32) -> bool {
    if width <= 100 || height <= 100 || height <= width {
        return false;
    }
    (width as f32 / height as f32) < 0.85
}

/// Index of the entry the resolution preference selects, given each
/// entry's (width, height). The short side is compared with
/// `wanted`, so portrait streams are judged like landscape ones.
pub fn select_by_short_side(
    sizes: &[(u32, u32)],
    wanted: u32,
    pref: ResolutionPref,
) -> Option<usize> {
    let mut with_diff: Vec<(usize, i64)> = sizes
        .iter()
        .enumerate()
        .map(|(i, &(w, h))| {
            let mut min_dim = w.min(h);
            if min_dim == 0 {
                min_dim = h;
            }
            (i, i64::from(min_dim) - i64::from(wanted))
        })
        .collect();
    with_diff.sort_by_key(|&(_, diff)| diff.abs());
    match pref {
        ResolutionPref::Exact => with_diff.first().filter(|(_, d)| *d == 0).map(|(i, _)| *i),
        ResolutionPref::Closest => with_diff.first().map(|(i, _)| *i),
        ResolutionPref::ExactOrLeastHigher => {
            with_diff.iter().find(|(_, d)| *d >= 0).map(|(i, _)| *i)
        }
        ResolutionPref::ExactOrHighestLower => {
            with_diff.iter().find(|(_, d)| *d <= 0).map(|(i, _)| *i)
        }
    }
}

/// Master playlist text with only the selected variant and its audio
/// group, all URLs absolute (for players that fetch the playlists
/// themselves and sync A/V through EXT-X-PROGRAM-DATE-TIME).
pub fn build_filtered_master(master: &HlsMasterPlaylist, selected: &HlsVariant) -> String {
    let mut out = String::from("#EXTM3U\n#EXT-X-VERSION:6\n#EXT-X-INDEPENDENT-SEGMENTS\n");
    if !selected.audio_group_id.is_empty() {
        for audio in &master.audio_renditions {
            if audio.group_id == selected.audio_group_id && !audio.uri.is_empty() {
                out.push_str(&format!(
                    "#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"{}\",NAME=\"{}\",DEFAULT=YES,AUTOSELECT=YES,FORCED=NO,CHANNELS=\"2\",URI=\"{}\"\n",
                    audio.group_id, audio.name, audio.uri
                ));
            }
        }
    }
    out.push_str(&format!(
        "#EXT-X-STREAM-INF:BANDWIDTH={},RESOLUTION={}x{}",
        selected.bandwidth, selected.width, selected.height
    ));
    if selected.frame_rate > 0.0 {
        out.push_str(&format!(",FRAME-RATE={:.3}", selected.frame_rate));
    }
    if !selected.codecs.is_empty() {
        out.push_str(&format!(",CODECS=\"{}\"", selected.codecs));
    }
    if !selected.audio_group_id.is_empty() {
        out.push_str(&format!(",AUDIO=\"{}\"", selected.audio_group_id));
    }
    out.push('\n');
    out.push_str(&selected.url);
    out.push('\n');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    // Chaturbate LL-HLS master (split audio), as served by the mmcdn edge.
    const CB_MASTER_URL: &str = "https://edge4-sea.live.mmcdn.com/v1/edge/streams/origin.somemodel.01M9N2F3D1TK54J405SNC21024/llhls.m3u8?token=eyJhbGciOiJSU0EtT0FFUC0yNTYifQ.abc";
    const CB_MASTER: &str = "#EXTM3U\r\n#EXT-X-VERSION:6\r\n#EXT-X-INDEPENDENT-SEGMENTS\r\n\
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"audio_aac_128\",NAME=\"Audio_200_5\",DEFAULT=YES,AUTOSELECT=YES,CHANNELS=\"2\",URI=\"/v1/edge/streams/origin.somemodel.01M9N2F3D1TK54J405SNC21024/chunklist_5_audio_6256775364592321990_llhls.m3u8?session=f6aa5a23\"\r\n\
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"audio_aac_96\",NAME=\"Audio_200_4\",DEFAULT=YES,AUTOSELECT=YES,CHANNELS=\"2\",URI=\"/v1/edge/streams/origin.somemodel.01M9N2F3D1TK54J405SNC21024/chunklist_4_audio_6256775364592321990_llhls.m3u8?session=f6aa5a23\"\r\n\
\r\n\r\n\
#EXT-X-STREAM-INF:BANDWIDTH=896000,RESOLUTION=640x360,FRAME-RATE=30.039,CODECS=\"avc1.42c01e,mp4a.40.2\",AUDIO=\"audio_aac_96\"\r\n\
/v1/edge/streams/origin.somemodel.01M9N2F3D1TK54J405SNC21024/chunklist_0_video_6256775364592321990_llhls.m3u8?session=f6aa5a23\r\n\
#EXT-X-STREAM-INF:BANDWIDTH=1696000,RESOLUTION=960x540,FRAME-RATE=30.039,CODECS=\"avc1.4d401f,mp4a.40.2\",AUDIO=\"audio_aac_96\"\r\n\
/v1/edge/streams/origin.somemodel.01M9N2F3D1TK54J405SNC21024/chunklist_1_video_6256775364592321990_llhls.m3u8?session=f6aa5a23\r\n\
#EXT-X-STREAM-INF:BANDWIDTH=3096000,RESOLUTION=1280x720,FRAME-RATE=30.039,CODECS=\"avc1.4d4020,mp4a.40.2\",AUDIO=\"audio_aac_96\"\r\n\
/v1/edge/streams/origin.somemodel.01M9N2F3D1TK54J405SNC21024/chunklist_2_video_6256775364592321990_llhls.m3u8?session=f6aa5a23\r\n\
#EXT-X-STREAM-INF:BANDWIDTH=5128000,RESOLUTION=1920x1080,FRAME-RATE=30.039,CODECS=\"avc1.640028,mp4a.40.2\",AUDIO=\"audio_aac_128\"\r\n\
/v1/edge/streams/origin.somemodel.01M9N2F3D1TK54J405SNC21024/chunklist_3_video_6256775364592321990_llhls.m3u8?session=f6aa5a23\r\n";

    const CB_MEDIA_URL: &str = "https://edge4-sea.live.mmcdn.com/v1/edge/streams/origin.somemodel.01M9N2F3D1TK54J405SNC21024/chunklist_1_video_6256775364592321990_llhls.m3u8?session=3542ae71&_HLS_msn=3804&_HLS_part=1";
    const CB_MEDIA: &str = "#EXTM3U
#EXT-X-VERSION:6
#EXT-X-TARGETDURATION:2
#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=YES,PART-HOLD-BACK=2.430000
#EXT-X-PART-INF:PART-TARGET=0.799000
#EXT-X-MEDIA-SEQUENCE:3800
#EXT-X-MAP:URI=\"/v1/edge/streams/origin.somemodel.01M9N2F3D1TK54J405SNC21024/init_1_video_6256775364592321990_llhls.m4s?session=3542ae71\"
#EXT-X-PROGRAM-DATE-TIME:2026-12-12T13:49:48.284+00:00
#EXTINF:1.665000,
/v1/edge/streams/origin.somemodel.01M9N2F3D1TK54J405SNC21024/seg_1_3800_video_6256775364592321990_llhls.m4s?session=3542ae71
#EXT-X-PROGRAM-DATE-TIME:2026-12-12T13:49:49.949+00:00
#EXT-X-PART:DURATION=0.799000,URI=\"/v1/edge/streams/origin.somemodel.01M9N2F3D1TK54J405SNC21024/part_1_3801_0_video_6256775364592321990_llhls.m4s?session=3542ae71\",INDEPENDENT=YES
#EXT-X-PART:DURATION=0.799000,URI=\"/v1/edge/streams/origin.somemodel.01M9N2F3D1TK54J405SNC21024/part_1_3801_1_video_6256775364592321990_llhls.m4s?session=3542ae71\"
#EXT-X-PART:DURATION=0.067000,URI=\"/v1/edge/streams/origin.somemodel.01M9N2F3D1TK54J405SNC21024/part_1_3801_2_video_6256775364592321990_llhls.m4s?session=3542ae71\"
#EXTINF:1.665000,
/v1/edge/streams/origin.somemodel.01M9N2F3D1TK54J405SNC21024/seg_1_3801_video_6256775364592321990_llhls.m4s?session=3542ae71
#EXT-X-PROGRAM-DATE-TIME:2026-12-12T13:49:51.613+00:00
#EXT-X-PART:DURATION=0.799000,URI=\"/v1/edge/streams/origin.somemodel.01M9N2F3D1TK54J405SNC21024/part_1_3802_0_video_6256775364592321990_llhls.m4s?session=3542ae71\",INDEPENDENT=YES
#EXT-X-PRELOAD-HINT:TYPE=PART,URI=\"/v1/edge/streams/origin.somemodel.01M9N2F3D1TK54J405SNC21024/part_1_3802_1_video_6256775364592321990_llhls.m4s?session=3542ae71\"
";

    #[test]
    fn master_with_split_audio() {
        assert!(is_master_playlist(CB_MASTER));
        let m = parse_master(CB_MASTER, CB_MASTER_URL);
        assert!(m.is_valid() && m.has_split_audio());
        assert_eq!(m.variants.len(), 4);
        assert_eq!(m.audio_renditions.len(), 2);
        // Sorted by height, highest first.
        let heights: Vec<_> = m.variants.iter().map(|v| v.height).collect();
        assert_eq!(heights, [1080, 720, 540, 360]);
        let top = &m.variants[0];
        assert_eq!((top.width, top.bandwidth), (1920, 5_128_000));
        assert_eq!(top.codecs, "avc1.640028,mp4a.40.2");
        assert_eq!(top.audio_group_id, "audio_aac_128");
        assert!((top.frame_rate - 30.039).abs() < 1e-3);
        // Absolute, with the variant's own query plus the master's token.
        assert_eq!(
            top.url,
            "https://edge4-sea.live.mmcdn.com/v1/edge/streams/origin.somemodel.01M9N2F3D1TK54J405SNC21024/chunklist_3_video_6256775364592321990_llhls.m3u8?session=f6aa5a23&token=eyJhbGciOiJSU0EtT0FFUC0yNTYifQ.abc"
        );
        let audio = m.audio_for(top).expect("audio rendition");
        assert_eq!(audio.name, "Audio_200_5");
        assert!(audio.uri.starts_with("https://edge4-sea.live.mmcdn.com/v1/edge/streams/"));
        assert!(audio.uri.contains("chunklist_5_audio_"));
        assert!(audio.raw_line.starts_with("#EXT-X-MEDIA:TYPE=AUDIO"));
    }

    #[test]
    fn stream_inf_without_bandwidth() {
        // BongaCams
        let text = "#EXTM3U\n#EXT-X-STREAM-INF:RESOLUTION=1280x720,CODECS=\"avc1.64001f,mp4a.40.2\"\nchunks_720.m3u8\n#EXT-X-STREAM-INF:RESOLUTION=640x360\nchunks_360.m3u8\n";
        let m = parse_master(text, "https://h/p/playlist.m3u8");
        assert_eq!(m.variants.len(), 2);
        assert_eq!((m.variants[0].bandwidth, m.variants[0].height), (0, 720));
        let v = select_variant(&m, 720, ResolutionPref::Closest).unwrap();
        assert_eq!(v.url, "https://h/p/chunks_720.m3u8");
    }

    #[test]
    fn equal_heights_prefer_frame_rate_then_bandwidth() {
        // MyFreeCams: two 1080p variants
        let text = "#EXTM3U\n\
            #EXT-X-STREAM-INF:BANDWIDTH=4928000,RESOLUTION=1920x1080,FRAME-RATE=30\nlow.m3u8\n\
            #EXT-X-STREAM-INF:BANDWIDTH=7328000,RESOLUTION=1920x1080,FRAME-RATE=60\nhigh.m3u8\n\
            #EXT-X-STREAM-INF:BANDWIDTH=6000000,RESOLUTION=1920x1080,FRAME-RATE=30\nmid.m3u8\n\
            #EXT-X-STREAM-INF:BANDWIDTH=1200000,RESOLUTION=1280x720\nsd.m3u8\n";
        let m = parse_master(text, "https://h/master.m3u8");
        let urls: Vec<&str> = m.variants.iter().map(|v| v.url.rsplit('/').next().unwrap()).collect();
        assert_eq!(urls, ["high.m3u8", "mid.m3u8", "low.m3u8", "sd.m3u8"]);
        for pref in [
            ResolutionPref::Exact,
            ResolutionPref::Closest,
            ResolutionPref::ExactOrLeastHigher,
            ResolutionPref::ExactOrHighestLower,
        ] {
            assert!(select_variant(&m, 1080, pref).unwrap().url.ends_with("high.m3u8"), "{pref:?}");
        }
        assert!(select_variant(&m, 900, ResolutionPref::ExactOrLeastHigher).unwrap().url.ends_with("high.m3u8"));
        let sizes: Vec<(u32, u32)> = m.variants.iter().map(|v| (v.width, v.height)).collect();
        assert_eq!(select_by_short_side(&sizes, 1080, ResolutionPref::Closest), Some(0));
    }

    #[test]
    fn average_bandwidth_is_not_bandwidth() {
        let text = "#EXTM3U\n#EXT-X-STREAM-INF:AVERAGE-BANDWIDTH=900,BANDWIDTH=1200,RESOLUTION=480x854,NAME=\"a,b\"\nv.m3u8\n";
        let m = parse_master(text, "https://h/p/master.m3u8");
        assert_eq!(m.variants[0].bandwidth, 1200);
        assert_eq!((m.variants[0].width, m.variants[0].height), (480, 854));
        assert_eq!(m.variants[0].url, "https://h/p/v.m3u8");
    }

    #[test]
    fn llhls_media_playlist() {
        assert!(!is_master_playlist(CB_MEDIA));
        let p = parse_media(CB_MEDIA, CB_MEDIA_URL);
        assert_eq!(p.version, 6);
        assert_eq!(p.target_duration, 2.0);
        assert_eq!(p.media_sequence, 3800);
        assert!(p.is_live && !p.is_end_list);
        assert!(p.is_low_latency());
        assert!((p.part_target - 0.799).abs() < 1e-9);
        assert!(p.can_block_reload);
        assert!((p.part_hold_back - 2.43).abs() < 1e-9);

        // init + 2 media segments
        assert_eq!(p.segments.len(), 3);
        assert!(p.segments[0].is_map);
        assert_eq!(
            p.map_uri,
            "https://edge4-sea.live.mmcdn.com/v1/edge/streams/origin.somemodel.01M9N2F3D1TK54J405SNC21024/init_1_video_6256775364592321990_llhls.m4s?session=3542ae71"
        );
        let media: Vec<_> = p.media_segments().collect();
        assert_eq!(media.len(), 2);
        assert_eq!(media[0].sequence_number, 3800);
        assert_eq!(media[1].sequence_number, 3801);
        assert!((media[0].duration - 1.665).abs() < 1e-9);
        assert_eq!(media[0].program_date_time.as_deref(), Some("2026-12-12T13:49:48.284+00:00"));
        assert!(media[0].parts.is_empty());
        assert_eq!(media[1].parts.len(), 3);
        assert!(media[1].parts[0].independent && !media[1].parts[1].independent);
        assert!(media[1].parts[2].uri.contains("part_1_3801_2_video"));
        assert_eq!(media[1].map_uri, p.map_uri);
        assert_eq!(media[1].key_method, "NONE");

        // Segment 3802 is still being produced.
        assert_eq!(p.next_sequence_number, 3802);
        assert_eq!(p.trailing_parts.len(), 1);
        assert!(p.trailing_parts[0].uri.contains("part_1_3802_0_video"));
        assert_eq!(p.preload_hints.len(), 1);
        assert_eq!(p.preload_hints[0].hint_type, "PART");
        assert!(p.preload_hints[0].uri.starts_with("https://edge4-sea.live.mmcdn.com/"));
    }

    #[test]
    fn vod_with_keys_byteranges_and_discontinuity() {
        let text = "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:6\n#EXT-X-PLAYLIST-TYPE:VOD\n\
#EXT-X-MAP:URI=\"main.mp4\",BYTERANGE=\"720@0\"\n\
#EXT-X-KEY:METHOD=AES-128,URI=\"key.bin\",IV=0x000102\n\
#EXTINF:6.0,\n#EXT-X-BYTERANGE:1000@720\nmain.mp4\n\
#EXTINF:5.5,title\n#EXT-X-BYTERANGE:500\nmain.mp4\n\
#EXT-X-DISCONTINUITY\n#EXT-X-KEY:METHOD=NONE\n\
#EXTINF:4,\nother.ts\n#EXT-X-ENDLIST\n";
        let p = parse_media(text, "https://cdn.example/a/b/index.m3u8?x=1");
        assert!(p.is_end_list && !p.is_live);
        assert_eq!(p.playlist_type, "VOD");
        assert_eq!(p.map_byterange, Some(ByteRange { offset: 0, length: 720 }));
        let s: Vec<_> = p.media_segments().collect();
        assert_eq!(s.len(), 3);
        assert_eq!(s[0].uri, "https://cdn.example/a/b/main.mp4");
        assert_eq!(s[0].byterange, Some(ByteRange { offset: 720, length: 1000 }));
        assert_eq!(s[0].byterange.map(|r| r.http_range()).as_deref(), Some("bytes=720-1719"));
        // No offset: continues after the previous range.
        assert_eq!(s[1].byterange, Some(ByteRange { offset: 1720, length: 500 }));
        assert_eq!(s[0].key_method, "AES-128");
        assert_eq!(s[0].key_uri, "https://cdn.example/a/b/key.bin");
        assert_eq!(s[0].key_iv, "0x000102");
        assert!(s[2].discontinuity && !s[1].discontinuity);
        assert_eq!(s[2].key_method, "NONE");
        assert_eq!(s[2].key_uri, "");
        assert_eq!(s[2].byterange, None);
        assert_eq!(s[2].sequence_number, 2);
        assert_eq!(s[2].duration, 4.0);
    }

    #[test]
    fn url_resolution() {
        let base = "https://h.example/a/b/list.m3u8?tok=1";
        assert_eq!(resolve_url(base, ""), base);
        assert_eq!(resolve_url(base, "http://o/x"), "http://o/x");
        assert_eq!(resolve_url(base, "//cdn/x.ts"), "https://cdn/x.ts");
        assert_eq!(resolve_url(base, "/root/x.ts"), "https://h.example/root/x.ts");
        assert_eq!(resolve_url(base, "seg.ts?a=1"), "https://h.example/a/b/seg.ts?a=1");
        assert_eq!(resolve_url("https://h.example", "x.ts"), "https://h.example/x.ts");
        assert_eq!(resolve_url("https://h.example", "/x.ts"), "https://h.example/x.ts");
    }

    #[test]
    fn query_inheritance() {
        assert_eq!(inherit_query_params("https://a/m.m3u8", "https://a/v.m3u8"), "https://a/v.m3u8");
        assert_eq!(
            inherit_query_params("https://a/m.m3u8?t=1&u=2", "https://a/v.m3u8"),
            "https://a/v.m3u8?t=1&u=2"
        );
        assert_eq!(
            inherit_query_params("https://a/m.m3u8?t=1&u=2&&flag", "https://a/v.m3u8?u=9"),
            "https://a/v.m3u8?u=9&t=1&flag"
        );
        assert_eq!(query_param("https://a/v.m3u8?psch=v2&pkey=K", "pkey").as_deref(), Some("K"));
        assert_eq!(query_param("https://a/v.m3u8?psch=v2", "pdkey"), None);
    }

    fn master(heights: &[u32]) -> HlsMasterPlaylist {
        let mut m = HlsMasterPlaylist::default();
        for h in heights {
            m.variants.push(HlsVariant { height: *h, width: h * 16 / 9, url: format!("{h}"), ..Default::default() });
        }
        m
    }

    #[test]
    fn variant_selection() {
        let m = master(&[1080, 720, 480, 240]);
        let pick = |h, p| select_variant(&m, h, p).map(|v| v.height);
        assert_eq!(pick(99999, ResolutionPref::Exact), Some(1080));
        assert_eq!(pick(720, ResolutionPref::Exact), Some(720));
        assert_eq!(pick(700, ResolutionPref::Exact), None);
        assert_eq!(pick(700, ResolutionPref::Closest), Some(720));
        assert_eq!(pick(500, ResolutionPref::ExactOrLeastHigher), Some(720));
        assert_eq!(pick(2000, ResolutionPref::ExactOrLeastHigher), Some(1080));
        assert_eq!(pick(500, ResolutionPref::ExactOrHighestLower), Some(480));
        assert_eq!(pick(100, ResolutionPref::ExactOrHighestLower), Some(240));
        assert!(select_variant(&HlsMasterPlaylist::default(), 720, ResolutionPref::Closest).is_none());
    }

    #[test]
    fn short_side_selection_handles_portrait() {
        // Portrait ladder: the short side is the width.
        let sizes = [(1080, 1920), (720, 1280), (480, 854)];
        assert_eq!(select_by_short_side(&sizes, 720, ResolutionPref::Exact), Some(1));
        assert_eq!(select_by_short_side(&sizes, 99999, ResolutionPref::Closest), Some(0));
        assert_eq!(select_by_short_side(&sizes, 600, ResolutionPref::ExactOrLeastHigher), Some(1));
        assert_eq!(select_by_short_side(&sizes, 600, ResolutionPref::ExactOrHighestLower), Some(2));
        assert_eq!(select_by_short_side(&sizes, 99999, ResolutionPref::ExactOrLeastHigher), None);
        assert_eq!(select_by_short_side(&sizes, 600, ResolutionPref::Exact), None);
        assert_eq!(select_by_short_side(&[], 600, ResolutionPref::Closest), None);
        assert!(is_portrait(720, 1280));
        assert!(!is_portrait(1280, 720));
        assert!(!is_portrait(1000, 1080)); // nearly square
        assert!(!is_portrait(90, 160)); // placeholder
    }

    #[test]
    fn filtered_master() {
        let m = parse_master(CB_MASTER, CB_MASTER_URL);
        let text = build_filtered_master(&m, &m.variants[0]);
        assert!(text.starts_with("#EXTM3U\n#EXT-X-VERSION:6\n#EXT-X-INDEPENDENT-SEGMENTS\n"));
        assert_eq!(text.matches("#EXT-X-MEDIA:").count(), 1);
        assert!(text.contains("GROUP-ID=\"audio_aac_128\",NAME=\"Audio_200_5\""));
        assert!(text.contains("#EXT-X-STREAM-INF:BANDWIDTH=5128000,RESOLUTION=1920x1080,FRAME-RATE=30.039,CODECS=\"avc1.640028,mp4a.40.2\",AUDIO=\"audio_aac_128\"\n"));
        // Round-trips through the parser.
        let again = parse_master(&text, "https://unused/");
        assert_eq!(again.variants.len(), 1);
        assert_eq!(again.variants[0].url, m.variants[0].url);
        assert_eq!(again.audio_renditions[0].uri, m.audio_renditions[0].uri);
    }
}
