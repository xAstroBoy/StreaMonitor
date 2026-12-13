//! Adapter over sm-media's file readers ([`sm_media::open_file`]) for the
//! containers the local readers do not cover: MPEG-TS and fragmented MP4.

use super::{ContainerInfo, Demuxer, TrackExtra};
use crate::error::{Error, Result};
use sm_media::{MediaReader, Packet, TrackInfo, TrackKind};
use std::path::Path;

pub struct SmMediaDemuxer {
    r: Box<dyn MediaReader>,
    tracks: Vec<TrackInfo>,
    info: ContainerInfo,
    filter: Option<u32>,
    /// Packets read ahead while looking for tracks / first timestamps.
    pending: std::collections::VecDeque<Packet>,
    path: Option<std::path::PathBuf>,
}

impl SmMediaDemuxer {
    pub fn open(path: &Path, format_name: &str) -> Result<Self> {
        let r = sm_media::open_file(path).map_err(|e| Error::invalid(format!("{}: {e}", path.display())))?;
        let mut me = Self { r, tracks: Vec::new(), info: ContainerInfo { format_name: format_name.into(), ..Default::default() }, filter: None, pending: Default::default(), path: Some(path.to_path_buf()) };
        // TS learns its tracks from the stream: read until they are known.
        for _ in 0..2000 {
            if !me.r.tracks().is_empty() && me.r.tracks().iter().all(|t| t.kind != TrackKind::Video || t.codec_private.is_some() || me.pending.len() > 50) {
                break;
            }
            match me.r.next_packet() {
                Ok(Some(p)) => me.pending.push_back(p),
                _ => break,
            }
        }
        me.tracks = me.r.tracks().to_vec();
        if me.tracks.is_empty() {
            return Err(Error::invalid("no tracks"));
        }
        me.info.duration = me.r.duration_ns().map(|d| d as f64 / 1e9).filter(|d| *d > 0.0);
        me.info.extra = me
            .tracks
            .iter()
            .map(|t| TrackExtra {
                track: t.clone(),
                codec_type: if t.kind == TrackKind::Audio { "audio" } else { "video" },
                codec_name: super::codec_name(t.codec).to_string(),
                ..Default::default()
            })
            .collect();
        Ok(me)
    }
}

impl Demuxer for SmMediaDemuxer {
    fn tracks(&self) -> &[TrackInfo] {
        &self.tracks
    }
    fn info(&self) -> &ContainerInfo {
        &self.info
    }
    fn set_filter(&mut self, track: Option<u32>) {
        self.filter = track;
    }
    fn seek(&mut self, track: u32, pts: i64) -> Result<()> {
        let ts = self.tracks.iter().find(|t| t.id == track).map_or(1000, |t| t.timescale.max(1)) as i128;
        self.pending.clear();
        self.r.seek((pts as i128 * 1_000_000_000 / ts) as i64)?;
        Ok(())
    }
    fn next_packet(&mut self) -> Result<Option<Packet>> {
        loop {
            let p = match self.pending.pop_front() {
                Some(p) => p,
                None => match self.r.next_packet()? {
                    Some(p) => p,
                    None => return Ok(None),
                },
            };
            if self.filter.is_none_or(|f| f == p.track) {
                return Ok(Some(p));
            }
        }
    }
    fn first_pts(&mut self, track: u32) -> Option<i64> {
        let _ = self.r.seek(0);
        self.pending.clear();
        let mut best: Option<i64> = None;
        for _ in 0..512 {
            match self.r.next_packet() {
                Ok(Some(p)) => {
                    if p.track == track {
                        best = Some(best.map_or(p.pts, |b| b.min(p.pts)));
                    }
                    self.pending.push_back(p);
                }
                _ => break,
            }
        }
        best
    }
    fn scan_end_time(&mut self) -> Option<f64> {
        if self.info.duration.is_some() || self.info.format_name != "mpegts" {
            return self.info.duration;
        }
        // MPEG-TS has no duration field: the last PES timestamp in the tail
        // of the file, in the same 90 kHz domain as the packets.
        let ids: Vec<u32> = self.tracks.iter().map(|t| t.id).collect();
        let first = ids.into_iter().filter_map(|id| self.first_pts(id)).min()?;
        let end = ts_tail_pts(self.path.as_deref()?)?;
        const WRAP: i64 = 1 << 33;
        let mut end = end as i64;
        while end < first - WRAP / 2 {
            end += WRAP;
        }
        Some(end as f64 / 90_000.0)
    }
}

/// Largest PES PTS of an audio / video stream in the last 4 MB of a
/// transport stream file.
fn ts_tail_pts(path: &Path) -> Option<u64> {
    use std::io::{Read, Seek, SeekFrom};
    let mut f = std::fs::File::open(path).ok()?;
    let len = f.metadata().ok()?.len();
    let start = len.saturating_sub(4 << 20);
    f.seek(SeekFrom::Start(start)).ok()?;
    let mut buf = Vec::new();
    f.read_to_end(&mut buf).ok()?;
    // Packet alignment: the first offset where three sync bytes line up.
    let align = (0..188.min(buf.len())).find(|&o| (0..3).all(|k| buf.get(o + k * 188) == Some(&0x47)))?;
    let mut best: Option<u64> = None;
    for pkt in buf[align..].chunks_exact(188) {
        if pkt[0] != 0x47 || pkt[1] & 0x40 == 0 {
            continue; // lost sync or not a payload start
        }
        let afc = (pkt[3] >> 4) & 3;
        let mut p = 4usize;
        if afc & 2 != 0 {
            p += 1 + pkt[4] as usize;
        }
        if afc & 1 == 0 || p + 14 > 188 {
            continue;
        }
        let pes = &pkt[p..];
        let sid = pes[3];
        if pes[..3] != [0, 0, 1] || !(0xC0..=0xEF).contains(&sid) || pes[7] & 0x80 == 0 {
            continue;
        }
        let t = &pes[9..14];
        let pts = ((t[0] as u64 >> 1) & 7) << 30 | (t[1] as u64) << 22 | ((t[2] as u64) >> 1) << 15 | (t[3] as u64) << 7 | (t[4] as u64) >> 1;
        best = Some(best.map_or(pts, |b| b.max(pts)));
    }
    best
}
