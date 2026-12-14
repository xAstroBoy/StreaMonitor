//! Matroska writer.
//!
//! Crash safety: the Segment is written with an unknown size and every
//! cluster is assembled in memory and written with one `write_all`, so a
//! process killed at any point leaves a file whose complete clusters are
//! all readable (players read an unknown-size segment to the end of the
//! file). [`MkvWriter::finish`] writes Cues, the SeekHead entry for them,
//! the Duration and the Segment size. A file that was not finished (kill,
//! power cut) is made whole again with [`repair`], or continued with
//! [`MkvWriter::append`] (resume-append: new clusters continue the
//! timeline after the last complete cluster).

use crate::codec;
use crate::ebml::{self, *};
use crate::packet::{Codec, TrackInfo, TrackKind};
use bytes::Bytes;
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Matroska TimestampScale used by the writer: 1 ms.
pub const TIMESTAMP_SCALE_NS: i64 = 1_000_000;
const SEEKHEAD_SPACE: usize = 192;
const MAX_ELEMENT: u64 = 256 << 20;

#[derive(Debug, thiserror::Error)]
pub enum MkvError {
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("not a Matroska file this writer can continue: {0}")]
    NotResumable(String),
    #[error("unsupported track: {0}")]
    Unsupported(String),
}

#[derive(Debug, Clone)]
pub struct MkvOptions {
    pub writing_app: String,
    /// A cluster is closed after this much media time even without a
    /// keyframe (short clusters: readers of the growing file see data soon).
    pub max_cluster_ms: i64,
    pub max_cluster_bytes: usize,
    /// `fsync` the file at most this often (power-cut safety); `None`: only
    /// at the end.
    pub sync_every: Option<Duration>,
    /// Rewrite the Duration in the header this often while writing.
    pub duration_every: Duration,
    /// Global tags (name, value).
    pub tags: Vec<(String, String)>,
    /// Matroska StereoMode of the video track.
    pub stereo_mode: Option<u64>,
    /// Segment Title.
    pub title: Option<String>,
    /// Segment DateUTC: when the recording started, Unix time in ns.
    pub date_utc_unix_ns: Option<i64>,
    /// Matroska Projection of the video track (spherical video).
    pub projection: Option<Projection>,
    /// Track names (video, audio).
    pub video_name: Option<String>,
    pub audio_name: Option<String>,
}

/// Matroska `Projection`: `kind` is ProjectionType (1 equirectangular,
/// 2 cubemap, 3 mesh); `private` is ProjectionPrivate as in the spherical
/// video v2 spec (e.g. the `equi` bounds of a 180° video).
#[derive(Debug, Clone, PartialEq)]
pub struct Projection {
    pub kind: u64,
    pub private: Vec<u8>,
}

impl Projection {
    /// Equirectangular covering `fov` degrees horizontally (360 or 180),
    /// the way FFmpeg's matroskaenc writes AV_SPHERICAL_EQUIRECTANGULAR_TILE.
    pub fn equirect(fov: u32) -> Self {
        if fov >= 360 {
            return Projection { kind: 1, private: Vec::new() };
        }
        // bounds are 0.32 fixed-point fractions cropped from each side
        let side = ((360 - fov.max(1)) as u64 * (1u64 << 32) / 360 / 2).min(u32::MAX as u64) as u32;
        let mut p = vec![0u8; 4]; // version 0, flags 0
        for b in [0u32, 0, side, side] {
            p.extend_from_slice(&b.to_be_bytes());
        }
        Projection { kind: 1, private: p }
    }

    /// Cubemap, default layout and padding.
    pub fn cubemap() -> Self {
        Projection { kind: 2, private: vec![0u8; 12] }
    }
}

/// Matroska DateUTC value (ns since 2001-01-01) from Unix ns.
fn matroska_date(unix_ns: i64) -> i64 {
    unix_ns - 978_307_200_000_000_000
}

impl Default for MkvOptions {
    fn default() -> Self {
        MkvOptions {
            writing_app: format!("sm-media {}", env!("CARGO_PKG_VERSION")),
            max_cluster_ms: 2000,
            max_cluster_bytes: 16 << 20,
            sync_every: Some(Duration::from_secs(10)),
            duration_every: Duration::from_secs(5),
            tags: Vec::new(),
            stereo_mode: None,
            title: None,
            date_utc_unix_ns: None,
            projection: None,
            video_name: None,
            audio_name: None,
        }
    }
}

pub fn codec_id(t: &TrackInfo) -> Option<&'static str> {
    Some(match t.codec {
        Codec::H264 => "V_MPEG4/ISO/AVC",
        Codec::Hevc => "V_MPEGH/ISO/HEVC",
        Codec::Aac => "A_AAC",
        Codec::Mp3 => "A_MPEG/L3",
        Codec::Opus => "A_OPUS",
        Codec::Unknown => return None,
    })
}

pub fn codec_from_id(id: &str) -> Codec {
    match id {
        "V_MPEG4/ISO/AVC" => Codec::H264,
        "V_MPEGH/ISO/HEVC" => Codec::Hevc,
        "A_MPEG/L3" => Codec::Mp3,
        "A_OPUS" => Codec::Opus,
        s if s.starts_with("A_AAC") => Codec::Aac,
        _ => Codec::Unknown,
    }
}

/// avcC / hvcC with the NAL length size set to 4 (the writer always
/// writes 4-byte lengths).
pub fn record_with_4_byte_lengths(codec: Codec, record: &[u8]) -> Vec<u8> {
    let mut r = record.to_vec();
    match codec {
        Codec::H264 if r.len() > 4 => r[4] |= 3,
        Codec::Hevc if r.len() > 21 => r[21] |= 3,
        _ => {}
    }
    r
}

fn track_entry(number: u64, t: &TrackInfo, opts: &MkvOptions) -> Result<Vec<u8>, MkvError> {
    let id = codec_id(t).ok_or_else(|| MkvError::Unsupported(format!("{:?}", t.codec)))?;
    let mut e = Vec::new();
    put_uint(&mut e, TRACK_NUMBER, number);
    put_uint(&mut e, TRACK_UID, 0x5a5a_0000 + number);
    put_uint(&mut e, TRACK_TYPE, if t.kind == TrackKind::Video { 1 } else { 2 });
    put_uint(&mut e, FLAG_LACING, 0);
    let name = if t.kind == TrackKind::Video { &opts.video_name } else { &opts.audio_name };
    if let Some(n) = name.as_deref().filter(|n| !n.is_empty()) {
        put_bytes(&mut e, NAME, n.as_bytes());
    }
    put_bytes(&mut e, LANGUAGE, b"und");
    put_bytes(&mut e, CODEC_ID, id.as_bytes());
    if let Some(p) = &t.codec_private {
        let p = if t.kind == TrackKind::Video { record_with_4_byte_lengths(t.codec, p) } else { p.to_vec() };
        put_bytes(&mut e, CODEC_PRIVATE, &p);
    }
    if t.codec == Codec::Opus {
        let pre_skip = t.codec_private.as_ref().and_then(|p| p.get(10..12)).map(|b| u16::from_le_bytes([b[0], b[1]])).unwrap_or(312);
        put_uint(&mut e, CODEC_DELAY, pre_skip as u64 * 1_000_000_000 / 48_000);
        put_uint(&mut e, SEEK_PRE_ROLL, 80_000_000);
    }
    match t.kind {
        TrackKind::Video => {
            let mut v = Vec::new();
            put_uint(&mut v, PIXEL_WIDTH, t.width.unwrap_or(0) as u64);
            put_uint(&mut v, PIXEL_HEIGHT, t.height.unwrap_or(0) as u64);
            if let Some(m) = opts.stereo_mode {
                put_uint(&mut v, STEREO_MODE, m);
            }
            if let Some(p) = &opts.projection {
                let mut pr = Vec::new();
                put_uint(&mut pr, PROJECTION_TYPE, p.kind);
                if !p.private.is_empty() {
                    put_bytes(&mut pr, PROJECTION_PRIVATE, &p.private);
                }
                put_master(&mut v, PROJECTION, &pr);
            }
            put_master(&mut e, VIDEO, &v);
        }
        TrackKind::Audio => {
            let mut a = Vec::new();
            put_float(&mut a, SAMPLING_FREQUENCY, t.sample_rate.unwrap_or(48_000) as f64);
            put_uint(&mut a, CHANNELS, t.channels.unwrap_or(2) as u64);
            put_master(&mut e, AUDIO, &a);
        }
    }
    let mut out = Vec::new();
    put_master(&mut out, TRACK_ENTRY, &e);
    Ok(out)
}

fn tags_element(tags: &[(String, String)]) -> Vec<u8> {
    let mut tag = Vec::new();
    put_master(&mut tag, TARGETS, &[]);
    for (k, v) in tags {
        let mut s = Vec::new();
        put_bytes(&mut s, TAG_NAME, k.as_bytes());
        put_bytes(&mut s, TAG_STRING, v.as_bytes());
        put_master(&mut tag, SIMPLE_TAG, &s);
    }
    let mut t = Vec::new();
    put_master(&mut t, TAG, &tag);
    let mut out = Vec::new();
    put_master(&mut out, TAGS, &t);
    out
}

struct Cluster {
    ts: i64,
    buf: Vec<u8>,
    /// (track, time, offset of the block in `buf`)
    cue: Option<(u64, i64, usize)>,
}

#[derive(Debug, Clone, Copy)]
struct Cue {
    time: i64,
    track: u64,
    cluster: u64,
    relative: u64,
}

/// What [`MkvWriter::append`] found in the file.
#[derive(Debug, Clone)]
pub struct AppendInfo {
    /// Tracks of the file (`id` = Matroska track number).
    pub tracks: Vec<TrackInfo>,
    /// Where new media continues, in ns (end of the last complete cluster).
    pub end_ns: i64,
    /// Bytes cut from the end (an incomplete cluster, old Cues / Tags).
    pub truncated_bytes: u64,
    pub clusters: u64,
}

/// Summary of a finished file.
#[derive(Debug, Clone, Copy, Default)]
pub struct Finished {
    pub bytes: u64,
    pub duration_ms: i64,
    pub clusters: u64,
    pub cues: usize,
}

pub struct MkvWriter {
    file: File,
    path: PathBuf,
    opts: MkvOptions,
    seg_size_pos: u64,
    seg_data: u64,
    seekhead_pos: u64,
    seekhead_space: usize,
    info_pos: u64,
    tracks_pos: u64,
    tags_pos: Option<u64>,
    duration_pos: u64,
    tracks: Vec<TrackInfo>,
    video_track: Option<u64>,
    cluster: Option<Cluster>,
    end: u64,
    cues: Vec<Cue>,
    last_cluster_ts: i64,
    end_ms: i64,
    clusters: u64,
    last_sync: Instant,
    last_duration: Instant,
    finished: bool,
}

impl MkvWriter {
    /// Create (truncate) `path` with these tracks; their order gives the
    /// Matroska track numbers 1, 2, ...
    pub fn create(path: &Path, tracks: &[TrackInfo], opts: MkvOptions) -> Result<Self, MkvError> {
        if tracks.is_empty() {
            return Err(MkvError::Unsupported("no tracks".into()));
        }
        let mut entries = Vec::new();
        for (i, t) in tracks.iter().enumerate() {
            entries.extend(track_entry(i as u64 + 1, t, &opts)?);
        }
        let mut h = Vec::new();
        let mut eb = Vec::new();
        put_uint(&mut eb, EBML_VERSION, 1);
        put_uint(&mut eb, EBML_READ_VERSION, 1);
        put_uint(&mut eb, EBML_MAX_ID_LENGTH, 4);
        put_uint(&mut eb, EBML_MAX_SIZE_LENGTH, 8);
        put_bytes(&mut eb, DOC_TYPE, b"matroska");
        put_uint(&mut eb, DOC_TYPE_VERSION, 4);
        put_uint(&mut eb, DOC_TYPE_READ_VERSION, 2);
        put_master(&mut h, EBML, &eb);
        put_id(&mut h, SEGMENT);
        let seg_size_pos = h.len() as u64;
        h.extend_from_slice(&UNKNOWN_SIZE_8);
        let seg_data = h.len() as u64;
        let seekhead_pos = h.len() as u64;
        h.extend(std::iter::repeat_n(0u8, SEEKHEAD_SPACE));
        // Info
        let info_pos = h.len() as u64;
        let mut info = Vec::new();
        put_uint(&mut info, TIMESTAMP_SCALE, TIMESTAMP_SCALE_NS as u64);
        put_bytes(&mut info, MUXING_APP, b"sm-media");
        put_bytes(&mut info, WRITING_APP, opts.writing_app.as_bytes());
        let uid: [u8; 16] = {
            let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
            let mut x = (t as u64) ^ 0x9e37_79b9_7f4a_7c15 ^ (std::process::id() as u64) << 32;
            let mut u = [0u8; 16];
            for b in u.iter_mut() {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                *b = x as u8;
            }
            u
        };
        put_bytes(&mut info, SEGMENT_UID, &uid);
        if let Some(t) = opts.title.as_deref().filter(|t| !t.is_empty()) {
            put_bytes(&mut info, TITLE, t.as_bytes());
        }
        if let Some(d) = opts.date_utc_unix_ns {
            put_id(&mut info, DATE_UTC);
            put_size(&mut info, 8);
            info.extend_from_slice(&matroska_date(d).to_be_bytes());
        }
        let dur_in_info = info.len() + 3; // id (2) + size (1)
        put_float(&mut info, DURATION, 0.0);
        let mut info_el = Vec::new();
        put_id(&mut info_el, INFO);
        put_size(&mut info_el, info.len() as u64);
        let duration_pos = info_pos + info_el.len() as u64 + dur_in_info as u64;
        info_el.extend_from_slice(&info);
        h.extend_from_slice(&info_el);
        let tracks_pos = h.len() as u64;
        put_master(&mut h, TRACKS, &entries);
        let tags_pos = if opts.tags.is_empty() {
            None
        } else {
            let p = h.len() as u64;
            h.extend(tags_element(&opts.tags));
            Some(p)
        };
        let mut file = OpenOptions::new().read(true).write(true).create(true).truncate(true).open(path)?;
        let w = MkvWriter {
            file: file.try_clone()?,
            path: path.to_path_buf(),
            opts,
            seg_size_pos,
            seg_data,
            seekhead_pos,
            seekhead_space: SEEKHEAD_SPACE,
            info_pos,
            tracks_pos,
            tags_pos,
            duration_pos,
            tracks: tracks.iter().enumerate().map(|(i, t)| TrackInfo { id: i as u32 + 1, ..t.clone() }).collect(),
            video_track: tracks.iter().position(|t| t.kind == TrackKind::Video).map(|i| i as u64 + 1),
            cluster: None,
            end: h.len() as u64,
            cues: Vec::new(),
            last_cluster_ts: 0,
            end_ms: 0,
            clusters: 0,
            last_sync: Instant::now(),
            last_duration: Instant::now(),
            finished: false,
        };
        let sh = w.seekhead(false);
        h[seekhead_pos as usize..seekhead_pos as usize + SEEKHEAD_SPACE].copy_from_slice(&sh);
        file.write_all(&h)?;
        Ok(w)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Tracks as written (`id` = Matroska track number).
    pub fn tracks(&self) -> &[TrackInfo] {
        &self.tracks
    }

    /// Bytes on disk so far (complete clusters).
    pub fn bytes_written(&self) -> u64 {
        self.end
    }

    /// End of the written media in ms.
    pub fn end_ms(&self) -> i64 {
        self.end_ms
    }

    fn seekhead(&self, with_cues: bool) -> Vec<u8> {
        let mut seeks = Vec::new();
        let mut add = |id: u32, pos: u64| {
            let mut s = Vec::new();
            let mut idb = Vec::new();
            put_id(&mut idb, id);
            put_bytes(&mut s, SEEK_ID, &idb);
            put_uint(&mut s, SEEK_POSITION, pos);
            put_master(&mut seeks, SEEK, &s);
        };
        add(INFO, self.info_pos - self.seg_data);
        add(TRACKS, self.tracks_pos - self.seg_data);
        if let Some(t) = self.tags_pos {
            add(TAGS, t - self.seg_data);
        }
        if with_cues {
            add(CUES, self.end - self.seg_data);
        }
        let mut out = Vec::new();
        put_master(&mut out, SEEK_HEAD, &seeks);
        let rest = self.seekhead_space.saturating_sub(out.len());
        if rest >= 2 {
            out.extend(ebml::void(rest));
        } else if rest == 1 {
            // cannot express a 1-byte void: the caller reserved enough space
            out.clear();
            out.extend(ebml::void(self.seekhead_space));
        }
        out
    }

    fn pwrite(&mut self, pos: u64, data: &[u8]) -> std::io::Result<()> {
        self.file.seek(SeekFrom::Start(pos))?;
        self.file.write_all(data)?;
        self.file.seek(SeekFrom::Start(self.end))?;
        Ok(())
    }

    fn patch_duration(&mut self) -> std::io::Result<()> {
        let d = (self.end_ms.max(0) as f64).to_be_bytes();
        self.pwrite(self.duration_pos, &d)
    }

    fn flush_cluster(&mut self) -> std::io::Result<()> {
        let Some(c) = self.cluster.take() else { return Ok(()) };
        if c.buf.is_empty() {
            return Ok(());
        }
        let mut body = Vec::with_capacity(c.buf.len() + 16);
        put_uint(&mut body, TIMESTAMP, c.ts.max(0) as u64);
        let ts_len = body.len();
        body.extend_from_slice(&c.buf);
        let mut out = Vec::with_capacity(body.len() + 12);
        put_id(&mut out, CLUSTER);
        put_size(&mut out, body.len() as u64);
        let header = out.len();
        out.extend_from_slice(&body);
        let pos = self.end;
        self.file.seek(SeekFrom::Start(pos))?;
        self.file.write_all(&out)?;
        self.end += out.len() as u64;
        self.clusters += 1;
        if let Some((track, time, off)) = c.cue {
            self.cues.push(Cue { time, track, cluster: pos - self.seg_data, relative: (ts_len + off) as u64 });
        }
        let _ = header;
        if self.last_duration.elapsed() >= self.opts.duration_every {
            self.last_duration = Instant::now();
            self.patch_duration()?;
        }
        if let Some(every) = self.opts.sync_every {
            if self.last_sync.elapsed() >= every {
                self.last_sync = Instant::now();
                self.file.sync_data()?;
            }
        }
        Ok(())
    }

    /// Write one frame. `track` is the Matroska track number, `pts_ns` the
    /// presentation time, `data` the frame in Matroska form (video:
    /// length-prefixed NAL units with 4-byte lengths). Frames must come in
    /// decode order with non-decreasing decode times.
    pub fn write(&mut self, track: u64, pts_ns: i64, duration_ns: Option<i64>, keyframe: bool, data: &[u8]) -> std::io::Result<()> {
        if track == 0 || track as usize > self.tracks.len() {
            return Ok(());
        }
        let ms = (pts_ns + TIMESTAMP_SCALE_NS / 2).div_euclid(TIMESTAMP_SCALE_NS).max(0);
        let is_video = Some(track) == self.video_track;
        let audio_only = self.video_track.is_none();
        let new_cluster = match &self.cluster {
            None => true,
            Some(c) => {
                let rel = ms - c.ts;
                (is_video && keyframe && !c.buf.is_empty() && rel >= 100)
                    || rel >= self.opts.max_cluster_ms
                    || c.buf.len() >= self.opts.max_cluster_bytes
                    || !(-30_000..=30_000).contains(&rel)
            }
        };
        if new_cluster {
            self.flush_cluster()?;
            let ts = ms.max(self.last_cluster_ts);
            self.last_cluster_ts = ts;
            self.cluster = Some(Cluster { ts, buf: Vec::with_capacity(256 << 10), cue: None });
        }
        let c = self.cluster.as_mut().expect("cluster exists");
        if c.cue.is_none() && ((is_video && keyframe) || (audio_only && c.buf.is_empty())) {
            c.cue = Some((track, ms, c.buf.len()));
        }
        let rel = (ms - c.ts).clamp(i16::MIN as i64, i16::MAX as i64) as i16;
        let mut tn = Vec::with_capacity(2);
        put_size(&mut tn, track);
        put_id(&mut c.buf, SIMPLE_BLOCK);
        put_size(&mut c.buf, (tn.len() + 3 + data.len()) as u64);
        c.buf.extend_from_slice(&tn);
        c.buf.extend_from_slice(&rel.to_be_bytes());
        c.buf.push(if keyframe { 0x80 } else { 0 });
        c.buf.extend_from_slice(data);
        let dur_ms = duration_ns.map(|d| (d + TIMESTAMP_SCALE_NS / 2) / TIMESTAMP_SCALE_NS).unwrap_or(0).max(0);
        self.end_ms = self.end_ms.max(ms + dur_ms);
        Ok(())
    }

    /// Write the pending cluster to disk now (e.g. before a long pause).
    pub fn flush(&mut self) -> std::io::Result<()> {
        self.flush_cluster()?;
        self.patch_duration()
    }

    /// Write Cues, SeekHead, Duration and the Segment size.
    pub fn finish(mut self) -> Result<Finished, MkvError> {
        self.finalize()?;
        Ok(Finished { bytes: self.end, duration_ms: self.end_ms, clusters: self.clusters, cues: self.cues.len() })
    }

    fn finalize(&mut self) -> std::io::Result<()> {
        if self.finished {
            return Ok(());
        }
        self.finished = true;
        self.flush_cluster()?;
        let mut points = Vec::new();
        for c in &self.cues {
            let mut tp = Vec::new();
            put_uint(&mut tp, CUE_TRACK, c.track);
            put_uint(&mut tp, CUE_CLUSTER_POSITION, c.cluster);
            put_uint(&mut tp, CUE_RELATIVE_POSITION, c.relative);
            let mut cp = Vec::new();
            put_uint(&mut cp, CUE_TIME, c.time.max(0) as u64);
            put_master(&mut cp, CUE_TRACK_POSITIONS, &tp);
            put_master(&mut points, CUE_POINT, &cp);
        }
        let with_cues = !points.is_empty();
        let sh = self.seekhead(with_cues);
        if with_cues {
            let mut cues = Vec::new();
            put_master(&mut cues, CUES, &points);
            self.file.seek(SeekFrom::Start(self.end))?;
            self.file.write_all(&cues)?;
            self.pwrite(self.seekhead_pos, &sh)?;
            self.end += cues.len() as u64;
        }
        self.patch_duration()?;
        let mut size = Vec::new();
        put_size_n(&mut size, self.end - self.seg_data, 8);
        self.pwrite(self.seg_size_pos, &size)?;
        self.file.set_len(self.end)?;
        self.file.sync_all()?;
        Ok(())
    }

    /// Open a Matroska file for appending: everything after the last
    /// complete cluster (a torn cluster, Cues, trailing Tags/Void) is cut,
    /// the Segment size is set back to unknown and new clusters follow.
    pub fn append(path: &Path, opts: MkvOptions) -> Result<(Self, AppendInfo), MkvError> {
        let mut file = OpenOptions::new().read(true).write(true).open(path)?;
        let scan = scan_file(&mut file)?;
        let len = file.metadata()?.len();
        let truncated = len - scan.cut;
        file.set_len(scan.cut)?;
        let mut w = MkvWriter {
            file,
            path: path.to_path_buf(),
            opts,
            seg_size_pos: scan.seg_size_pos,
            seg_data: scan.seg_data,
            seekhead_pos: scan.seekhead_pos,
            seekhead_space: scan.seekhead_space,
            info_pos: scan.info_pos,
            tracks_pos: scan.tracks_pos,
            tags_pos: scan.tags_pos,
            duration_pos: scan.duration_pos,
            video_track: scan.tracks.iter().find(|t| t.kind == TrackKind::Video).map(|t| t.id as u64),
            tracks: scan.tracks.clone(),
            cluster: None,
            end: scan.cut,
            cues: scan.cues,
            last_cluster_ts: scan.last_cluster_ts,
            end_ms: scan.end_ms,
            clusters: scan.clusters,
            last_sync: Instant::now(),
            last_duration: Instant::now(),
            finished: false,
        };
        w.pwrite(w.seg_size_pos, &UNKNOWN_SIZE_8)?;
        // the old SeekHead may point at the Cues that were just cut
        let sh = w.seekhead(false);
        w.pwrite(w.seekhead_pos, &sh)?;
        w.patch_duration()?;
        w.file.sync_data()?;
        let info = AppendInfo { tracks: scan.tracks, end_ns: scan.end_ms * TIMESTAMP_SCALE_NS, truncated_bytes: truncated, clusters: scan.clusters };
        Ok((w, info))
    }
}

impl Drop for MkvWriter {
    fn drop(&mut self) {
        // Best effort: a dropped writer still leaves a finished file.
        let _ = self.finalize();
    }
}

/// Was this Matroska file left unfinished (process killed, power cut)?
/// The writer gives the Segment an unknown size until the file is finished,
/// so a Segment of unknown size marks a file nobody closed. Any read error
/// or a non-Matroska file answers false.
pub fn is_unfinished(path: &Path) -> bool {
    let Ok(mut f) = File::open(path) else { return false };
    let mut head = vec![0u8; 256];
    let n = f.read(&mut head).unwrap_or(0);
    head.truncate(n);
    let Some((id, l)) = ebml::read_id(&head) else { return false };
    if id != EBML {
        return false;
    }
    let Some((Some(size), sl)) = ebml::read_size(&head[l..]) else { return false };
    let seg = l + sl + size as usize;
    let Some((seg_id, l2)) = head.get(seg..).and_then(ebml::read_id) else { return false };
    if seg_id != SEGMENT {
        return false;
    }
    matches!(head.get(seg + l2..).and_then(ebml::read_size), Some((None, _)))
}

/// Finish a file left unfinished by a crash: cut the torn tail and write
/// the index. Returns what was found.
pub fn repair(path: &Path) -> Result<AppendInfo, MkvError> {
    let (w, info) = MkvWriter::append(path, MkvOptions::default())?;
    w.finish()?;
    Ok(info)
}

// ── Scanning an existing file ────────────────────────────────────────

struct Scan {
    seg_size_pos: u64,
    seg_data: u64,
    seekhead_pos: u64,
    seekhead_space: usize,
    info_pos: u64,
    tracks_pos: u64,
    tags_pos: Option<u64>,
    duration_pos: u64,
    tracks: Vec<TrackInfo>,
    cut: u64,
    cues: Vec<Cue>,
    last_cluster_ts: i64,
    end_ms: i64,
    clusters: u64,
}

fn pread(file: &mut File, pos: u64, len: usize) -> std::io::Result<Vec<u8>> {
    file.seek(SeekFrom::Start(pos))?;
    let mut buf = Vec::with_capacity(len);
    file.take(len as u64).read_to_end(&mut buf)?;
    Ok(buf)
}

fn not(why: &str) -> MkvError {
    MkvError::NotResumable(why.into())
}

/// Tracks from a Tracks element body (`id` = track number).
pub fn parse_tracks(body: &[u8]) -> Vec<TrackInfo> {
    let mut out = Vec::new();
    for (id, e, _) in ebml::children(body) {
        if id != TRACK_ENTRY {
            continue;
        }
        let mut t = TrackInfo { id: 0, kind: TrackKind::Video, codec: Codec::Unknown, timescale: 1_000_000_000, width: None, height: None, sample_rate: None, channels: None, codec_private: None };
        let mut ty = 0;
        for (cid, c, _) in ebml::children(e) {
            match cid {
                TRACK_NUMBER => t.id = read_uint(c) as u32,
                TRACK_TYPE => ty = read_uint(c),
                CODEC_ID => t.codec = codec_from_id(String::from_utf8_lossy(c).trim_end_matches('\0')),
                CODEC_PRIVATE => t.codec_private = Some(Bytes::copy_from_slice(c)),
                VIDEO => {
                    for (vid, v, _) in ebml::children(c) {
                        match vid {
                            PIXEL_WIDTH => t.width = Some(read_uint(v) as u32),
                            PIXEL_HEIGHT => t.height = Some(read_uint(v) as u32),
                            _ => {}
                        }
                    }
                }
                AUDIO => {
                    for (aid, a, _) in ebml::children(c) {
                        match aid {
                            SAMPLING_FREQUENCY => t.sample_rate = read_float(a).map(|f| f as u32),
                            CHANNELS => t.channels = Some(read_uint(a).min(255) as u8),
                            _ => {}
                        }
                    }
                }
                _ => {}
            }
        }
        t.kind = if ty == 1 { TrackKind::Video } else { TrackKind::Audio };
        if t.id > 0 && (ty == 1 || ty == 2) {
            if t.kind == TrackKind::Video && t.width.is_none() {
                if let Some((w, h, _)) = t.codec_private.as_ref().and_then(|p| codec::record_info(t.codec, p)) {
                    t.width = Some(w);
                    t.height = Some(h);
                }
            }
            out.push(t);
        }
    }
    out
}

/// (track, relative ms, keyframe, header length) of a SimpleBlock body.
pub fn block_header(b: &[u8]) -> Option<(u64, i16, u8, usize)> {
    let (track, tl) = ebml::read_vint(b)?;
    let rel = i16::from_be_bytes([*b.get(tl)?, *b.get(tl + 1)?]);
    let flags = *b.get(tl + 2)?;
    Some((track, rel, flags, tl + 3))
}

fn scan_file(file: &mut File) -> Result<Scan, MkvError> {
    let len = file.metadata()?.len();
    let head = pread(file, 0, 64)?;
    let (id, size, hl) = ebml::read_header(&head).ok_or_else(|| not("no EBML header"))?;
    if id != EBML {
        return Err(not("no EBML header"));
    }
    let ebml_body = pread(file, hl as u64, size.unwrap_or(0).min(256) as usize)?;
    let doctype = ebml::children(&ebml_body).find(|(i, _, _)| *i == DOC_TYPE).map(|(_, b, _)| b.to_vec()).unwrap_or_default();
    if doctype != b"matroska" && doctype != b"webm" {
        return Err(not("doctype is not matroska"));
    }
    let seg_pos = hl as u64 + size.unwrap_or(0);
    let sh = pread(file, seg_pos, 12)?;
    let (sid, _, shl) = ebml::read_header(&sh).ok_or_else(|| not("no Segment"))?;
    if sid != SEGMENT || shl != 12 {
        return Err(not("Segment size field is not 8 bytes"));
    }
    let seg_size_pos = seg_pos + 4;
    let seg_data = seg_pos + 12;
    let mut s = Scan {
        seg_size_pos,
        seg_data,
        seekhead_pos: 0,
        seekhead_space: 0,
        info_pos: 0,
        tracks_pos: 0,
        tags_pos: None,
        duration_pos: 0,
        tracks: Vec::new(),
        cut: len,
        cues: Vec::new(),
        last_cluster_ts: 0,
        end_ms: 0,
        clusters: 0,
    };
    let mut pos = seg_data;
    let mut last_cluster: Option<(u64, u64)> = None;
    let mut old_cues: Vec<Cue> = Vec::new();
    let mut after_clusters = false;
    let mut tail_start: Option<u64> = None;
    loop {
        if pos >= len {
            break;
        }
        let hb = pread(file, pos, 12)?;
        let Some((id, size, hl)) = ebml::read_header(&hb) else {
            tail_start.get_or_insert(pos);
            break;
        };
        let Some(size) = size else {
            if id == CLUSTER {
                return Err(not("cluster of unknown size"));
            }
            tail_start.get_or_insert(pos);
            break;
        };
        let total = hl as u64 + size;
        let complete = pos + total <= len && size <= if id == CLUSTER { MAX_ELEMENT } else { u64::MAX };
        if !complete {
            tail_start.get_or_insert(pos);
            break;
        }
        match id {
            SEEK_HEAD if s.seekhead_space == 0 && !after_clusters => {
                s.seekhead_pos = pos;
                s.seekhead_space = total as usize;
                // a Void right after belongs to the reserved space
                let nb = pread(file, pos + total, 12)?;
                if let Some((VOID, Some(vs), vhl)) = ebml::read_header(&nb) {
                    s.seekhead_space += vhl + vs as usize;
                }
            }
            INFO => {
                let body = pread(file, pos + hl as u64, size.min(1 << 20) as usize)?;
                s.info_pos = pos;
                for (cid, c, off) in ebml::children(&body) {
                    match cid {
                        TIMESTAMP_SCALE if read_uint(c) != TIMESTAMP_SCALE_NS as u64 => return Err(not("TimestampScale is not 1 ms")),
                        DURATION if c.len() == 8 => s.duration_pos = pos + hl as u64 + off as u64 + 3,
                        _ => {}
                    }
                }
                if s.duration_pos == 0 {
                    return Err(not("no 8-byte Duration"));
                }
            }
            TRACKS => {
                let body = pread(file, pos + hl as u64, size.min(16 << 20) as usize)?;
                s.tracks_pos = pos;
                s.tracks = parse_tracks(&body);
            }
            TAGS if !after_clusters => s.tags_pos = Some(pos),
            CLUSTER => {
                if tail_start.is_some() {
                    return Err(not("data after the index"));
                }
                after_clusters = true;
                s.clusters += 1;
                last_cluster = Some((pos, total));
                // first block: cue point for keyframes of the video track
                let prefix = pread(file, pos + hl as u64, 64.min(size as usize))?;
                let mut ts = None;
                for (cid, c, off) in ebml::children_partial(&prefix) {
                    match cid {
                        TIMESTAMP => ts = Some(read_uint(c) as i64),
                        SIMPLE_BLOCK => {
                            if let (Some(t), Some((track, rel, flags, _))) = (ts, block_header(c)) {
                                let video = s.tracks.iter().any(|k| k.id as u64 == track && k.kind == TrackKind::Video);
                                let audio_only = !s.tracks.iter().any(|k| k.kind == TrackKind::Video);
                                if (video && flags & 0x80 != 0) || audio_only {
                                    old_cues.push(Cue { time: t + rel as i64, track, cluster: pos - seg_data, relative: off as u64 });
                                }
                            }
                            break;
                        }
                        _ => {}
                    }
                }
                if let Some(t) = ts {
                    s.last_cluster_ts = t;
                }
            }
            CUES | VOID | TAGS | CRC32 if after_clusters => {
                tail_start.get_or_insert(pos);
            }
            CHAPTERS | ATTACHMENTS if after_clusters => return Err(not("chapters/attachments after the media")),
            _ => {}
        }
        pos += total;
    }
    if s.tracks.is_empty() || s.seekhead_space < 96 || s.tracks_pos == 0 {
        return Err(not("missing Tracks or SeekHead space"));
    }
    s.cut = tail_start.unwrap_or(pos).min(len);
    if let Some((cpos, ctotal)) = last_cluster {
        s.cut = s.cut.max(cpos + ctotal).min(len);
        // end of the media: last block of the last cluster
        let body = pread(file, cpos, ctotal as usize)?;
        let (_, _, hl) = ebml::read_header(&body).ok_or_else(|| not("bad cluster"))?;
        let mut ts = 0i64;
        let mut last: Vec<(u64, i64, i64)> = Vec::new(); // (track, last, previous)
        for (cid, c, _) in ebml::children(&body[hl..]) {
            match cid {
                TIMESTAMP => ts = read_uint(c) as i64,
                SIMPLE_BLOCK => {
                    if let Some((track, rel, _, _)) = block_header(c) {
                        let t = ts + rel as i64;
                        match last.iter_mut().find(|l| l.0 == track) {
                            Some(l) => {
                                if t > l.1 {
                                    l.2 = l.1;
                                    l.1 = t;
                                }
                            }
                            None => last.push((track, t, t)),
                        }
                    }
                }
                _ => {}
            }
        }
        s.end_ms = last.iter().map(|(_, t, p)| t + (t - p).clamp(1, 1000)).max().unwrap_or(ts);
    } else if tail_start.is_none() {
        s.cut = pos.min(len);
    }
    s.cues = old_cues;
    Ok(s)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::reader::{MediaReader, MkvReader};

    fn tracks() -> Vec<TrackInfo> {
        let avcc = crate::h264::build_avcc(&[crate::testutil::SPS.to_vec()], &[crate::testutil::PPS.to_vec()]).unwrap();
        vec![
            TrackInfo { id: 256, kind: TrackKind::Video, codec: Codec::H264, timescale: 90000, width: Some(1280), height: Some(720), sample_rate: None, channels: None, codec_private: Some(Bytes::from(avcc)) },
            TrackInfo { id: 257, kind: TrackKind::Audio, codec: Codec::Aac, timescale: 90000, width: None, height: None, sample_rate: Some(48000), channels: Some(2), codec_private: Some(Bytes::from_static(&[0x11, 0x90])) },
        ]
    }

    fn write_frames(w: &mut MkvWriter, from: i64, n: i64) {
        for i in from..from + n {
            let t = i * 33_333_333;
            w.write(1, t, Some(33_333_333), i % 30 == 0, &[0, 0, 0, 3, 0x65, 1, 2]).unwrap();
            w.write(2, t, Some(21_333_333), true, &[1, 2, 3, 4]).unwrap();
        }
    }

    /// A process killed mid-recording: the writer never finalises (no Drop),
    /// the tail is torn mid-cluster. Startup repair must leave a finished,
    /// readable file with monotonic timestamps.
    #[test]
    fn killed_recording_is_repaired() {
        let dir = std::env::temp_dir().join(format!("smm-kill-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("killed.mkv");
        let opts = MkvOptions { title: Some("alice [SC] 2026-12-14".into()), date_utc_unix_ns: Some(1_765_746_333_000_000_000), ..Default::default() };
        let mut w = MkvWriter::create(&p, &tracks(), opts).unwrap();
        write_frames(&mut w, 0, 300);
        w.flush().unwrap();
        std::mem::forget(w); // simulated kill: no finalize
        let len = std::fs::metadata(&p).unwrap().len();
        let f = OpenOptions::new().write(true).open(&p).unwrap();
        f.set_len(len - 1500).unwrap();
        drop(f);

        assert!(is_unfinished(&p), "killed file must be detected");
        let info = repair(&p).unwrap();
        assert!(info.clusters > 0);
        assert!(!is_unfinished(&p), "repaired file must be finished");

        let mut r = MkvReader::open(File::open(&p).unwrap()).unwrap();
        assert_eq!(r.tracks().len(), 2);
        let (mut last, mut n) = (-1i64, 0);
        while let Some(pk) = r.next_packet().unwrap() {
            if pk.track == 1 {
                assert!(pk.pts > last);
                last = pk.pts;
            }
            n += 1;
        }
        assert!(n > 300, "most of the recording survives: {n}");
        assert!(r.duration_ns().unwrap() > 6_000_000_000);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// An in-place editor that makes Tracks bigger (VR metadata) leaves a
    /// Void in its place, appends the new element after the clusters and
    /// points the SeekHead at it. The reader must follow.
    #[test]
    fn tracks_moved_behind_the_clusters_are_found_through_the_seekhead() {
        let dir = std::env::temp_dir().join(format!("smm-moved-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("moved.mkv");
        let mut w = MkvWriter::create(&p, &tracks(), MkvOptions::default()).unwrap();
        write_frames(&mut w, 0, 90);
        w.finish().unwrap();

        let mut data = std::fs::read(&p).unwrap();
        let (_, ebml_size, hl) = ebml::read_header(&data).unwrap();
        let seg = hl + ebml_size.unwrap() as usize;
        let (id, _, shl) = ebml::read_header(&data[seg..]).unwrap();
        assert_eq!(id, SEGMENT);
        let seg_data = seg + shl;
        let (mut pos, mut seek_head, mut info_at, mut tracks_at) = (seg_data, None, None, None);
        loop {
            let (id, size, hl) = ebml::read_header(&data[pos..]).unwrap();
            let total = hl + size.unwrap() as usize;
            match id {
                SEEK_HEAD => seek_head = Some(pos),
                INFO => info_at = Some(pos),
                TRACKS => tracks_at = Some((pos, total)),
                CLUSTER => break,
                _ => {}
            }
            pos += total;
        }
        let (tracks_pos, tracks_len) = tracks_at.unwrap();
        let moved_to = data.len();
        let element = data[tracks_pos..tracks_pos + tracks_len].to_vec();
        data[tracks_pos..tracks_pos + tracks_len].copy_from_slice(&ebml::void(tracks_len));
        data.extend_from_slice(&element);
        let mut seeks = Vec::new();
        for (id, at) in [(INFO, info_at.unwrap()), (TRACKS, moved_to)] {
            let (mut s, mut idb) = (Vec::new(), Vec::new());
            put_id(&mut idb, id);
            put_bytes(&mut s, SEEK_ID, &idb);
            put_uint(&mut s, SEEK_POSITION, (at - seg_data) as u64);
            put_master(&mut seeks, SEEK, &s);
        }
        let mut head = Vec::new();
        put_master(&mut head, SEEK_HEAD, &seeks);
        head.extend(ebml::void(SEEKHEAD_SPACE - head.len()));
        let at = seek_head.unwrap();
        data[at..at + SEEKHEAD_SPACE].copy_from_slice(&head);
        std::fs::write(&p, &data).unwrap();

        let mut r = MkvReader::open(File::open(&p).unwrap()).unwrap();
        assert_eq!(r.tracks().len(), 2);
        assert!(r.duration_ns().is_some());
        let mut n = 0;
        while let Some(_p) = r.next_packet().unwrap() {
            n += 1;
        }
        assert_eq!(n, 180);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn write_finish_read_back() {
        let dir = std::env::temp_dir().join(format!("smm-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("a.mkv");
        let mut w = MkvWriter::create(&p, &tracks(), MkvOptions::default()).unwrap();
        write_frames(&mut w, 0, 300);
        let f = w.finish().unwrap();
        assert_eq!(f.cues, 10);
        let mut r = MkvReader::open(File::open(&p).unwrap()).unwrap();
        assert_eq!(r.tracks().len(), 2);
        let mut n = 0;
        while let Some(_p) = r.next_packet().unwrap() {
            n += 1;
        }
        assert_eq!(n, 600);
        assert!((r.duration_ns().unwrap() - 10_000_000_000).abs() < 100_000_000);

        // torn tail: cut in the middle of the last cluster, then append
        let len = std::fs::metadata(&p).unwrap().len();
        let f2 = OpenOptions::new().write(true).open(&p).unwrap();
        f2.set_len(len - 2000).unwrap();
        drop(f2);
        let (mut w, info) = MkvWriter::append(&p, MkvOptions::default()).unwrap();
        assert!(info.truncated_bytes > 0);
        // the torn cluster (7 s) is cut; the last complete one ends at 7 s
        assert_eq!(info.clusters, 7);
        assert!(info.end_ns > 6_900_000_000 && info.end_ns <= 7_100_000_000, "{}", info.end_ns);
        let resume_frame = info.end_ns / 33_333_333 + 1;
        write_frames(&mut w, resume_frame, 60);
        w.finish().unwrap();
        let mut r = MkvReader::open(File::open(&p).unwrap()).unwrap();
        let mut last = -1i64;
        let mut count = 0;
        while let Some(p) = r.next_packet().unwrap() {
            if p.track == 1 {
                assert!(p.pts > last, "monotonic after resume");
                last = p.pts;
            }
            count += 1;
        }
        assert_eq!(count, 7 * 60 + 120);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
