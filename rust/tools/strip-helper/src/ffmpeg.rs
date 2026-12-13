//! FFmpeg / FFprobe child-process layer. Port of `subprocess.cpp`; the libav
//! calls of `native_ffmpeg.cpp` are replaced by `ffprobe` / `ffmpeg`
//! invocations with pure, unit-tested output parsers.

use crate::cmd::{self, FfOpts};
use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

// ── Errors ──────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq)]
pub enum PipeError {
    /// The user hit Stop. Never treated as a normal failure.
    Stop,
    /// A pipeline stage failed (`PipelineError` in the original).
    Pipeline { folder: PathBuf, stage: String, detail: String },
    /// Any other failure (filesystem etc.).
    Other(String),
}

impl PipeError {
    pub fn pipeline(folder: &Path, stage: &str, detail: impl Into<String>) -> Self {
        PipeError::Pipeline { folder: folder.to_path_buf(), stage: stage.to_string(), detail: detail.into() }
    }
    pub fn is_pipeline(&self) -> bool {
        matches!(self, PipeError::Pipeline { .. })
    }
    /// The `detail` of a pipeline error (empty otherwise).
    pub fn detail(&self) -> &str {
        match self {
            PipeError::Pipeline { detail, .. } => detail,
            PipeError::Other(s) => s,
            PipeError::Stop => "",
        }
    }
}

impl fmt::Display for PipeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PipeError::Stop => write!(f, "Processing stopped by user"),
            PipeError::Pipeline { stage, detail, .. } => write!(f, "{stage}: {detail}"),
            PipeError::Other(s) => write!(f, "{s}"),
        }
    }
}

impl std::error::Error for PipeError {}

impl From<std::io::Error> for PipeError {
    fn from(e: std::io::Error) -> Self {
        PipeError::Other(e.to_string())
    }
}

pub type PResult<T> = Result<T, PipeError>;

/// Truncate to at most `n` bytes on a char boundary (`substr(0, n)`).
pub fn head(s: &str, n: usize) -> &str {
    if s.len() <= n {
        return s;
    }
    let mut end = n;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

// ── Callback types ──────────────────────────────────────────────────────────

pub type NoteCb<'a> = &'a (dyn Fn(&str) + Sync);
/// `(stage, src_size, out_size, src_dur, out_dur, info)`
pub type MetricCb<'a> = &'a (dyn Fn(&str, i64, i64, f64, f64, &str) + Sync);
/// `(pct, eta_secs, written, target)`
pub type GuiCb<'a> = &'a (dyn Fn(f32, f32, i64, i64) + Sync);
/// `(out_time_sec, bytes_written, target_bytes)`
pub type ProgressCb<'a> = &'a mut dyn FnMut(f64, i64, i64);

// ── Probe data ──────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Default, PartialEq)]
pub struct ProbeSig {
    pub has_v: bool,
    pub has_a: bool,
    pub v_codec: String,
    pub v_pix: String,
    pub a_codec: String,
    pub v_w: i32,
    pub v_h: i32,
    pub a_sr: i32,
    pub a_ch: i32,
    pub v_fps: f64,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct StreamInfo {
    pub codec_type: String,
    pub duration: f64,
}

/// Everything the pipeline needs from one `ffprobe -show_format -show_streams`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ProbeInfo {
    pub nb_streams: usize,
    pub format_duration: f64,
    pub streams: Vec<StreamInfo>,
    pub sig: ProbeSig,
}

fn num(v: Option<&serde_json::Value>) -> f64 {
    match v {
        Some(serde_json::Value::String(s)) => s.trim().parse::<f64>().unwrap_or(0.0),
        Some(serde_json::Value::Number(n)) => n.as_f64().unwrap_or(0.0),
        _ => 0.0,
    }
}

/// Parse `"30000/1001"` style rationals; 0 when invalid.
pub fn parse_rate(s: &str) -> f64 {
    let mut it = s.split('/');
    let n: f64 = it.next().and_then(|x| x.trim().parse().ok()).unwrap_or(0.0);
    let d: f64 = it.next().and_then(|x| x.trim().parse().ok()).unwrap_or(1.0);
    if n > 0.0 && d > 0.0 {
        n / d
    } else {
        0.0
    }
}

/// Parse ffprobe JSON (`-print_format json -show_format -show_streams`).
pub fn parse_probe_json(text: &str) -> Option<ProbeInfo> {
    let j: serde_json::Value = serde_json::from_str(text).ok()?;
    let mut info = ProbeInfo::default();
    let d = num(j.get("format").and_then(|f| f.get("duration")));
    if d.is_finite() && d > 0.0 {
        info.format_duration = d;
    }
    if let Some(streams) = j.get("streams").and_then(|s| s.as_array()) {
        info.nb_streams = streams.len();
        for st in streams {
            let ty = st.get("codec_type").and_then(|v| v.as_str()).unwrap_or("").to_string();
            let sd = num(st.get("duration"));
            let sd = if sd.is_finite() && sd > 0.0 { sd } else { 0.0 };
            let text = |k: &str| st.get(k).and_then(|v| v.as_str()).unwrap_or("").to_string();
            if ty == "video" && !info.sig.has_v {
                info.sig.has_v = true;
                info.sig.v_w = num(st.get("width")) as i32;
                info.sig.v_h = num(st.get("height")) as i32;
                info.sig.v_codec = text("codec_name");
                info.sig.v_pix = text("pix_fmt");
                let avg = parse_rate(&text("avg_frame_rate"));
                info.sig.v_fps = if avg > 0.0 { avg } else { parse_rate(&text("r_frame_rate")) };
            } else if ty == "audio" && !info.sig.has_a {
                info.sig.has_a = true;
                info.sig.a_codec = text("codec_name");
                info.sig.a_sr = num(st.get("sample_rate")) as i32;
                info.sig.a_ch = num(st.get("channels")) as i32;
            }
            info.streams.push(StreamInfo { codec_type: ty, duration: sd });
        }
    }
    Some(info)
}

impl ProbeInfo {
    pub fn ok(&self) -> bool {
        self.nb_streams > 0
    }

    /// Container duration, else the first stream that has one.
    pub fn duration(&self) -> f64 {
        if self.format_duration > 0.0 {
            return self.format_duration;
        }
        self.streams.iter().map(|s| s.duration).find(|d| *d > 0.0).unwrap_or(0.0)
    }

    /// Duration of stream `sel` (`"v:0"`, `"a:0"`), falling back to the
    /// container duration when the stream exists but carries none.
    pub fn stream_duration(&self, sel: &str) -> f64 {
        let ty = match sel.chars().next() {
            Some('v') | Some('V') => "video",
            Some('a') | Some('A') => "audio",
            _ => return 0.0,
        };
        let idx: usize = sel.split(':').nth(1).and_then(|s| s.parse().ok()).unwrap_or(0);
        match self.streams.iter().filter(|s| s.codec_type == ty).nth(idx) {
            Some(st) if st.duration > 0.0 => st.duration,
            Some(_) => self.format_duration.max(0.0),
            None => 0.0,
        }
    }

    /// `ffprobeBestDuration`: container duration, else max of v:0 / a:0.
    pub fn best_duration(&self) -> f64 {
        let d = self.duration();
        if d > 0.0 {
            return d;
        }
        d.max(self.stream_duration("v:0")).max(self.stream_duration("a:0"))
    }
}

/// Largest absolute gap between consecutive timestamps of one sample window.
pub fn max_pts_jump(pts: &[f64]) -> f64 {
    pts.windows(2).map(|w| (w[1] - w[0]).abs()).fold(0.0, f64::max)
}

/// Parse `ffprobe -show_entries packet=pts_time -of csv=p=0` lines.
pub fn parse_pts_lines(text: &str) -> Vec<f64> {
    text.lines()
        .filter_map(|l| l.trim().trim_end_matches(',').parse::<f64>().ok())
        .filter(|v| v.is_finite())
        .collect()
}

/// The 20 evenly spaced sample points used for the PTS-jump scan.
pub fn pts_sample_points(duration: f64) -> Vec<f64> {
    const NUM_SAMPLES: usize = 20;
    if duration <= 0.0 {
        return Vec::new();
    }
    let interval = duration / (NUM_SAMPLES as f64 + 1.0);
    (0..NUM_SAMPLES).map(|i| (i as f64 + 1.0) * interval).collect()
}

/// State of the `-progress pipe:2` key=value stream.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct ProgressState {
    pub out_time: f64,
    pub bytes: i64,
}

/// What one stderr line meant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProgressLine {
    Update,
    End,
}

impl ProgressState {
    /// Feed one line (already trimmed of `\r`).
    pub fn feed(&mut self, line: &str) -> ProgressLine {
        if let Some(v) = line.strip_prefix("out_time_ms=") {
            if let Ok(us) = v.trim().parse::<f64>() {
                self.out_time = us / 1_000_000.0;
            }
        } else if let Some(v) = line.strip_prefix("total_size=") {
            if let Ok(b) = v.trim().parse::<i64>() {
                self.bytes = b;
            }
        } else if line == "progress=end" {
            return ProgressLine::End;
        }
        ProgressLine::Update
    }
}

// ── Runner ──────────────────────────────────────────────────────────────────

pub struct RunResult {
    pub exit_code: i32,
    pub output: String,
}

/// Shared FFmpeg execution context: tool paths, encoder caches, the global
/// stop flag and the set of live child processes.
pub struct Ff {
    pub ffmpeg: String,
    pub ffprobe: String,
    stop: AtomicBool,
    children: Mutex<HashMap<u64, Arc<Mutex<Child>>>>,
    next_id: AtomicU64,
    encoders: OnceLock<BTreeMap<String, bool>>,
    cuda_ok: OnceLock<bool>,
    tools_ok: OnceLock<()>,
}

fn command(args: &[String], cwd: &Path) -> Option<Command> {
    let (prog, rest) = args.split_first()?;
    let mut c = Command::new(prog);
    c.args(rest).stdin(Stdio::null());
    if !cwd.as_os_str().is_empty() {
        c.current_dir(cwd);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        c.creation_flags(CREATE_NO_WINDOW);
    }
    Some(c)
}

impl Ff {
    pub fn new(ffmpeg: &str, ffprobe: &str) -> Self {
        Ff {
            ffmpeg: ffmpeg.to_string(),
            ffprobe: ffprobe.to_string(),
            stop: AtomicBool::new(false),
            children: Mutex::new(HashMap::new()),
            next_id: AtomicU64::new(1),
            encoders: OnceLock::new(),
            cuda_ok: OnceLock::new(),
            tools_ok: OnceLock::new(),
        }
    }

    // ── Global stop ────────────────────────────────────────────────────────

    pub fn stop_requested(&self) -> bool {
        self.stop.load(Ordering::SeqCst)
    }

    /// Set the stop flag and terminate every tracked child process.
    pub fn request_stop(&self) {
        self.stop.store(true, Ordering::SeqCst);
        self.kill_all();
    }

    pub fn reset_stop(&self) {
        self.stop.store(false, Ordering::SeqCst);
    }

    pub fn kill_all(&self) {
        let children: Vec<Arc<Mutex<Child>>> = match self.children.lock() {
            Ok(g) => g.values().cloned().collect(),
            Err(_) => return,
        };
        for c in children {
            if let Ok(mut c) = c.lock() {
                let _ = c.kill();
            }
        }
    }

    fn track(&self, child: Child) -> (u64, Arc<Mutex<Child>>) {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let arc = Arc::new(Mutex::new(child));
        if let Ok(mut g) = self.children.lock() {
            g.insert(id, arc.clone());
        }
        // A stop that raced with the spawn must still kill this child.
        if self.stop_requested() {
            if let Ok(mut c) = arc.lock() {
                let _ = c.kill();
            }
        }
        (id, arc)
    }

    fn finish(&self, id: u64, child: &Arc<Mutex<Child>>) -> i32 {
        // The pipe hit EOF, so the process is exiting; poll instead of holding
        // the lock inside wait() so kill_all() can never deadlock against us.
        let code = loop {
            let status = match child.lock() {
                Ok(mut c) => c.try_wait(),
                Err(_) => break -1,
            };
            match status {
                Ok(Some(st)) => break st.code().unwrap_or(-1),
                Ok(None) => std::thread::sleep(std::time::Duration::from_millis(10)),
                Err(_) => break -1,
            }
        };
        if let Ok(mut g) = self.children.lock() {
            g.remove(&id);
        }
        code
    }

    // ── Low-level runners ──────────────────────────────────────────────────

    /// Run a process capturing stderr (or stdout), feeding each line of the
    /// captured stream to `on_line`. Returns the exit code, or `None` when the
    /// process could not be launched.
    fn run_lines(
        &self,
        args: &[String],
        cwd: &Path,
        capture_stdout: bool,
        mut on_line: impl FnMut(&str) -> bool,
    ) -> Option<i32> {
        let mut c = command(args, cwd)?;
        if capture_stdout {
            c.stdout(Stdio::piped()).stderr(Stdio::null());
        } else {
            c.stdout(Stdio::null()).stderr(Stdio::piped());
        }
        let mut child = c.spawn().ok()?;
        let pipe: Box<dyn Read + Send> = if capture_stdout {
            Box::new(child.stdout.take()?)
        } else {
            Box::new(child.stderr.take()?)
        };
        let (id, tracked) = self.track(child);
        let mut reader = BufReader::new(pipe);
        let mut raw = Vec::new();
        let mut keep_parsing = true;
        loop {
            raw.clear();
            match reader.read_until(b'\n', &mut raw) {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
            if keep_parsing {
                let line = String::from_utf8_lossy(&raw);
                keep_parsing = on_line(line.trim_end_matches(['\r', '\n']));
            }
        }
        Some(self.finish(id, &tracked))
    }

    /// Run a process and capture one stream in full.
    pub fn run_process(&self, args: &[String], cwd: &Path, capture_stdout: bool) -> RunResult {
        let mut output = String::new();
        match self.run_lines(args, cwd, capture_stdout, |l| {
            output.push_str(l);
            output.push('\n');
            true
        }) {
            Some(exit_code) => RunResult { exit_code, output },
            None => RunResult { exit_code: -1, output: "CreateProcess failed".into() },
        }
    }

    /// Run FFmpeg; with a progress callback `-progress pipe:2 -nostats` is
    /// injected and parsed from stderr.
    pub fn run_ffmpeg(
        &self,
        cmd: &[String],
        cwd: &Path,
        stage: &str,
        mut prog: Option<ProgressCb>,
        target_bytes: i64,
        note: Option<NoteCb>,
    ) -> PResult<()> {
        if self.stop_requested() {
            return Err(PipeError::Stop);
        }
        let full = if prog.is_some() { cmd::with_progress(cmd) } else { cmd.to_vec() };
        if let Some(n) = note {
            n(stage);
        }
        let mut stderr_buf = String::new();
        let mut state = ProgressState::default();
        let has_prog = prog.is_some();
        let code = self.run_lines(&full, cwd, false, |line| {
            if !has_prog {
                stderr_buf.push_str(line);
                stderr_buf.push('\n');
                return true;
            }
            let is_kv = line.split_once('=').is_some_and(|(k, _)| {
                !k.is_empty() && k.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
            });
            if !is_kv {
                // Real diagnostics, not progress chatter: keep for error text.
                stderr_buf.push_str(line);
                stderr_buf.push('\n');
            }
            if state.feed(line) == ProgressLine::End {
                return true; // keep draining so late diagnostics are captured
            }
            if is_kv {
                if let Some(p) = prog.as_mut() {
                    p(state.out_time, state.bytes, target_bytes);
                }
            }
            true
        });
        let Some(code) = code else {
            if let Some(n) = note {
                n(&format!("{stage} failed (CreateProcess)"));
            }
            return Err(PipeError::pipeline(cwd, stage, "Failed to launch FFmpeg"));
        };
        if self.stop_requested() {
            return Err(PipeError::Stop);
        }
        if code != 0 {
            if let Some(n) = note {
                n(&format!("{stage} failed"));
            }
            let detail = if stderr_buf.trim().is_empty() {
                format!("ffmpeg exited {code}")
            } else {
                head(&stderr_buf, 800).to_string()
            };
            return Err(PipeError::pipeline(cwd, stage, detail));
        }
        if let Some(n) = note {
            n(&format!("{stage} OK"));
        }
        Ok(())
    }

    // ── FFprobe helpers ────────────────────────────────────────────────────

    fn full_path(fp: &Path, cwd: &Path) -> PathBuf {
        if fp.is_absolute() {
            fp.to_path_buf()
        } else {
            cwd.join(fp.file_name().unwrap_or(fp.as_os_str()))
        }
    }

    /// One ffprobe call returning container + stream info. `None` when the
    /// file cannot be opened.
    pub fn probe(&self, fp: &Path, cwd: &Path) -> Option<ProbeInfo> {
        let full = Self::full_path(fp, cwd);
        let args = vec![
            self.ffprobe.clone(),
            "-v".into(),
            "error".into(),
            "-print_format".into(),
            "json".into(),
            "-show_format".into(),
            "-show_streams".into(),
            full.to_string_lossy().into_owned(),
        ];
        let r = self.run_process(&args, cwd, true);
        if r.exit_code != 0 {
            return None;
        }
        parse_probe_json(&r.output)
    }

    pub fn probe_ok(&self, fp: &Path, cwd: &Path) -> bool {
        self.probe(fp, cwd).is_some_and(|p| p.ok())
    }

    pub fn best_duration(&self, fp: &Path, cwd: &Path) -> f64 {
        self.probe(fp, cwd).map(|p| p.best_duration()).unwrap_or(0.0)
    }

    pub fn probe_signature(&self, fp: &Path, cwd: &Path) -> ProbeSig {
        self.probe(fp, cwd).map(|p| p.sig).unwrap_or_default()
    }

    /// Highest packet PTS across all streams (reads every packet: slow, but
    /// accurate for truncated files).
    pub fn last_packet_pts(&self, fp: &Path, cwd: &Path) -> f64 {
        let full = Self::full_path(fp, cwd);
        let args: Vec<String> = [
            self.ffprobe.as_str(), "-v", "error", "-fflags", "+discardcorrupt", "-show_entries",
            "packet=pts_time", "-of", "csv=p=0",
        ]
        .iter()
        .map(|s| s.to_string())
        .chain(std::iter::once(full.to_string_lossy().into_owned()))
        .collect();
        let mut max_pts = 0.0f64;
        self.run_lines(&args, cwd, true, |line| {
            if let Ok(v) = line.trim().trim_end_matches(',').parse::<f64>() {
                if v.is_finite() && v > max_pts {
                    max_pts = v;
                }
            }
            true
        });
        max_pts
    }

    /// Largest PTS gap between consecutive video packets, sampled in 20
    /// windows of 100 packets spread evenly through the file.
    pub fn detect_max_pts_jump(&self, fp: &Path, cwd: &Path) -> f64 {
        let full = Self::full_path(fp, cwd);
        let Some(info) = self.probe(&full, cwd) else {
            return 0.0;
        };
        if !info.sig.has_v || info.format_duration <= 0.0 {
            return 0.0;
        }
        let mut max_jump = 0.0f64;
        for t in pts_sample_points(info.format_duration) {
            if self.stop_requested() {
                break;
            }
            let args: Vec<String> = vec![
                self.ffprobe.clone(),
                "-v".into(),
                "error".into(),
                "-select_streams".into(),
                "v:0".into(),
                "-read_intervals".into(),
                format!("{t:.3}%+#100"),
                "-show_entries".into(),
                "packet=pts_time".into(),
                "-of".into(),
                "csv=p=0".into(),
                full.to_string_lossy().into_owned(),
            ];
            let r = self.run_process(&args, cwd, true);
            max_jump = max_jump.max(max_pts_jump(&parse_pts_lines(&r.output)));
        }
        max_jump
    }

    /// Are both `ffmpeg` and `ffprobe` runnable? The pipeline deletes files
    /// it cannot probe, so a missing tool must fail loudly instead of making
    /// every recording look unreadable. Only success is cached.
    pub fn tools_ok(&self) -> Result<(), String> {
        if self.tools_ok.get().is_some() {
            return Ok(());
        }
        for tool in [&self.ffprobe, &self.ffmpeg] {
            let args = vec![tool.clone(), "-version".to_string()];
            let r = self.run_process(&args, Path::new(""), true);
            if r.exit_code != 0 {
                return Err(format!("cannot run '{tool}' (set FFMPEG / FFPROBE or add them to PATH)"));
            }
        }
        let _ = self.tools_ok.set(());
        Ok(())
    }

    // ── Encoder / hardware detection ───────────────────────────────────────

    pub fn detect_encoders(&self) -> &BTreeMap<String, bool> {
        self.encoders.get_or_init(|| {
            let args = vec![self.ffmpeg.clone(), "-hide_banner".into(), "-encoders".into()];
            let r = self.run_process(&args, Path::new(""), true);
            cmd::parse_encoders(&r.output)
        })
    }

    pub fn has_encoder(&self, name: &str) -> bool {
        self.detect_encoders().get(name).copied().unwrap_or(false)
    }

    pub fn aac_encoder_name(&self) -> &'static str {
        if self.has_encoder("aac_mf") {
            "aac_mf"
        } else {
            "aac"
        }
    }

    /// Can a CUDA device be created? Cached after the first call.
    pub fn has_cuda_hwaccel(&self) -> bool {
        *self.cuda_ok.get_or_init(|| {
            let args: Vec<String> = [
                self.ffmpeg.as_str(), "-hide_banner", "-v", "error", "-init_hw_device", "cuda=cu",
                "-f", "lavfi", "-i", "color=black:s=64x64:d=0.1", "-frames:v", "1", "-f", "null", "-",
            ]
            .iter()
            .map(|s| s.to_string())
            .collect();
            self.run_process(&args, Path::new(""), false).exit_code == 0
        })
    }

    /// Snapshot of the option values command builders need.
    pub fn opts(&self, audio_sr: i32, audio_ch: i32) -> FfOpts {
        FfOpts {
            ffmpeg: self.ffmpeg.clone(),
            audio_sr,
            audio_ch,
            aac: self.aac_encoder_name().to_string(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PROBE: &str = r#"{
      "streams": [
        {"index":0,"codec_name":"h264","codec_type":"video","width":1920,"height":1080,
         "pix_fmt":"yuvj420p","r_frame_rate":"60/1","avg_frame_rate":"30000/1001","duration":"12.500000"},
        {"index":1,"codec_name":"aac","codec_type":"audio","sample_rate":"44100","channels":2},
        {"index":2,"codec_name":"aac","codec_type":"audio","sample_rate":"48000","channels":6,"duration":"11.0"}
      ],
      "format": {"filename":"x.mkv","duration":"13.250000","size":"1000"}
    }"#;

    #[test]
    fn probe_json_parsed() {
        let p = parse_probe_json(PROBE).unwrap();
        assert!(p.ok());
        assert_eq!(p.nb_streams, 3);
        assert_eq!(p.format_duration, 13.25);
        assert!(p.sig.has_v && p.sig.has_a);
        assert_eq!((p.sig.v_w, p.sig.v_h), (1920, 1080));
        assert_eq!(p.sig.v_codec, "h264");
        assert_eq!(p.sig.v_pix, "yuvj420p");
        assert!((p.sig.v_fps - 29.97).abs() < 0.01);
        assert_eq!(p.sig.a_codec, "aac");
        assert_eq!((p.sig.a_sr, p.sig.a_ch), (44100, 2));
        assert_eq!(p.duration(), 13.25);
        assert_eq!(p.stream_duration("v:0"), 12.5);
        assert_eq!(p.stream_duration("a:0"), 13.25); // falls back to container
        assert_eq!(p.stream_duration("a:1"), 11.0);
        assert_eq!(p.stream_duration("a:5"), 0.0);
        assert_eq!(p.stream_duration("s:0"), 0.0);
        assert_eq!(p.best_duration(), 13.25);
    }

    #[test]
    fn probe_without_container_duration() {
        let p = parse_probe_json(
            r#"{"streams":[{"codec_type":"video","avg_frame_rate":"0/0","r_frame_rate":"25/1"},
                           {"codec_type":"audio","duration":"7.5"}],
                "format":{"duration":"N/A"}}"#,
        )
        .unwrap();
        assert_eq!(p.format_duration, 0.0);
        assert_eq!(p.duration(), 7.5);
        assert_eq!(p.best_duration(), 7.5);
        assert_eq!(p.sig.v_fps, 25.0);
        assert_eq!(p.stream_duration("v:0"), 0.0);

        let empty = parse_probe_json("{}").unwrap();
        assert!(!empty.ok());
        assert_eq!(empty.best_duration(), 0.0);
        assert!(parse_probe_json("garbage").is_none());
    }

    #[test]
    fn rates() {
        assert_eq!(parse_rate("30/1"), 30.0);
        assert_eq!(parse_rate("0/0"), 0.0);
        assert_eq!(parse_rate("25"), 25.0);
        assert_eq!(parse_rate(""), 0.0);
    }

    #[test]
    fn pts_jump_math() {
        assert_eq!(max_pts_jump(&[]), 0.0);
        assert_eq!(max_pts_jump(&[1.0]), 0.0);
        let j = max_pts_jump(&[0.0, 0.04, 0.08, 5.08, 5.04]);
        assert!((j - 5.0).abs() < 1e-9);
        assert_eq!(parse_pts_lines("0.000000\n0.040000,\nN/A\n\n1.5\r\n"), vec![0.0, 0.04, 1.5]);
    }

    #[test]
    fn sample_points() {
        let p = pts_sample_points(210.0);
        assert_eq!(p.len(), 20);
        assert!((p[0] - 10.0).abs() < 1e-9);
        assert!((p[19] - 200.0).abs() < 1e-9);
        assert!(pts_sample_points(0.0).is_empty());
    }

    #[test]
    fn progress_parsing() {
        let mut s = ProgressState::default();
        assert_eq!(s.feed("frame=10"), ProgressLine::Update);
        assert_eq!(s.feed("out_time_ms=2500000"), ProgressLine::Update);
        assert_eq!(s.feed("total_size=4096"), ProgressLine::Update);
        assert_eq!(s.feed("total_size=N/A"), ProgressLine::Update);
        assert_eq!(s, ProgressState { out_time: 2.5, bytes: 4096 });
        assert_eq!(s.feed("progress=continue"), ProgressLine::Update);
        assert_eq!(s.feed("progress=end"), ProgressLine::End);
    }

    #[test]
    fn head_respects_char_boundaries() {
        assert_eq!(head("hello", 10), "hello");
        assert_eq!(head("hello", 2), "he");
        assert_eq!(head("h\u{e9}llo", 2), "h");
    }

    #[test]
    fn error_display() {
        let e = PipeError::pipeline(Path::new("x"), "remux", "boom");
        assert_eq!(e.to_string(), "remux: boom");
        assert!(e.is_pipeline());
        assert_eq!(e.detail(), "boom");
        assert_eq!(PipeError::Stop.to_string(), "Processing stopped by user");
        assert!(!PipeError::Stop.is_pipeline());
    }

    #[test]
    fn missing_binary_is_a_pipeline_error() {
        let ff = Ff::new("this-ffmpeg-does-not-exist-xyz", "this-ffprobe-does-not-exist-xyz");
        let cmd = vec![ff.ffmpeg.clone(), "-version".to_string()];
        let err = ff.run_ffmpeg(&cmd, Path::new(""), "stage", None, 0, None).unwrap_err();
        assert_eq!(err.detail(), "Failed to launch FFmpeg");
        assert!(!ff.probe_ok(Path::new("nope.mkv"), Path::new("")));
        ff.request_stop();
        assert_eq!(ff.run_ffmpeg(&cmd, Path::new(""), "stage", None, 0, None), Err(PipeError::Stop));
        ff.reset_stop();
        assert!(!ff.stop_requested());
    }
}
