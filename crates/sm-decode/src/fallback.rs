//! ffmpeg / ffprobe fallback behind the same interface, for inputs the
//! native path does not handle (other containers and codecs, URLs).
//! Nothing here runs unless the native path reported
//! [`crate::Error::Unsupported`] (or the caller asks for it).

use crate::error::{Error, Result};
use crate::frame::RgbFrame;
use crate::probe::{MediaProbe, StreamProbe};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

fn command(bin: &Path) -> Command {
    let mut c = Command::new(bin);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        c.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    c.stdin(Stdio::null());
    c
}

/// `name` next to the running executable, else on PATH. `None` when it
/// cannot be found (so no process is ever spawned in vain).
pub fn find_tool(name: &str) -> Option<PathBuf> {
    let exe = if cfg!(windows) { format!("{name}.exe") } else { name.to_string() };
    if let Some(dir) = std::env::current_exe().ok().and_then(|p| p.parent().map(Path::to_path_buf)) {
        let p = dir.join(&exe);
        if p.is_file() {
            return Some(p);
        }
    }
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path).map(|d| d.join(&exe)).find(|p| p.is_file())
}

/// `ffprobe` beside a known ffmpeg binary, else found like [`find_tool`].
pub fn ffprobe_beside(ffmpeg: &Path) -> Option<PathBuf> {
    let name = if cfg!(windows) { "ffprobe.exe" } else { "ffprobe" };
    ffmpeg.parent().map(|d| d.join(name)).filter(|p| p.is_file()).or_else(|| find_tool("ffprobe"))
}

/// True when `bin` can be spawned (an absolute path that exists, or a bare
/// name found on PATH).
pub fn available(bin: &Path) -> bool {
    if bin.components().count() > 1 || bin.is_absolute() {
        return bin.is_file();
    }
    find_tool(bin.file_stem().and_then(|s| s.to_str()).unwrap_or("ffmpeg")).is_some()
}

/// Run a child process, collecting stdout, killing it after `timeout`.
fn run(mut cmd: Command, timeout: Duration) -> Result<(bool, Vec<u8>)> {
    let mut child = cmd.stdout(Stdio::piped()).stderr(Stdio::null()).spawn()?;
    let mut stdout = child.stdout.take().ok_or_else(|| Error::invalid("no stdout"))?;
    let reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stdout.read_to_end(&mut buf);
        buf
    });
    let deadline = Instant::now() + timeout;
    let ok = loop {
        match child.try_wait()? {
            Some(status) => break status.success(),
            None if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(10)),
            None => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(Error::invalid("ffmpeg timed out"));
            }
        }
    };
    Ok((ok, reader.join().unwrap_or_default()))
}

/// One frame at `time`, Lanczos-scaled by ffmpeg to `w` x `h`, RGB24.
pub fn grab_rgb(ffmpeg: &Path, input: &str, time: f64, w: u32, h: u32) -> Result<RgbFrame> {
    let mut cmd = command(ffmpeg);
    cmd.args(["-v", "error", "-nostdin"]);
    if time > 0.0 {
        cmd.args(["-ss", &format!("{time:.3}")]);
    }
    cmd.args(["-i", input, "-map", "0:v:0", "-frames:v", "1", "-an", "-sn", "-dn"]);
    cmd.args(["-vf", &format!("scale={w}:{h}:flags=lanczos+accurate_rnd+full_chroma_int,setsar=1")]);
    cmd.args(["-pix_fmt", "rgb24", "-f", "rawvideo", "pipe:1"]);
    let (_, mut out) = run(cmd, Duration::from_secs(60))?;
    let need = (w * h * 3) as usize;
    if out.len() < need {
        return Err(Error::NoFrame);
    }
    out.truncate(need);
    Ok(RgbFrame { width: w, height: h, rgb: out, time })
}

/// One frame at `time` as JPEG, `width` wide (ffmpeg `scale=W:-2`).
pub fn grab_jpeg(ffmpeg: &Path, input: &str, time: f64, width: u32, qscale: u32) -> Result<Vec<u8>> {
    let mut cmd = command(ffmpeg);
    cmd.args(["-nostdin", "-hide_banner", "-loglevel", "error"]);
    if time > 0.0 {
        cmd.args(["-ss", &format!("{time:.3}")]);
    }
    cmd.args(["-i", input, "-frames:v", "1", "-vf", &format!("scale={width}:-2"), "-q:v", &qscale.to_string(), "-f", "mjpeg", "pipe:1"]);
    let (_, out) = run(cmd, Duration::from_secs(25))?;
    if out.len() > 2 && out.starts_with(&[0xFF, 0xD8]) {
        Ok(out)
    } else {
        Err(Error::NoFrame)
    }
}

/// `ffprobe -show_format -show_streams` as a [`MediaProbe`].
pub fn ffprobe(ffprobe: &Path, input: &Path) -> Result<MediaProbe> {
    let mut cmd = command(ffprobe);
    cmd.args(["-v", "error", "-print_format", "json", "-show_format", "-show_streams"]).arg(input);
    let (ok, out) = run(cmd, Duration::from_secs(60))?;
    if !ok {
        return Err(Error::invalid("ffprobe failed"));
    }
    parse_ffprobe_json(&String::from_utf8_lossy(&out))
}

fn rate(s: &str) -> f64 {
    match s.split_once('/') {
        Some((n, d)) => {
            let (n, d) = (n.trim().parse::<f64>().unwrap_or(0.0), d.trim().parse::<f64>().unwrap_or(0.0));
            if d > 0.0 { n / d } else { 0.0 }
        }
        None => s.trim().parse().unwrap_or(0.0),
    }
}

pub fn parse_ffprobe_json(text: &str) -> Result<MediaProbe> {
    use serde_json::Value;
    let j: Value = serde_json::from_str(text).map_err(|e| Error::invalid(format!("ffprobe json: {e}")))?;
    let num = |v: &Value, k: &str| -> f64 {
        match v.get(k) {
            Some(Value::String(s)) => s.parse().unwrap_or(0.0),
            Some(Value::Number(n)) => n.as_f64().unwrap_or(0.0),
            _ => 0.0,
        }
    };
    let tags = |v: &Value| -> Vec<(String, String)> {
        v.get("tags").and_then(|t| t.as_object()).map(|m| m.iter().map(|(k, v)| (k.clone(), v.as_str().map(str::to_string).unwrap_or_else(|| v.to_string()))).collect()).unwrap_or_default()
    };
    let mut p = MediaProbe::default();
    if let Some(f) = j.get("format") {
        p.format_name = f.get("format_name").and_then(|v| v.as_str()).unwrap_or("").to_string();
        let d = num(f, "duration");
        p.duration = (d.is_finite() && d > 0.0).then_some(d);
        let s = num(f, "start_time");
        p.start_time = f.get("start_time").map(|_| s);
        p.size = num(f, "size") as u64;
        p.bit_rate = num(f, "bit_rate") as u64;
        p.tags = tags(f);
    }
    for s in j.get("streams").and_then(|s| s.as_array()).into_iter().flatten() {
        let str_of = |k: &str| s.get(k).and_then(|v| v.as_str()).unwrap_or("").to_string();
        let mut fps = rate(&str_of("avg_frame_rate"));
        if fps <= 0.0 {
            fps = rate(&str_of("r_frame_rate"));
        }
        let side: Vec<&Value> = s.get("side_data_list").and_then(|l| l.as_array()).map(|l| l.iter().collect()).unwrap_or_default();
        let side_type = |e: &Value| e.get("side_data_type").and_then(|t| t.as_str()).unwrap_or("").to_lowercase();
        let rotation = side.iter().find_map(|e| e.get("rotation").and_then(|r| r.as_f64())).unwrap_or(0.0) as i32;
        p.streams.push(StreamProbe {
            index: s.get("index").and_then(|v| v.as_u64()).unwrap_or(0) as usize,
            codec_type: str_of("codec_type"),
            codec_name: str_of("codec_name"),
            width: s.get("width").and_then(|v| v.as_u64()).unwrap_or(0) as u32,
            height: s.get("height").and_then(|v| v.as_u64()).unwrap_or(0) as u32,
            fps,
            sample_rate: num(s, "sample_rate") as u32,
            channels: s.get("channels").and_then(|v| v.as_u64()).unwrap_or(0) as u32,
            attached_pic: s.get("disposition").and_then(|d| d.get("attached_pic")).and_then(|v| v.as_i64()).unwrap_or(0) != 0,
            tags: tags(s),
            stereo3d: side.iter().any(|e| side_type(e).contains("stereo")),
            spherical: side.iter().any(|e| side_type(e).contains("spherical")),
            rotation,
            track_id: None,
        });
    }
    Ok(p)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_ffprobe_output() {
        let j = r#"{"streams":[{"index":0,"codec_name":"h264","codec_type":"video","width":1280,"height":720,"avg_frame_rate":"30000/1001","disposition":{"attached_pic":0}},
            {"index":1,"codec_name":"mjpeg","codec_type":"video","disposition":{"attached_pic":1},"tags":{"filename":"cover.jpg"}}],
            "format":{"format_name":"matroska,webm","duration":"12.5","size":"1000","tags":{"THUMBNAILED":"1"}}}"#;
        let p = parse_ffprobe_json(j).unwrap();
        assert_eq!(p.duration, Some(12.5));
        assert!((p.video().unwrap().fps - 29.97).abs() < 0.01);
        assert!(p.cover().is_some());
        assert_eq!(p.tag("thumbnailed"), Some("1"));
        assert!(parse_ffprobe_json("nope").is_err());
        assert_eq!(rate("0/0"), 0.0);
    }

    #[test]
    fn missing_tools_are_detected() {
        assert!(!available(Path::new("Z:/definitely/not/here/ffmpeg.exe")));
    }
}
