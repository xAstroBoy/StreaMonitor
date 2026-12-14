//! Thumbnails: embedded MKV cover, sidecar image, or a frame decoded
//! in-process by sm-decode (cached on disk), resolved lazily when a client
//! asks for `/thumb/{id}`.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use dashmap::DashMap;
use parking_lot::{Condvar, Mutex};
use sha1::{Digest, Sha1};

use crate::config::{app_data_dir, norm};
use crate::didl::{dir_name, file_stem};
use crate::library::{ticks, FileEntry, Library};
use crate::mkv_meta;
use crate::poster::{self, Posters};

const SIDECAR_NAMES: [&str; 7] = ["poster", "folder", "cover", "thumb", "movie", "fanart", "default"];
const IMG_EXT: [&str; 4] = [".jpg", ".jpeg", ".png", ".webp"];
const TICKS_PER_MINUTE: i64 = 600_000_000;

pub type Image = Arc<Vec<u8>>;

pub struct Thumbs {
    cache: DashMap<String, (i64, Option<Image>)>,
    /// Concurrent frame grabs.
    gate: (Mutex<usize>, Condvar),
    dir: PathBuf,
    posters: Posters,
}

impl Default for Thumbs {
    fn default() -> Self {
        let data = app_data_dir();
        Thumbs { cache: DashMap::new(), gate: (Mutex::new(2), Condvar::new()), dir: data.join("thumbs"), posters: Posters::new(data.join("posters")) }
    }
}

/// Cache key time: bucketed to 10 minutes while the file is live so that the
/// thumbnail is not regenerated on every write.
pub fn cache_ticks(mtime: SystemTime, live: bool) -> i64 {
    let t = ticks(mtime);
    if live {
        t - t % (TICKS_PER_MINUTE * 10)
    } else {
        t
    }
}

/// Where to grab a frame for a video of the given duration (seconds).
pub fn frame_seek(dur: f64) -> i32 {
    if dur > 30.0 {
        (dur * 0.15) as i32
    } else if dur > 2.0 {
        (dur / 2.0) as i32
    } else {
        0
    }
}

pub fn image_mime(bytes: &[u8]) -> &'static str {
    if bytes.starts_with(&[0x89, b'P', b'N', b'G']) {
        "image/png"
    } else if bytes.len() > 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        "image/webp"
    } else {
        "image/jpeg"
    }
}

fn hash(s: &str) -> String {
    Sha1::digest(s.as_bytes()).iter().take(8).map(|b| format!("{b:02X}")).collect()
}

impl Thumbs {
    /// The picture of `f`: its embedded cover, a picture next to it, the
    /// movie or show poster when `poster_roots` (the shared folders) is given,
    /// else a frame of the video.
    pub fn cover(&self, lib: &Library, f: &FileEntry, live: bool, poster_roots: Option<&[PathBuf]>) -> Option<Image> {
        let stamp = cache_ticks(f.mtime, live);
        let key = format!("{}|{}", norm(&f.real), poster_roots.is_some());
        if let Some(e) = self.cache.get(&key) {
            if e.0 == stamp {
                return e.1.clone();
            }
        }
        let info = lib.meta(f, live);
        let embedded = || {
            if info.cover_offset < 0 {
                return None;
            }
            let mut reader = mkv_meta::file_ranges(&f.real, Some(Instant::now() + Duration::from_secs(8)));
            let b = mkv_meta::read_cover(&mut reader, &info).ok()??;
            (b.starts_with(&[0xFF, 0xD8]) || b.starts_with(&[0x89, b'P', b'N', b'G'])).then_some(b)
        };
        let poster = || {
            let path = Path::new(&f.path);
            let root = poster_roots?.iter().filter(|r| path.starts_with(r)).max_by_key(|r| r.components().count())?;
            self.posters.get(&poster::query_for(root, path)?)
        };
        let bytes = embedded()
            .or_else(|| sidecar(&f.path))
            .or_else(|| if live { None } else { poster() })
            .or_else(|| self.frame_grab(&f.real, frame_seek(info.duration_sec), stamp));
        let img = bytes.map(Arc::new);
        // A missing thumbnail of a live file is retried (the first frames may not be on disk yet).
        if img.is_some() || !live {
            self.cache.insert(key, (stamp, img.clone()));
        }
        img
    }

    fn frame_grab(&self, input: &str, seek: i32, stamp: i64) -> Option<Vec<u8>> {
        let cache_file = self.dir.join(format!("frame-{}-{stamp:x}.jpg", hash(input)));
        if let Ok(b) = std::fs::read(&cache_file) {
            if b.starts_with(&[0xFF, 0xD8]) {
                return Some(b);
            }
        }
        let bytes = self.grab(input, seek)?;
        let _ = std::fs::create_dir_all(&self.dir);
        let _ = std::fs::write(&cache_file, &bytes);
        Some(bytes)
    }

    /// One frame of the file `input` at `seek` seconds as a 600 px wide JPEG
    /// (uncached; decoded in-process, at most two at a time). The first
    /// non-black keyframe at or after `seek` is used.
    pub fn grab(&self, input: &str, seek: i32) -> Option<Vec<u8>> {
        let _permit = self.acquire(Duration::from_secs(30))?;
        let quality = sm_decode::encode::quality_from_qscale(4);
        // Unsupported codecs and unreadable files simply have no frame thumbnail.
        let bytes = sm_decode::thumbnail_jpeg(Path::new(input), seek.max(0) as f64, 600, quality).ok()?;
        bytes.starts_with(&[0xFF, 0xD8]).then_some(bytes)
    }

    fn acquire(&self, timeout: Duration) -> Option<Permit<'_>> {
        let deadline = Instant::now() + timeout;
        let mut n = self.gate.0.lock();
        while *n == 0 {
            if self.gate.1.wait_until(&mut n, deadline).timed_out() {
                return None;
            }
        }
        *n -= 1;
        Some(Permit(self))
    }
}

struct Permit<'a>(&'a Thumbs);
impl Drop for Permit<'_> {
    fn drop(&mut self) {
        *self.0.gate.0.lock() += 1;
        self.0.gate.1.notify_one();
    }
}

/// `<name>.jpg` next to the video, else `poster.jpg` / `folder.jpg` / ... in its folder.
fn sidecar(path: &str) -> Option<Vec<u8>> {
    let dir = Path::new(dir_name(path).filter(|d| !d.is_empty())?);
    let stem = file_stem(path);
    let names = std::iter::once(stem).chain(SIDECAR_NAMES);
    for n in names {
        for e in IMG_EXT {
            let f = dir.join(format!("{n}{e}"));
            if f.is_file() {
                return std::fs::read(f).ok();
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `SM_DECODE_SAMPLE=<video>`: a frame thumbnail decoded in-process,
    /// no external tool on PATH needed.
    #[test]
    fn grabs_a_frame_in_process() {
        let Ok(video) = std::env::var("SM_DECODE_SAMPLE") else { return };
        let t = Thumbs::default();
        let jpeg = t.grab(&video, 30).expect("frame thumbnail");
        assert!(jpeg.starts_with(&[0xFF, 0xD8]) && jpeg.ends_with(&[0xFF, 0xD9]) && jpeg.len() > 2000, "JPEG of {} bytes", jpeg.len());
    }

    #[test]
    fn seek_positions() {
        assert_eq!(frame_seek(1000.0), 150);
        assert_eq!(frame_seek(10.0), 5);
        assert_eq!(frame_seek(0.0), 0);
    }

    #[test]
    fn live_cache_key_is_bucketed() {
        let t = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_123);
        let t2 = t + Duration::from_secs(60);
        assert_ne!(cache_ticks(t, false), cache_ticks(t2, false));
        assert_eq!(cache_ticks(t, true), cache_ticks(t2, true));
    }

    #[test]
    fn sidecar_lookup_and_mime() {
        let d = tempfile::tempdir().unwrap();
        let v = d.path().join("clip.mkv");
        assert!(sidecar(&v.to_string_lossy()).is_none());
        std::fs::write(d.path().join("folder.png"), [0x89, b'P', b'N', b'G', 1]).unwrap();
        let b = sidecar(&v.to_string_lossy()).unwrap();
        assert_eq!(image_mime(&b), "image/png");
        std::fs::write(d.path().join("clip.jpg"), [0xFF, 0xD8, 0xFF]).unwrap();
        let b = sidecar(&v.to_string_lossy()).unwrap();
        assert_eq!(image_mime(&b), "image/jpeg");
        assert_eq!(image_mime(b"RIFF\0\0\0\0WEBPxx"), "image/webp");
    }
}
