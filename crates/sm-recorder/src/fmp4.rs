//! fMP4 box utilities for split audio/video (LL-HLS) recording.
//!
//! The feeder handles two separate fMP4 streams (video + audio). Their
//! init segments (ftyp+moov) are merged into one that describes both
//! tracks, and every audio fragment gets its moof/traf/tfhd track id
//! patched, so the muxer sees a single fragmented MP4.

fn read_u32(p: &[u8]) -> u32 {
    u32::from_be_bytes([p[0], p[1], p[2], p[3]])
}

fn write_u32(p: &mut [u8], v: u32) {
    p[..4].copy_from_slice(&v.to_be_bytes());
}

/// Find a box at the current container level. Returns (offset, size).
fn find_box(data: &[u8], kind: &[u8; 4]) -> Option<(usize, usize)> {
    let mut pos = 0usize;
    while pos + 8 <= data.len() {
        let sz = read_u32(&data[pos..]) as usize;
        if sz < 8 || pos + sz > data.len() {
            break;
        }
        if &data[pos + 4..pos + 8] == kind {
            return Some((pos, sz));
        }
        pos += sz;
    }
    None
}

fn sub<'a>(data: &'a [u8], kind: &[u8; 4]) -> Option<&'a [u8]> {
    find_box(data, kind).map(|(o, s)| &data[o..o + s])
}

fn patch_tkhd_track_id(trak: &mut [u8], id: u32) {
    let Some((off, size)) = find_box(&trak[8..], b"tkhd") else { return };
    if size < 24 {
        return;
    }
    let body = &mut trak[8 + off + 8..8 + off + size];
    // v0: version+flags(4) creation(4) mod(4) track_id(4); v1 uses 8-byte times
    let o = if body[0] == 0 { 12 } else { 20 };
    if o + 4 <= body.len() {
        write_u32(&mut body[o..], id);
    }
}

fn patch_mvhd_next_track_id(mvhd: &mut [u8], next: u32) {
    if mvhd.len() <= 8 {
        return;
    }
    let body = &mut mvhd[8..];
    // next_track_ID is the last field of mvhd.
    let o = if body[0] == 0 { 96 } else { 108 };
    if o + 4 <= body.len() {
        write_u32(&mut body[o..], next);
    }
}

/// Merge video + audio init segments into one init with both tracks.
/// Video keeps its track id, audio gets `audio_track_id`.
pub fn merge_init_segments(video_init: &[u8], audio_init: &[u8], audio_track_id: u32) -> Option<Vec<u8>> {
    let ftyp = sub(video_init, b"ftyp")?;
    let v_moov = sub(video_init, b"moov")?;
    if v_moov.len() < 16 {
        return None;
    }
    let v_body = &v_moov[8..];
    let mvhd = sub(v_body, b"mvhd")?;
    let v_trak = sub(v_body, b"trak")?;
    let v_mvex = sub(v_body, b"mvex")?;
    let v_trex = sub(&v_mvex[8..], b"trex")?;

    let a_moov = sub(audio_init, b"moov")?;
    if a_moov.len() < 16 {
        return None;
    }
    let a_trak = sub(&a_moov[8..], b"trak")?;
    let a_mvex = sub(&a_moov[8..], b"mvex")?;
    let a_trex = sub(&a_mvex[8..], b"trex")?;

    let mut p_mvhd = mvhd.to_vec();
    patch_mvhd_next_track_id(&mut p_mvhd, audio_track_id + 1);
    let mut p_a_trak = a_trak.to_vec();
    patch_tkhd_track_id(&mut p_a_trak, audio_track_id);
    let mut p_a_trex = a_trex.to_vec();
    if p_a_trex.len() >= 16 {
        // trex body: version/flags(4) + track_ID(4)
        write_u32(&mut p_a_trex[12..], audio_track_id);
    }

    let mvex_size = 8 + v_trex.len() + p_a_trex.len();
    let moov_size = 8 + p_mvhd.len() + v_trak.len() + p_a_trak.len() + mvex_size;
    let mut out = Vec::with_capacity(ftyp.len() + moov_size);
    out.extend_from_slice(ftyp);
    out.extend_from_slice(&(moov_size as u32).to_be_bytes());
    out.extend_from_slice(b"moov");
    out.extend_from_slice(&p_mvhd);
    out.extend_from_slice(v_trak);
    out.extend_from_slice(&p_a_trak);
    out.extend_from_slice(&(mvex_size as u32).to_be_bytes());
    out.extend_from_slice(b"mvex");
    out.extend_from_slice(v_trex);
    out.extend_from_slice(&p_a_trex);
    Some(out)
}

/// Patch the track id of EVERY moof/traf/tfhd in a segment.
///
/// LL-HLS full segments are the concatenation of their parts (moof+mdat
/// repeated). Patching only the first fragment leaves the rest on track 1
/// and a demuxer drops them, losing every other chunk of audio.
pub fn patch_segment_track_id(segment: &mut [u8], id: u32) {
    let len = segment.len();
    let mut pos = 0usize;
    while pos + 8 <= len {
        let sz = read_u32(&segment[pos..]) as usize;
        if sz < 8 || pos + sz > len {
            break;
        }
        if &segment[pos + 4..pos + 8] == b"moof" {
            let moof_end = pos + sz;
            let mut tpos = pos + 8;
            while tpos + 8 <= moof_end {
                let tsz = read_u32(&segment[tpos..]) as usize;
                if tsz < 8 || tpos + tsz > moof_end {
                    break;
                }
                if &segment[tpos + 4..tpos + 8] == b"traf" && tsz >= 16 {
                    if let Some((off, fsz)) = find_box(&segment[tpos + 8..tpos + tsz], b"tfhd") {
                        if fsz >= 16 {
                            // tfhd body: version/flags(4) + track_ID(4)
                            write_u32(&mut segment[tpos + 8 + off + 12..], id);
                        }
                    }
                }
                tpos += tsz;
            }
        }
        pos += sz;
    }
}

/// Display size of the first video track of an init segment, read from
/// tkhd (16.16 fixed point). Lets the recorder know the real resolution
/// before the muxer has seen a frame.
pub fn video_dimensions(init: &[u8]) -> Option<(u32, u32)> {
    let moov = sub(init, b"moov")?;
    let mut body = &moov[8..];
    while let Some((off, size)) = find_box(body, b"trak") {
        let trak = &body[off..off + size];
        if let Some(tkhd) = sub(&trak[8..], b"tkhd") {
            let b = &tkhd[8..];
            let o = if b.first() == Some(&0) { 76 } else { 88 };
            if b.len() >= o + 8 {
                let w = read_u32(&b[o..]) >> 16;
                let h = read_u32(&b[o + 4..]) >> 16;
                if w > 0 && h > 0 {
                    return Some((w, h));
                }
            }
        }
        body = &body[off + size..];
    }
    None
}

// ── Track description and timeline continuity ───────────────────────

/// What the recorder needs to know about one track of an init segment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrackInfo {
    pub id: u32,
    pub timescale: u32,
    /// `trex` default sample duration (0 when absent).
    pub default_duration: u32,
    pub video: bool,
    /// Codec identity: sample entry type, frame size / audio layout and
    /// the codec configuration boxes. Bitrate hints and encoder names are
    /// left out, they change between sessions without affecting decoding.
    pub codec: Vec<u8>,
}

fn codec_key(stsd: &[u8], video: bool) -> Vec<u8> {
    let mut key = Vec::new();
    // stsd: header(8) version/flags(4) entry_count(4), then sample entries
    let Some(entries) = stsd.get(16..) else { return key };
    let mut pos = 0usize;
    while pos + 8 <= entries.len() {
        let size = read_u32(&entries[pos..]) as usize;
        if size < 8 || pos + size > entries.len() {
            break;
        }
        let entry = &entries[pos..pos + size];
        key.extend_from_slice(&entry[4..8]);
        // fixed part: 86 bytes for video, 36 for audio (version 0)
        let fixed = if video { 86 } else { 36 };
        if entry.len() >= fixed {
            if video {
                key.extend_from_slice(&entry[32..36]); // width, height
            } else {
                key.extend_from_slice(&entry[24..28]); // channels, sample size
                key.extend_from_slice(&entry[32..36]); // sample rate
            }
            if video {
                let mut c = fixed;
                while c + 8 <= entry.len() {
                    let cs = read_u32(&entry[c..]) as usize;
                    if cs < 8 || c + cs > entry.len() {
                        break;
                    }
                    if &entry[c + 4..c + 8] != b"btrt" {
                        key.extend_from_slice(&entry[c..c + cs]);
                    }
                    c += cs;
                }
            }
        }
        pos += size;
    }
    key
}

/// Tracks of an init segment, in file order. Empty for anything that is
/// not an fMP4 init segment.
pub fn tracks(init: &[u8]) -> Vec<TrackInfo> {
    let mut out = Vec::new();
    let Some(moov) = sub(init, b"moov") else { return out };
    let moov_body = &moov[8..];
    let mut body = moov_body;
    while let Some((off, size)) = find_box(body, b"trak") {
        let trak = &body[off + 8..off + size];
        body = &body[off + size..];
        let Some(tkhd) = sub(trak, b"tkhd") else { continue };
        let tb = &tkhd[8..];
        let o = if tb.first() == Some(&0) { 12 } else { 20 };
        if tb.len() < o + 4 {
            continue;
        }
        let id = read_u32(&tb[o..]);
        let Some(mdia) = sub(trak, b"mdia") else { continue };
        let mdia = &mdia[8..];
        let timescale = sub(mdia, b"mdhd")
            .map(|m| &m[8..])
            .and_then(|m| {
                let o = if m.first() == Some(&0) { 12 } else { 20 };
                (m.len() >= o + 4).then(|| read_u32(&m[o..]))
            })
            .unwrap_or(0);
        let video = sub(mdia, b"hdlr").map(|h| h.len() >= 20 && &h[16..20] == b"vide").unwrap_or(false);
        let codec = sub(mdia, b"minf")
            .and_then(|minf| sub(&minf[8..], b"stbl"))
            .and_then(|stbl| sub(&stbl[8..], b"stsd"))
            .map(|stsd| codec_key(stsd, video))
            .unwrap_or_default();
        out.push(TrackInfo { id, timescale, default_duration: 0, video, codec });
    }
    if let Some(mvex) = sub(moov_body, b"mvex") {
        let mut body = &mvex[8..];
        while let Some((off, size)) = find_box(body, b"trex") {
            let t = &body[off + 8..off + size];
            if t.len() >= 16 {
                let id = read_u32(&t[4..]);
                if let Some(track) = out.iter_mut().find(|k| k.id == id) {
                    track.default_duration = read_u32(&t[12..]);
                }
            }
            body = &body[off + size..];
        }
    }
    out
}

/// True when a track uses protected sample entries (`encv` / `enca`):
/// common encryption, i.e. DRM. Such media cannot be recorded.
pub fn is_encrypted(tracks: &[TrackInfo]) -> bool {
    tracks.iter().any(|t| t.codec.starts_with(b"encv") || t.codec.starts_with(b"enca"))
}

/// True when fragments described by `new` can follow fragments described
/// by `old` in the same demuxer session: same track ids and same codecs.
/// `new` may describe fewer tracks (a video-only init of a split stream).
pub fn compatible(old: &[TrackInfo], new: &[TrackInfo]) -> bool {
    !new.is_empty()
        && new.len() <= old.len()
        && new.iter().all(|n| old.iter().any(|o| o.id == n.id && o.video == n.video && o.codec == n.codec && !n.codec.is_empty()))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RebaseError {
    /// A 32-bit `tfdt` cannot hold the continued timeline.
    Overflow,
}

#[derive(Debug, Clone, Copy, Default)]
struct Clock {
    timescale: u32,
    default_duration: u32,
    /// End of the last fragment written, in output ticks.
    end: Option<u64>,
    /// Added to every `tfdt` of this track.
    offset: i64,
}

/// Keeps the decode timeline of an fMP4 byte stream monotonic across
/// source changes by rewriting `tfdt` (baseMediaDecodeTime).
///
/// A reconnect usually lands on a stream whose timestamps restarted or
/// jumped. Anchoring it here keeps the fMP4 stream itself continuous, so the first
/// segment after a discontinuity is anchored to the end of what was
/// already written and every later one is shifted by the same amount.
/// All tracks share one shift (in seconds), which keeps audio and video
/// in sync.
#[derive(Debug, Default)]
pub struct Rebaser {
    clocks: Vec<(u32, Clock)>,
    pending: bool,
}

/// Tolerated jump inside one connection: a few lost segments stay a gap,
/// anything bigger (or any step backwards) is a new timeline.
const MAX_FORWARD_GAP_SEC: f64 = 30.0;
const MAX_BACKWARD_SEC: f64 = 1.0;

struct Fragment {
    track: u32,
    /// Offset of the `tfdt` payload (version byte).
    tfdt: usize,
    base: u64,
    duration: u64,
}

impl Rebaser {
    /// Describe the tracks of the fragments that follow. Timeline ends of
    /// known track ids are kept (converted when the timescale changed).
    pub fn set_tracks(&mut self, tracks: &[TrackInfo]) {
        for t in tracks {
            if t.timescale == 0 {
                continue;
            }
            match self.clocks.iter_mut().find(|(id, _)| *id == t.id) {
                Some((_, c)) => {
                    if c.timescale != t.timescale {
                        c.end = c.end.map(|e| (e as u128 * t.timescale as u128 / c.timescale.max(1) as u128) as u64);
                        c.timescale = t.timescale;
                        self.pending = true;
                    }
                    c.default_duration = t.default_duration;
                }
                None => self.clocks.push((t.id, Clock { timescale: t.timescale, default_duration: t.default_duration, end: None, offset: 0 })),
            }
        }
    }

    /// The next segment starts a new source timeline: anchor it to the
    /// end of what was written so far.
    pub fn discontinuity(&mut self) {
        self.pending = true;
    }

    /// End of the written timeline in seconds (latest track).
    pub fn end_seconds(&self) -> Option<f64> {
        self.clocks.iter().filter_map(|(_, c)| c.end.map(|e| e as f64 / c.timescale as f64)).fold(None, |a, b| Some(a.map_or(b, |a: f64| a.max(b))))
    }

    fn scan(&self, segment: &mut [u8]) -> Vec<Fragment> {
        let mut out = Vec::new();
        let len = segment.len();
        let mut pos = 0usize;
        while pos + 8 <= len {
            let sz = read_u32(&segment[pos..]) as usize;
            if sz < 8 || pos + sz > len {
                break;
            }
            let kind = [segment[pos + 4], segment[pos + 5], segment[pos + 6], segment[pos + 7]];
            if &kind == b"sidx" {
                // Its timestamps would contradict the rewritten tfdt.
                segment[pos + 4..pos + 8].copy_from_slice(b"free");
            } else if &kind == b"moof" {
                let moof_end = pos + sz;
                let mut tpos = pos + 8;
                while tpos + 8 <= moof_end {
                    let tsz = read_u32(&segment[tpos..]) as usize;
                    if tsz < 8 || tpos + tsz > moof_end {
                        break;
                    }
                    if &segment[tpos + 4..tpos + 8] == b"traf" {
                        if let Some(f) = self.scan_traf(segment, tpos + 8, tpos + tsz) {
                            out.push(f);
                        }
                    }
                    tpos += tsz;
                }
            }
            pos += sz;
        }
        out
    }

    fn scan_traf(&self, data: &[u8], start: usize, end: usize) -> Option<Fragment> {
        let mut track = 0u32;
        let mut tfdt = None;
        let mut default_duration = 0u64;
        let mut duration = 0u64;
        let mut pos = start;
        while pos + 8 <= end {
            let sz = read_u32(&data[pos..]) as usize;
            if sz < 8 || pos + sz > end {
                break;
            }
            let body = &data[pos + 8..pos + sz];
            match &data[pos + 4..pos + 8] {
                b"tfhd" if body.len() >= 8 => {
                    let flags = read_u32(body) & 0x00FF_FFFF;
                    track = read_u32(&body[4..]);
                    let mut o = 8;
                    if flags & 0x1 != 0 {
                        o += 8;
                    }
                    if flags & 0x2 != 0 {
                        o += 4;
                    }
                    if flags & 0x8 != 0 && body.len() >= o + 4 {
                        default_duration = read_u32(&body[o..]) as u64;
                    }
                }
                b"tfdt" if body.len() >= 8 => {
                    let v1 = body[0] == 1;
                    if v1 && body.len() >= 12 {
                        tfdt = Some((pos + 8, u64::from_be_bytes(body[4..12].try_into().unwrap())));
                    } else if !v1 {
                        tfdt = Some((pos + 8, read_u32(&body[4..]) as u64));
                    }
                }
                b"trun" if body.len() >= 8 => {
                    let flags = read_u32(body) & 0x00FF_FFFF;
                    let count = read_u32(&body[4..]) as u64;
                    if flags & 0x100 == 0 {
                        let per = if default_duration > 0 { default_duration } else { self.clock(track).map(|c| c.default_duration as u64).unwrap_or(0) };
                        duration += per * count;
                    } else {
                        let mut o = 8 + if flags & 0x1 != 0 { 4 } else { 0 } + if flags & 0x4 != 0 { 4 } else { 0 };
                        let stride = 4 + [0x200u32, 0x400, 0x800].iter().filter(|f| flags & **f != 0).count() * 4;
                        for _ in 0..count {
                            if body.len() < o + 4 {
                                break;
                            }
                            duration += read_u32(&body[o..]) as u64;
                            o += stride;
                        }
                    }
                }
                _ => {}
            }
            pos += sz;
        }
        let (tfdt, base) = tfdt?;
        Some(Fragment { track, tfdt, base, duration })
    }

    fn clock(&self, track: u32) -> Option<&Clock> {
        self.clocks.iter().find(|(id, _)| *id == track).map(|(_, c)| c)
    }

    /// Rewrite the timestamps of one media segment (any number of
    /// moof+mdat pairs) in place and advance the timeline.
    pub fn process(&mut self, segment: &mut [u8]) -> Result<(), RebaseError> {
        let fragments = self.scan(segment);
        if fragments.is_empty() {
            return Ok(());
        }
        // First fragment of each track decides whether this segment
        // continues the timeline.
        let mut firsts: Vec<(u32, u64)> = Vec::new();
        for f in &fragments {
            if !firsts.iter().any(|(t, _)| *t == f.track) {
                firsts.push((f.track, f.base));
            }
        }
        let mut anchor = self.pending;
        if !anchor {
            for (track, base) in &firsts {
                let Some(c) = self.clock(*track) else { continue };
                let Some(end) = c.end else { continue };
                let delta = (*base as i128 + c.offset as i128 - end as i128) as f64 / c.timescale as f64;
                if !(-MAX_BACKWARD_SEC..=MAX_FORWARD_GAP_SEC).contains(&delta) {
                    anchor = true;
                }
            }
        }
        if anchor {
            let global_end = self.end_seconds();
            // The shift that puts every track at or after its own end.
            let mut shift: Option<f64> = None;
            for (track, base) in &firsts {
                let Some(c) = self.clock(*track) else { continue };
                let end = c.end.map(|e| e as f64 / c.timescale as f64).or(global_end);
                if let Some(end) = end {
                    let s = end - *base as f64 / c.timescale as f64;
                    shift = Some(shift.map_or(s, |v| v.max(s)));
                }
            }
            if let Some(shift) = shift {
                for (_, c) in &mut self.clocks {
                    c.offset = (shift * c.timescale as f64).round() as i64;
                }
            }
            self.pending = false;
        }
        for f in &fragments {
            let Some((_, c)) = self.clocks.iter_mut().find(|(id, _)| *id == f.track) else { continue };
            let new = (f.base as i128 + c.offset as i128).max(0) as u64;
            if segment[f.tfdt] == 1 {
                segment[f.tfdt + 4..f.tfdt + 12].copy_from_slice(&new.to_be_bytes());
            } else {
                if new > u32::MAX as u64 {
                    return Err(RebaseError::Overflow);
                }
                write_u32(&mut segment[f.tfdt + 4..], new as u32);
            }
            let end = new + f.duration;
            c.end = Some(c.end.map_or(end, |e| e.max(end)));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn boxed(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut v = ((body.len() + 8) as u32).to_be_bytes().to_vec();
        v.extend_from_slice(kind);
        v.extend_from_slice(body);
        v
    }

    fn tkhd(id: u32, w: u32, h: u32) -> Vec<u8> {
        let mut b = vec![0u8; 84];
        b[12..16].copy_from_slice(&id.to_be_bytes());
        b[76..80].copy_from_slice(&(w << 16).to_be_bytes());
        b[80..84].copy_from_slice(&(h << 16).to_be_bytes());
        boxed(b"tkhd", &b)
    }

    fn trex(id: u32) -> Vec<u8> {
        let mut b = vec![0u8; 24];
        b[4..8].copy_from_slice(&id.to_be_bytes());
        boxed(b"trex", &b)
    }

    fn init(w: u32, h: u32) -> Vec<u8> {
        let mut mvhd = vec![0u8; 100];
        mvhd[96..100].copy_from_slice(&2u32.to_be_bytes());
        let moov = [boxed(b"mvhd", &mvhd), boxed(b"trak", &tkhd(1, w, h)), boxed(b"mvex", &trex(1))].concat();
        [boxed(b"ftyp", b"iso5\0\0\0\0"), boxed(b"moov", &moov)].concat()
    }

    #[test]
    fn merges_two_inits_and_renumbers_audio() {
        let merged = merge_init_segments(&init(1280, 720), &init(0, 0), 2).expect("merge");
        let moov = sub(&merged, b"moov").unwrap();
        assert_eq!(read_u32(moov) as usize, moov.len());
        let body = &moov[8..];
        let mvhd = sub(body, b"mvhd").unwrap();
        assert_eq!(read_u32(&mvhd[8 + 96..]), 3);
        // second trak is the audio one, now track 2
        let (o1, s1) = find_box(body, b"trak").unwrap();
        let (o2, s2) = find_box(&body[o1 + s1..], b"trak").unwrap();
        let a_trak = &body[o1 + s1 + o2..o1 + s1 + o2 + s2];
        let a_tkhd = sub(&a_trak[8..], b"tkhd").unwrap();
        assert_eq!(read_u32(&a_tkhd[8 + 12..]), 2);
        let mvex = sub(body, b"mvex").unwrap();
        let (t1, ts1) = find_box(&mvex[8..], b"trex").unwrap();
        let second = &mvex[8 + t1 + ts1..];
        assert_eq!(read_u32(&second[12..]), 2);
        assert_eq!(video_dimensions(&merged), Some((1280, 720)));
    }

    #[test]
    fn patches_every_fragment() {
        let frag = |id: u32| {
            let mut tfhd = vec![0u8; 8];
            tfhd[4..8].copy_from_slice(&id.to_be_bytes());
            let traf = boxed(b"traf", &boxed(b"tfhd", &tfhd));
            [boxed(b"moof", &traf), boxed(b"mdat", b"xxxx")].concat()
        };
        let mut seg = [frag(1), frag(1)].concat();
        patch_segment_track_id(&mut seg, 2);
        assert_eq!(seg, [frag(2), frag(2)].concat());
    }

    /// Init with one video track (timescale 1000) and one audio track
    /// (timescale 48000), codec config `cfg` in the video sample entry.
    fn av_init(cfg: &[u8], bitrate: u32) -> Vec<u8> {
        let trak = |id: u32, video: bool, timescale: u32| {
            let mut mdhd = vec![0u8; 24];
            mdhd[12..16].copy_from_slice(&timescale.to_be_bytes());
            let mut hdlr = vec![0u8; 24];
            hdlr[8..12].copy_from_slice(if video { b"vide" } else { b"soun" });
            let entry = if video {
                let mut e = vec![0u8; 78];
                e[24..26].copy_from_slice(&1280u16.to_be_bytes());
                e[26..28].copy_from_slice(&720u16.to_be_bytes());
                e.extend(boxed(b"avcC", cfg));
                e.extend(boxed(b"btrt", &bitrate.to_be_bytes()));
                boxed(b"avc1", &e)
            } else {
                let mut e = vec![0u8; 28];
                e[17] = 2;
                e[24..26].copy_from_slice(&48000u16.to_be_bytes());
                e.extend(boxed(b"esds", &bitrate.to_be_bytes()));
                boxed(b"mp4a", &e)
            };
            let stsd = boxed(b"stsd", &[vec![0, 0, 0, 0, 0, 0, 0, 1], entry].concat());
            let minf = boxed(b"minf", &boxed(b"stbl", &stsd));
            let mdia = boxed(b"mdia", &[boxed(b"mdhd", &mdhd), boxed(b"hdlr", &hdlr), minf].concat());
            boxed(b"trak", &[tkhd(id, 1280, 720), mdia].concat())
        };
        let mut t2 = trex(2);
        t2[8 + 12..8 + 16].copy_from_slice(&1024u32.to_be_bytes());
        let moov = [boxed(b"mvhd", &[0u8; 100]), trak(1, true, 1000), trak(2, false, 48000), boxed(b"mvex", &[trex(1), t2].concat())].concat();
        [boxed(b"ftyp", b"iso5\0\0\0\0"), boxed(b"moov", &moov)].concat()
    }

    /// moof+mdat with one traf: explicit per-sample durations for video,
    /// the trex default for audio.
    fn fragment(track: u32, base: u64, v1: bool, samples: &[u32]) -> Vec<u8> {
        let mut tfhd = vec![0u8; 8];
        tfhd[4..8].copy_from_slice(&track.to_be_bytes());
        let tfdt = if v1 { [vec![1, 0, 0, 0], base.to_be_bytes().to_vec()].concat() } else { [vec![0, 0, 0, 0], (base as u32).to_be_bytes().to_vec()].concat() };
        let explicit = track == 1;
        let mut trun = vec![0, 0, if explicit { 1 } else { 0 }, 1];
        trun.extend((samples.len() as u32).to_be_bytes());
        trun.extend(0u32.to_be_bytes()); // data offset
        if explicit {
            for s in samples {
                trun.extend(s.to_be_bytes());
            }
        }
        let traf = boxed(b"traf", &[boxed(b"tfhd", &tfhd), boxed(b"tfdt", &tfdt), boxed(b"trun", &trun)].concat());
        [boxed(b"moof", &traf), boxed(b"mdat", b"data")].concat()
    }

    fn bases(segment: &[u8]) -> Vec<u64> {
        let mut seg = segment.to_vec();
        Rebaser::default().scan(&mut seg).iter().map(|f| f.base).collect()
    }

    #[test]
    fn reads_tracks_and_compares_codecs() {
        let a = tracks(&av_init(b"sps-pps-1", 1000));
        assert_eq!(a.len(), 2);
        assert_eq!((a[0].id, a[0].timescale, a[0].video), (1, 1000, true));
        assert_eq!((a[1].id, a[1].timescale, a[1].video, a[1].default_duration), (2, 48000, false, 1024));
        // a different bitrate hint is the same stream
        assert!(compatible(&a, &tracks(&av_init(b"sps-pps-1", 2500))));
        // new parameter sets are not
        assert!(!compatible(&a, &tracks(&av_init(b"sps-pps-2", 1000))));
        // video-only init of a split stream against the merged one
        assert!(compatible(&a, &a[..1]));
        assert!(!compatible(&a[..1], &a));
        assert!(!compatible(&a, &[]));
        assert!(tracks(b"garbage").is_empty());
    }

    #[test]
    fn rebaser_keeps_a_continuous_stream_untouched() {
        let mut r = Rebaser::default();
        r.set_tracks(&tracks(&av_init(b"c", 0)));
        for i in 0..5u64 {
            let original = [fragment(1, 90_000 + i * 1000, true, &[500, 500]), fragment(2, (90 + i) * 48_000, true, &[0; 46])].concat();
            let mut seg = original.clone();
            r.process(&mut seg).unwrap();
            assert_eq!(seg, original);
        }
        // 95 s of video; the audio ends slightly before it
        assert_eq!(r.end_seconds(), Some(95.0));
        // one lost segment stays a gap
        let mut seg = fragment(1, 97_000, true, &[1000]);
        r.process(&mut seg).unwrap();
        assert_eq!(bases(&seg), vec![97_000]);
    }

    #[test]
    fn rebaser_closes_the_gap_after_a_reconnect() {
        let mut r = Rebaser::default();
        let info = tracks(&av_init(b"c", 0));
        r.set_tracks(&info);
        let mut seg = [fragment(1, 50_000, true, &[1000]), fragment(2, 50 * 48_000, true, &[0; 47])].concat();
        r.process(&mut seg).unwrap();
        // video ends at 51.000 s, audio at 51.0027 s (47 * 1024 samples)

        // new session: timestamps restart near zero, audio starts 10 ms early
        r.set_tracks(&info);
        r.discontinuity();
        let mut seg = [fragment(1, 20, false, &[1000]), fragment(2, 480, false, &[0; 47])].concat();
        r.process(&mut seg).unwrap();
        let b = bases(&seg);
        // every track continues at or after its own end, within a few ms
        assert!(b[0] >= 51_000 && b[0] <= 51_020, "video {}", b[0]);
        let audio_end = 50 * 48_000 + 47 * 1024;
        assert!(b[1] >= audio_end && b[1] <= audio_end + 960, "audio {}", b[1]);
        // A/V offset of the new stream is preserved (10 ms)
        let av = b[0] as f64 / 1000.0 - b[1] as f64 / 48_000.0;
        assert!((av - 0.010).abs() < 0.0011, "{av}");

        // the following segments use the same shift
        let mut next = fragment(1, 1020, false, &[1000]);
        r.process(&mut next).unwrap();
        assert_eq!(bases(&next)[0], b[0] + 1000);
    }

    #[test]
    fn rebaser_detects_jumps_without_being_told() {
        let mut r = Rebaser::default();
        r.set_tracks(&tracks(&av_init(b"c", 0)));
        let mut seg = fragment(1, 600_000, true, &[1000]);
        r.process(&mut seg).unwrap();
        // 10 minutes forward: closed
        let mut seg = fragment(1, 1_200_000, true, &[1000]);
        r.process(&mut seg).unwrap();
        assert_eq!(bases(&seg), vec![601_000]);
        // back to zero: continues
        let mut seg = fragment(1, 0, true, &[1000]);
        r.process(&mut seg).unwrap();
        assert_eq!(bases(&seg), vec![602_000]);
        assert_eq!(r.end_seconds(), Some(603.0));
    }

    #[test]
    fn rebaser_refuses_to_overflow_32_bit_timestamps_and_hides_sidx() {
        let mut r = Rebaser::default();
        r.set_tracks(&tracks(&av_init(b"c", 0)));
        let mut seg = fragment(1, 5_000_000_000, true, &[1000]);
        r.process(&mut seg).unwrap();
        r.discontinuity();
        let mut seg = fragment(1, 0, false, &[1000]);
        assert_eq!(r.process(&mut seg), Err(RebaseError::Overflow));

        let mut seg = [boxed(b"sidx", &[0u8; 24]), fragment(1, 0, true, &[1000])].concat();
        Rebaser::default().process(&mut seg).unwrap();
        assert_eq!(&seg[4..8], b"free");
    }

    #[test]
    fn rejects_garbage() {
        assert!(merge_init_segments(b"not an mp4 at all", b"nope", 2).is_none());
        assert_eq!(video_dimensions(b"\0\0\0\x08moov"), None);
    }
}
