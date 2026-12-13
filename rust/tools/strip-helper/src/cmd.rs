//! Pure FFmpeg command-line builders. Every argument vector the pipeline
//! runs is produced here so it can be unit-tested without spawning anything.
//! Argument order matches `pipeline.cpp` one-to-one.

use std::collections::BTreeMap;

/// Values that used to be mutable globals in `config.h`.
#[derive(Debug, Clone, PartialEq)]
pub struct FfOpts {
    pub ffmpeg: String,
    pub audio_sr: i32,
    pub audio_ch: i32,
    /// `aac_mf` when available, else `aac`.
    pub aac: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct EncoderArgs {
    pub args: Vec<String>,
    pub label: String,
}

impl EncoderArgs {
    pub fn is_software(&self) -> bool {
        self.label.contains("libx264") || self.label.contains("libx265")
    }
    pub fn is_nvenc(&self) -> bool {
        self.label.contains("nvenc")
    }
}

/// The encoder names the ladder knows about.
pub const KNOWN_ENCODERS: [&str; 11] = [
    "h264_nvenc", "hevc_nvenc", "av1_nvenc", "h264_qsv", "hevc_qsv", "av1_qsv", "h264_amf",
    "hevc_amf", "av1_amf", "libx264", "libx265",
];

fn sv(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| s.to_string()).collect()
}

fn ext(cmd: &mut Vec<String>, items: &[&str]) {
    cmd.extend(items.iter().map(|s| s.to_string()));
}

fn dot(name: &str) -> String {
    format!("./{name}")
}

/// `std::to_string(double)` formatting.
fn f6(v: f64) -> String {
    format!("{v:.6}")
}

/// Parse `ffmpeg -hide_banner -encoders` output into an availability map for
/// [`KNOWN_ENCODERS`] plus `aac_mf`.
pub fn parse_encoders(output: &str) -> BTreeMap<String, bool> {
    let mut found: BTreeMap<String, bool> = KNOWN_ENCODERS
        .iter()
        .map(|n| (n.to_string(), false))
        .collect();
    found.insert("aac_mf".into(), false);
    for line in output.lines() {
        let mut it = line.split_whitespace();
        let (Some(flags), Some(name)) = (it.next(), it.next()) else {
            continue;
        };
        // Flag column is exactly six characters such as "V....D" or "A....."
        if flags.len() != 6 || !matches!(flags.as_bytes()[0], b'V' | b'A' | b'S') {
            continue;
        }
        if let Some(slot) = found.get_mut(name) {
            *slot = true;
        }
    }
    found
}

/// Encoder ladder. CUDA mode: NVENC, then QSV/AMF, CPU last. CPU mode:
/// software encoders only.
pub fn encoder_argsets_fast(have: &BTreeMap<String, bool>, cuda: bool) -> Vec<EncoderArgs> {
    let has = |k: &str| have.get(k).copied().unwrap_or(false);
    let mut out = Vec::new();
    let mut add = |key: &str, args: &[&str], label: &str| {
        if has(key) {
            out.push(EncoderArgs { args: sv(args), label: label.to_string() });
        }
    };
    if cuda {
        add("hevc_nvenc", &["-c:v", "hevc_nvenc", "-preset", "p5", "-rc", "vbr", "-cq", "19", "-bf", "0"], "hevc_nvenc_p5_cq19");
        add("h264_nvenc", &["-c:v", "h264_nvenc", "-preset", "p5", "-rc", "vbr", "-cq", "19", "-bf", "0"], "h264_nvenc_p5_cq19");
        add("av1_nvenc", &["-c:v", "av1_nvenc", "-preset", "p5", "-rc", "vbr", "-cq", "23", "-bf", "0"], "av1_nvenc_p5_cq23");
        add("hevc_qsv", &["-c:v", "hevc_qsv", "-global_quality", "21", "-look_ahead", "0"], "hevc_qsv_gq21");
        add("h264_qsv", &["-c:v", "h264_qsv", "-global_quality", "21", "-look_ahead", "0"], "h264_qsv_gq21");
        add("av1_qsv", &["-c:v", "av1_qsv", "-global_quality", "27"], "av1_qsv_gq27");
        add("hevc_amf", &["-c:v", "hevc_amf", "-quality", "speed", "-usage", "transcoding"], "hevc_amf_speed");
        add("h264_amf", &["-c:v", "h264_amf", "-quality", "speed", "-usage", "transcoding"], "h264_amf_speed");
        add("av1_amf", &["-c:v", "av1_amf", "-quality", "speed", "-usage", "transcoding"], "av1_amf_speed");
    }
    add("libx264", &["-c:v", "libx264", "-preset", "veryfast", "-crf", "20", "-tune", "fastdecode"], "libx264_vfast_crf20");
    add("libx265", &["-c:v", "libx265", "-preset", "fast", "-x265-params", "crf=22:pmode=1:pme=1"], "libx265_fast_crf22");
    out
}

/// The three stream-copy remux strategies tried in order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PassMode {
    ADefault,
    BNoWallclock,
    CCopyTs,
}

impl PassMode {
    pub const ALL: [PassMode; 3] = [PassMode::ADefault, PassMode::BNoWallclock, PassMode::CCopyTs];
    pub fn label(self) -> &'static str {
        match self {
            PassMode::ADefault => "A_default",
            PassMode::BNoWallclock => "B_nowallclock",
            PassMode::CCopyTs => "C_copyts",
        }
    }
}

const MUX_TAIL: [&str; 6] = ["-muxpreload", "0", "-muxdelay", "0", "-max_interleave_delta", "0"];
const TS_RESET: [&str; 4] = ["-avoid_negative_ts", "make_zero", "-reset_timestamps", "1"];

pub fn build_pass_cmd(o: &FfOpts, mode: PassMode, in_name: &str, out_name: &str) -> Vec<String> {
    let mut cmd = vec![o.ffmpeg.clone(), "-y".into()];
    ext(&mut cmd, &[
        "-hide_banner", "-loglevel", "error", "-err_detect", "+ignore_err",
        "-analyzeduration", "2147483647", "-probesize", "2147483647",
    ]);
    let map = ["-map", "0:v:0?", "-map", "0:a?", "-dn", "-sn", "-c", "copy", "-copyinkf"];
    match mode {
        PassMode::ADefault => {
            ext(&mut cmd, &[
                "-fflags", "+genpts+igndts+discardcorrupt", "-use_wallclock_as_timestamps", "1",
                "-copytb", "0", "-i", in_name,
            ]);
            ext(&mut cmd, &map);
            ext(&mut cmd, &TS_RESET);
        }
        PassMode::BNoWallclock => {
            ext(&mut cmd, &["-fflags", "+genpts+igndts+discardcorrupt", "-i", in_name]);
            ext(&mut cmd, &map);
            ext(&mut cmd, &TS_RESET);
        }
        PassMode::CCopyTs => {
            ext(&mut cmd, &["-fflags", "+discardcorrupt", "-copyts", "-start_at_zero", "-i", in_name]);
            ext(&mut cmd, &map);
        }
    }
    ext(&mut cmd, &MUX_TAIL);
    cmd.push(out_name.to_string());
    cmd
}

/// Plain stream-copy remux to MKV (used for `.ts` parts and the merged file).
pub fn build_streamcopy_cmd(o: &FfOpts, src: &str, dst: &str) -> Vec<String> {
    let mut cmd = vec![o.ffmpeg.clone()];
    ext(&mut cmd, &[
        "-y", "-hide_banner", "-loglevel", "error", "-fflags", "+genpts+discardcorrupt",
        "-analyzeduration", "2147483647", "-probesize", "2147483647", "-err_detect", "+ignore_err",
        "-i", &dot(src), "-map", "0", "-c", "copy", "-copyinkf",
    ]);
    ext(&mut cmd, &TS_RESET);
    ext(&mut cmd, &MUX_TAIL);
    cmd.push(dot(dst));
    cmd
}

/// Which timestamp-rebuild filters a re-encode uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FilterKind {
    /// `setpts=PTS-STARTPTS` + async audio resample (salvage).
    Salvage,
    /// `setpts=N/fps/TB` sequential frame numbering (PTS repair).
    Repair,
}

/// Video / audio filter strings for a re-encode. `pix_fmt` starting with
/// `yuvj` means full-range and gets converted to TV range.
pub fn reencode_filters(kind: FilterKind, fps: i32, pix_fmt: &str) -> (String, String) {
    let mut vf = match kind {
        FilterKind::Salvage => "setpts=PTS-STARTPTS".to_string(),
        FilterKind::Repair => format!("setpts=N/{fps}/TB"),
    };
    if pix_fmt.starts_with("yuvj") {
        vf.push_str(",scale=in_range=full:out_range=tv");
    }
    vf.push_str(",format=yuv420p");
    let af = match kind {
        FilterKind::Salvage => "asetpts=PTS-STARTPTS,aresample=async=1:min_comp=0.001:first_pts=0",
        FilterKind::Repair => "asetpts=N/SR/TB",
    };
    (vf, af.to_string())
}

/// Round the probed frame rate; fall back to the configured default.
pub fn pick_fps(probed: f64, default_fps: i32) -> i32 {
    let fps = (probed.round() as i32).max(0);
    if fps == 0 {
        default_fps
    } else {
        fps
    }
}

/// Inputs shared by the ladder re-encode commands.
#[derive(Debug, Clone)]
pub struct ReencodeJob<'a> {
    pub src: &'a str,
    pub dst: &'a str,
    pub vf: &'a str,
    pub af: &'a str,
    pub fps: i32,
    pub has_audio: bool,
    /// Duration used for the `anullsrc` silent track when there is no audio.
    pub silent_dur: f64,
}

/// One rung of the encoder ladder (salvage and PTS repair share this shape).
pub fn build_ladder_cmd(o: &FfOpts, job: &ReencodeJob, enc: &EncoderArgs, cuda_decode: bool) -> Vec<String> {
    let mut cmd = vec![o.ffmpeg.clone()];
    ext(&mut cmd, &[
        "-y", "-hide_banner", "-loglevel", "error", "-fflags", "+genpts+discardcorrupt",
        "-err_detect", "+ignore_err",
    ]);
    if cuda_decode {
        ext(&mut cmd, &["-hwaccel", "cuda"]);
    }
    ext(&mut cmd, &["-i", &dot(job.src)]);
    if job.has_audio {
        ext(&mut cmd, &["-map", "0:v:0?", "-map", "0:a:0?"]);
    } else {
        ext(&mut cmd, &[
            "-f", "lavfi", "-t", &f6(job.silent_dur), "-i",
            &format!("anullsrc=r={}:cl=stereo", o.audio_sr),
            "-map", "0:v:0?", "-map", "1:a:0",
        ]);
    }
    ext(&mut cmd, &["-vf", job.vf, "-af", job.af, "-vsync", "cfr", "-r", &job.fps.to_string()]);
    cmd.extend(enc.args.iter().cloned());
    ext(&mut cmd, &["-c:a", &o.aac, "-ar", &o.audio_sr.to_string(), "-ac", &o.audio_ch.to_string()]);
    ext(&mut cmd, &TS_RESET);
    cmd.push(dot(job.dst));
    cmd
}

/// Bare NVENC fallback (`-preset p4 -cq 22`), tried once before CPU.
pub fn build_nvenc_bare_cmd(o: &FfOpts, job: &ReencodeJob, enc_name: &str) -> Vec<String> {
    let mut cmd = vec![o.ffmpeg.clone()];
    ext(&mut cmd, &[
        "-y", "-hide_banner", "-loglevel", "error", "-fflags", "+genpts+discardcorrupt",
        "-err_detect", "+ignore_err", "-i", &dot(job.src), "-map", "0:v:0?", "-map", "0:a:0?",
        "-vf", job.vf, "-af", job.af, "-vsync", "cfr", "-r", &job.fps.to_string(),
        "-c:v", enc_name, "-preset", "p4", "-rc", "vbr", "-cq", "22",
        "-c:a", &o.aac, "-ar", &o.audio_sr.to_string(), "-ac", &o.audio_ch.to_string(),
        "-avoid_negative_ts", "make_zero",
    ]);
    cmd.push(dot(job.dst));
    cmd
}

/// Salvage's final fallback: plain libx264 ultrafast, no filters.
pub fn build_salvage_safe_cmd(o: &FfOpts, src: &str, dst: &str) -> Vec<String> {
    let mut cmd = vec![o.ffmpeg.clone()];
    ext(&mut cmd, &[
        "-y", "-threads", "0", "-i", &dot(src), "-c:v", "libx264", "-preset", "ultrafast",
        "-crf", "23", "-c:a", "aac", "-ar", &o.audio_sr.to_string(), "-ac", &o.audio_ch.to_string(),
    ]);
    cmd.push(dot(dst));
    cmd
}

/// PTS repair CPU fallback: libx264 ultrafast with the repair filters.
pub fn build_repair_safe_cmd(o: &FfOpts, job: &ReencodeJob) -> Vec<String> {
    let mut cmd = vec![o.ffmpeg.clone()];
    ext(&mut cmd, &[
        "-y", "-hide_banner", "-loglevel", "error", "-fflags", "+genpts+discardcorrupt",
        "-err_detect", "+ignore_err", "-threads", "0", "-i", &dot(job.src),
        "-map", "0:v:0?", "-map", "0:a:0?", "-vf", job.vf, "-af", job.af,
        "-vsync", "cfr", "-r", &job.fps.to_string(),
        "-c:v", "libx264", "-preset", "ultrafast", "-crf", "23",
        "-c:a", "aac", "-ar", &o.audio_sr.to_string(), "-ac", &o.audio_ch.to_string(),
        "-avoid_negative_ts", "make_zero",
    ]);
    cmd.push(dot(job.dst));
    cmd
}

/// PTS repair last resort: no filters at all.
pub fn build_repair_bare_cmd(o: &FfOpts, src: &str, dst: &str) -> Vec<String> {
    let mut cmd = vec![o.ffmpeg.clone()];
    ext(&mut cmd, &[
        "-y", "-hide_banner", "-fflags", "+genpts+discardcorrupt", "-err_detect", "+ignore_err",
        "-threads", "0", "-i", &dot(src), "-c:v", "libx264", "-preset", "ultrafast", "-crf", "23",
        "-c:a", "aac", "-ar", &o.audio_sr.to_string(), "-ac", &o.audio_ch.to_string(),
    ]);
    cmd.push(dot(dst));
    cmd
}

/// Concat-demuxer stream copy into `out_name`.
pub fn build_concat_copy_cmd(o: &FfOpts, list_name: &str, out_name: &str) -> Vec<String> {
    let mut cmd = vec![o.ffmpeg.clone()];
    ext(&mut cmd, &[
        "-y", "-hide_banner", "-loglevel", "error", "-f", "concat", "-safe", "0",
        "-i", &dot(list_name), "-c", "copy", "-map", "0", "-copyinkf",
    ]);
    ext(&mut cmd, &TS_RESET);
    ext(&mut cmd, &MUX_TAIL);
    cmd.push(dot(out_name));
    cmd
}

/// Normalise a part to AAC stereo (video copied). When the part has no audio
/// a silent track of `silent_dur` seconds is synthesised.
pub fn build_normalize_cmd(o: &FfOpts, src: &str, dst: &str, has_audio: bool, silent_dur: f64) -> Vec<String> {
    let mut cmd = vec![o.ffmpeg.clone()];
    ext(&mut cmd, &["-y", "-hide_banner", "-loglevel", "error", "-i", &dot(src)]);
    if has_audio {
        ext(&mut cmd, &[
            "-map", "0:v:0", "-map", "0:a:0", "-dn", "-sn", "-c:v", "copy", "-c:a", &o.aac,
            "-ar", &o.audio_sr.to_string(), "-ac", &o.audio_ch.to_string(),
        ]);
    } else {
        ext(&mut cmd, &[
            "-f", "lavfi", "-t", &f6(silent_dur), "-i",
            &format!("anullsrc=r={}:cl=stereo", o.audio_sr),
            "-map", "0:v:0", "-map", "1:a:0", "-dn", "-sn", "-c:v", "copy", "-c:a", &o.aac,
        ]);
    }
    ext(&mut cmd, &TS_RESET);
    ext(&mut cmd, &MUX_TAIL);
    cmd.push(dot(dst));
    cmd
}

/// Target geometry for a concat re-encode: max width/height (forced even),
/// highest frame rate. `sigs` holds `(width, height, fps)` per part.
pub fn choose_target_geometry(sigs: &[(i32, i32, f64)], default_fps: i32) -> (i32, i32, i32) {
    let mut max_w = 0;
    let mut max_h = 0;
    let mut best_fps = 0.0f64;
    for &(w, h, fps) in sigs {
        max_w = max_w.max(w);
        max_h = max_h.max(h);
        if fps > 0.0 {
            best_fps = best_fps.max(fps);
        }
    }
    let target_fps = if best_fps > 0.0 {
        (best_fps.round() as i32).max(1)
    } else {
        default_fps
    };
    if max_w <= 0 {
        max_w = 640;
    }
    if max_h <= 0 {
        max_h = 360;
    }
    if max_w % 2 != 0 {
        max_w -= 1;
    }
    if max_h % 2 != 0 {
        max_h -= 1;
    }
    (max_w, max_h, target_fps)
}

/// `-filter_complex` graph that scales/pads every input to `w`x`h` and
/// concatenates video + audio.
pub fn concat_filter_complex(n: usize, w: i32, h: i32, fps: i32) -> String {
    let mut filt = String::new();
    for i in 0..n {
        filt.push_str(&format!(
            "[{i}:v:0]setpts=PTS-STARTPTS,fps={fps},scale=w=min(iw\\,{w}):h=min(ih\\,{h}):force_original_aspect_ratio=decrease:flags=bicubic,setsar=1,pad={w}:{h}:(ow-iw)/2:(oh-ih)/2:color=black,format=yuv420p[v{i}];"
        ));
        filt.push_str(&format!(
            "[{i}:a:0]asetpts=PTS-STARTPTS,aresample=async=1:first_pts=0[a{i}];"
        ));
    }
    for i in 0..n {
        filt.push_str(&format!("[v{i}]"));
    }
    for i in 0..n {
        filt.push_str(&format!("[a{i}]"));
    }
    filt.push_str(&format!("concat=n={n}:v=1:a=1[v][a]"));
    filt
}

pub fn build_concat_reencode_cmd(
    o: &FfOpts,
    parts: &[String],
    filt: &str,
    enc: &EncoderArgs,
    fps: i32,
    cuda_decode: bool,
    out_name: &str,
) -> Vec<String> {
    let mut cmd = vec![o.ffmpeg.clone(), "-y".into()];
    for p in parts {
        if cuda_decode {
            ext(&mut cmd, &["-hwaccel", "cuda"]);
        }
        ext(&mut cmd, &["-i", &dot(p)]);
    }
    ext(&mut cmd, &["-filter_complex", filt, "-map", "[v]", "-map", "[a]"]);
    cmd.extend(enc.args.iter().cloned());
    ext(&mut cmd, &[
        "-vsync", "cfr", "-r", &fps.to_string(), "-pix_fmt", "yuv420p", "-c:a", &o.aac,
        "-b:a", "160k",
    ]);
    ext(&mut cmd, &TS_RESET);
    ext(&mut cmd, &MUX_TAIL);
    cmd.push(dot(out_name));
    cmd
}

/// Single non-TS, non-MKV file: stream copy straight to `0.mkv`.
pub fn build_finalize_cmd(o: &FfOpts, src: &str) -> Vec<String> {
    let mut cmd = vec![o.ffmpeg.clone()];
    ext(&mut cmd, &["-y", "-i", &dot(src), "-map", "0", "-c", "copy", "-copyinkf"]);
    ext(&mut cmd, &TS_RESET);
    ext(&mut cmd, &MUX_TAIL);
    cmd.push("./0.mkv".into());
    cmd
}

/// Insert `-progress pipe:2 -nostats` right after the program name.
pub fn with_progress(cmd: &[String]) -> Vec<String> {
    let mut full = Vec::with_capacity(cmd.len() + 3);
    if let Some(first) = cmd.first() {
        full.push(first.clone());
    }
    full.extend(sv(&["-progress", "pipe:2", "-nostats"]));
    full.extend(cmd.iter().skip(1).cloned());
    full
}

/// Concat list body. Entries are absolute paths with forward slashes and
/// single quotes escaped the way the FFmpeg concat demuxer expects. `0.mkv`
/// is never listed twice: it only appears first when `include_zero`.
pub fn concat_list_text(folder: &str, part_names: &[String], include_zero: bool) -> String {
    let entry = |name: &str| {
        let mut abs = folder.replace('\\', "/");
        if !abs.ends_with('/') {
            abs.push('/');
        }
        abs.push_str(name);
        format!("file '{}'\n", abs.replace('\'', "'\\''"))
    };
    let mut out = String::new();
    if include_zero {
        out.push_str(&entry("0.mkv"));
    }
    for name in part_names {
        if name == "0.mkv" {
            continue;
        }
        out.push_str(&entry(name));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn opts() -> FfOpts {
        FfOpts { ffmpeg: "ffmpeg".into(), audio_sr: 48000, audio_ch: 2, aac: "aac".into() }
    }

    fn have(names: &[&str]) -> BTreeMap<String, bool> {
        names.iter().map(|n| (n.to_string(), true)).collect()
    }

    #[test]
    fn encoders_parsed_from_ffmpeg_listing() {
        let out = "Encoders:\n V..... = Video\n ------\n V....D libx264              libx264 H.264\n V....D h264_nvenc           NVIDIA NVENC H.264 encoder\n A....D aac                  AAC\n A....D aac_mf               AAC via MediaFoundation\n V....D libx264rgb           RGB\n";
        let m = parse_encoders(out);
        assert!(m["libx264"]);
        assert!(m["h264_nvenc"]);
        assert!(m["aac_mf"]);
        assert!(!m["libx265"]);
        assert!(!m["hevc_qsv"]);
        assert_eq!(m.len(), 12);
    }

    #[test]
    fn ladder_cpu_mode_is_software_only() {
        let h = have(&["h264_nvenc", "hevc_nvenc", "libx264", "libx265"]);
        let l = encoder_argsets_fast(&h, false);
        let labels: Vec<&str> = l.iter().map(|e| e.label.as_str()).collect();
        assert_eq!(labels, vec!["libx264_vfast_crf20", "libx265_fast_crf22"]);
        assert!(l.iter().all(|e| e.is_software() && !e.is_nvenc()));
    }

    #[test]
    fn ladder_cuda_mode_orders_gpu_first() {
        let h = have(&["h264_nvenc", "hevc_nvenc", "h264_amf", "libx264"]);
        let l = encoder_argsets_fast(&h, true);
        let labels: Vec<&str> = l.iter().map(|e| e.label.as_str()).collect();
        assert_eq!(
            labels,
            vec!["hevc_nvenc_p5_cq19", "h264_nvenc_p5_cq19", "h264_amf_speed", "libx264_vfast_crf20"]
        );
        assert!(l[0].is_nvenc() && !l[0].is_software());
        assert_eq!(l[0].args, sv(&["-c:v", "hevc_nvenc", "-preset", "p5", "-rc", "vbr", "-cq", "19", "-bf", "0"]));
        assert!(encoder_argsets_fast(&BTreeMap::new(), true).is_empty());
    }

    #[test]
    fn pass_commands_match_original() {
        let a = build_pass_cmd(&opts(), PassMode::ADefault, "in.ts", "out.mkv");
        assert_eq!(
            a.join(" "),
            "ffmpeg -y -hide_banner -loglevel error -err_detect +ignore_err -analyzeduration 2147483647 -probesize 2147483647 -fflags +genpts+igndts+discardcorrupt -use_wallclock_as_timestamps 1 -copytb 0 -i in.ts -map 0:v:0? -map 0:a? -dn -sn -c copy -copyinkf -avoid_negative_ts make_zero -reset_timestamps 1 -muxpreload 0 -muxdelay 0 -max_interleave_delta 0 out.mkv"
        );
        let b = build_pass_cmd(&opts(), PassMode::BNoWallclock, "in.ts", "out.mkv");
        assert!(!b.contains(&"-use_wallclock_as_timestamps".to_string()));
        assert!(b.contains(&"-reset_timestamps".to_string()));
        let c = build_pass_cmd(&opts(), PassMode::CCopyTs, "in.ts", "out.mkv");
        assert!(c.contains(&"-copyts".to_string()) && c.contains(&"-start_at_zero".to_string()));
        assert!(!c.contains(&"-avoid_negative_ts".to_string()));
        assert_eq!(c.last().unwrap(), "out.mkv");
        assert_eq!(PassMode::ALL.map(|m| m.label()), ["A_default", "B_nowallclock", "C_copyts"]);
    }

    #[test]
    fn streamcopy_command() {
        let c = build_streamcopy_cmd(&opts(), "a b.ts", "a b.remux.mkv");
        assert_eq!(
            c,
            sv(&[
                "ffmpeg", "-y", "-hide_banner", "-loglevel", "error", "-fflags",
                "+genpts+discardcorrupt", "-analyzeduration", "2147483647", "-probesize",
                "2147483647", "-err_detect", "+ignore_err", "-i", "./a b.ts", "-map", "0", "-c",
                "copy", "-copyinkf", "-avoid_negative_ts", "make_zero", "-reset_timestamps", "1",
                "-muxpreload", "0", "-muxdelay", "0", "-max_interleave_delta", "0",
                "./a b.remux.mkv",
            ])
        );
    }

    #[test]
    fn filters_and_fps() {
        let (vf, af) = reencode_filters(FilterKind::Salvage, 30, "yuv420p");
        assert_eq!(vf, "setpts=PTS-STARTPTS,format=yuv420p");
        assert_eq!(af, "asetpts=PTS-STARTPTS,aresample=async=1:min_comp=0.001:first_pts=0");
        let (vf, af) = reencode_filters(FilterKind::Repair, 60, "yuvj420p");
        assert_eq!(vf, "setpts=N/60/TB,scale=in_range=full:out_range=tv,format=yuv420p");
        assert_eq!(af, "asetpts=N/SR/TB");
        assert_eq!(pick_fps(29.97, 30), 30);
        assert_eq!(pick_fps(59.94, 30), 60);
        assert_eq!(pick_fps(0.0, 25), 25);
        assert_eq!(pick_fps(-4.0, 25), 25);
    }

    #[test]
    fn ladder_command_with_and_without_audio() {
        let enc = EncoderArgs { args: sv(&["-c:v", "h264_nvenc"]), label: "h264_nvenc_p5_cq19".into() };
        let job = ReencodeJob { src: "x.ts", dst: "x.mkv", vf: "VF", af: "AF", fps: 30, has_audio: true, silent_dur: 0.1 };
        let c = build_ladder_cmd(&opts(), &job, &enc, true);
        assert_eq!(
            c.join(" "),
            "ffmpeg -y -hide_banner -loglevel error -fflags +genpts+discardcorrupt -err_detect +ignore_err -hwaccel cuda -i ./x.ts -map 0:v:0? -map 0:a:0? -vf VF -af AF -vsync cfr -r 30 -c:v h264_nvenc -c:a aac -ar 48000 -ac 2 -avoid_negative_ts make_zero -reset_timestamps 1 ./x.mkv"
        );
        let job2 = ReencodeJob { has_audio: false, silent_dur: 12.5, ..job };
        let c2 = build_ladder_cmd(&opts(), &job2, &enc, false);
        let s = c2.join(" ");
        assert!(!s.contains("-hwaccel"));
        assert!(s.contains("-f lavfi -t 12.500000 -i anullsrc=r=48000:cl=stereo -map 0:v:0? -map 1:a:0"));
    }

    #[test]
    fn fallback_commands() {
        let job = ReencodeJob { src: "x.ts", dst: "x.mkv", vf: "VF", af: "AF", fps: 25, has_audio: true, silent_dur: 0.1 };
        let bare = build_nvenc_bare_cmd(&opts(), &job, "h264_nvenc").join(" ");
        assert!(bare.contains("-c:v h264_nvenc -preset p4 -rc vbr -cq 22"));
        assert!(bare.ends_with("-avoid_negative_ts make_zero ./x.mkv"));
        assert_eq!(
            build_salvage_safe_cmd(&opts(), "x.ts", "x.mkv").join(" "),
            "ffmpeg -y -threads 0 -i ./x.ts -c:v libx264 -preset ultrafast -crf 23 -c:a aac -ar 48000 -ac 2 ./x.mkv"
        );
        let safe = build_repair_safe_cmd(&opts(), &job).join(" ");
        assert!(safe.contains("-threads 0 -i ./x.ts -map 0:v:0? -map 0:a:0? -vf VF -af AF -vsync cfr -r 25 -c:v libx264 -preset ultrafast -crf 23"));
        assert_eq!(
            build_repair_bare_cmd(&opts(), "x.ts", "x.mkv").join(" "),
            "ffmpeg -y -hide_banner -fflags +genpts+discardcorrupt -err_detect +ignore_err -threads 0 -i ./x.ts -c:v libx264 -preset ultrafast -crf 23 -c:a aac -ar 48000 -ac 2 ./x.mkv"
        );
    }

    #[test]
    fn concat_and_normalize_commands() {
        assert_eq!(
            build_concat_copy_cmd(&opts(), "concat_list.txt", "0~merge.mkv").join(" "),
            "ffmpeg -y -hide_banner -loglevel error -f concat -safe 0 -i ./concat_list.txt -c copy -map 0 -copyinkf -avoid_negative_ts make_zero -reset_timestamps 1 -muxpreload 0 -muxdelay 0 -max_interleave_delta 0 ./0~merge.mkv"
        );
        let mut o = opts();
        o.aac = "aac_mf".into();
        let n = build_normalize_cmd(&o, "1.mkv", "1.norm.mkv", true, 0.0).join(" ");
        assert!(n.contains("-map 0:v:0 -map 0:a:0 -dn -sn -c:v copy -c:a aac_mf -ar 48000 -ac 2"));
        let n2 = build_normalize_cmd(&o, "1.mkv", "1.norm.mkv", false, 3.0).join(" ");
        assert!(n2.contains("-f lavfi -t 3.000000 -i anullsrc=r=48000:cl=stereo -map 0:v:0 -map 1:a:0"));
        assert!(!n2.contains("-ar 48000"));
        assert_eq!(
            build_finalize_cmd(&opts(), "only.mp4").join(" "),
            "ffmpeg -y -i ./only.mp4 -map 0 -c copy -copyinkf -avoid_negative_ts make_zero -reset_timestamps 1 -muxpreload 0 -muxdelay 0 -max_interleave_delta 0 ./0.mkv"
        );
    }

    #[test]
    fn geometry_selection() {
        assert_eq!(choose_target_geometry(&[(1280, 720, 30.0), (1921, 1081, 59.94)], 30), (1920, 1080, 60));
        assert_eq!(choose_target_geometry(&[(0, 0, 0.0)], 24), (640, 360, 24));
        assert_eq!(choose_target_geometry(&[], 30), (640, 360, 30));
        assert_eq!(choose_target_geometry(&[(640, 480, 0.2)], 30), (640, 480, 1));
    }

    #[test]
    fn filter_complex_graph() {
        let f = concat_filter_complex(2, 1280, 720, 30);
        assert!(f.starts_with("[0:v:0]setpts=PTS-STARTPTS,fps=30,scale=w=min(iw\\,1280):h=min(ih\\,720):force_original_aspect_ratio=decrease:flags=bicubic,setsar=1,pad=1280:720:(ow-iw)/2:(oh-ih)/2:color=black,format=yuv420p[v0];"));
        assert!(f.contains("[1:a:0]asetpts=PTS-STARTPTS,aresample=async=1:first_pts=0[a1];"));
        assert!(f.ends_with("[v0][v1][a0][a1]concat=n=2:v=1:a=1[v][a]"));

        let enc = EncoderArgs { args: sv(&["-c:v", "libx264"]), label: "libx264_vfast_crf20".into() };
        let parts = vec!["a.norm.mkv".to_string(), "b.norm.mkv".to_string()];
        let c = build_concat_reencode_cmd(&opts(), &parts, &f, &enc, 30, true, "0~merge.mkv").join(" ");
        assert!(c.starts_with("ffmpeg -y -hwaccel cuda -i ./a.norm.mkv -hwaccel cuda -i ./b.norm.mkv -filter_complex "));
        assert!(c.ends_with("-map [v] -map [a] -c:v libx264 -vsync cfr -r 30 -pix_fmt yuv420p -c:a aac -b:a 160k -avoid_negative_ts make_zero -reset_timestamps 1 -muxpreload 0 -muxdelay 0 -max_interleave_delta 0 ./0~merge.mkv"));
    }

    #[test]
    fn progress_flags_inserted_after_program() {
        let c = with_progress(&sv(&["ffmpeg", "-y", "-i", "x"]));
        assert_eq!(c, sv(&["ffmpeg", "-progress", "pipe:2", "-nostats", "-y", "-i", "x"]));
    }

    #[test]
    fn concat_list_escaping() {
        let parts = vec!["0.mkv".to_string(), "it's.remux.mkv".to_string(), "2.mkv".to_string()];
        let t = concat_list_text(r"D:\rec\model [SC]", &parts, true);
        assert_eq!(
            t,
            "file 'D:/rec/model [SC]/0.mkv'\nfile 'D:/rec/model [SC]/it'\\''s.remux.mkv'\nfile 'D:/rec/model [SC]/2.mkv'\n"
        );
        let t2 = concat_list_text("D:/rec/", &parts, false);
        assert_eq!(t2, "file 'D:/rec/it'\\''s.remux.mkv'\nfile 'D:/rec/2.mkv'\n");
    }
}
