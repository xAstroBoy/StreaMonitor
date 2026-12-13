//! The remux / repair / merge pipeline. Faithful port of `pipeline.cpp`
//! (itself a port of the Python `striphelper/pipeline.py`). Every step runs
//! in-process: stream copies through [`crate::remux`], re-encodes through
//! [`crate::transcode`] with the encoder ladder of [`crate::enc`].

use crate::enc::{self, EncoderSpec};
use crate::config::*;
use crate::media::{head, Ctx, GuiCb, MetricCb, NoteCb, PResult, PipeError};
use crate::plan::{self, PassMode};
use crate::remux::{self, TrackSel, TsMode};
use crate::symlink;
use crate::transcode::{self, Job, Timing};
use crate::validate::*;
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

/// Max hardware-encoder failures before jumping straight to CPU fallbacks.
const MAX_HW_FAILURES: u32 = 2;
const MERGE_TMP: &str = "0~merge.mkv";

/// Per-batch settings (mutable globals in the original `config.h`).
#[derive(Debug, Clone, PartialEq)]
pub struct PipeCfg {
    pub default_fps: i32,
    pub audio_sr: i32,
    pub audio_ch: i32,
    pub delete_ts_after_remux: bool,
    pub failed_ts_delete_max_bytes: i64,
    pub to_process: PathBuf,
    /// Parsed StreaMonitor `config.json` (VR / Desktop / Aliases).
    pub sm_config: serde_json::Value,
    pub make_links: bool,
    pub fix_pts: bool,
}

impl PipeCfg {
    pub fn from_settings(s: &Settings, paths: &Paths, sm_config: serde_json::Value) -> Self {
        PipeCfg {
            default_fps: s.target_fps,
            audio_sr: s.audio_sample_rate,
            audio_ch: s.audio_channels,
            delete_ts_after_remux: s.delete_ts,
            failed_ts_delete_max_bytes: s.failed_ts_max_mb as i64 * 1024 * 1024,
            to_process: paths.to_process.clone(),
            sm_config,
            make_links: s.symlinks,
            fix_pts: s.repair_pts,
        }
    }
}

/// Callbacks a pipeline run reports through.
#[derive(Clone, Copy)]
pub struct Cbs<'a> {
    pub note: NoteCb<'a>,
    pub gui: Option<GuiCb<'a>>,
    pub metric: Option<MetricCb<'a>>,
}

/// Everything a pipeline run needs.
pub struct Pipe<'a> {
    pub ctx: &'a Ctx,
    pub cfg: &'a PipeCfg,
    /// Encoder mode: true = GPU ladder (NVENC, then QSV / AMF / other
    /// hardware MFTs), false = CPU encoders only. Live-toggleable.
    pub cuda: &'a AtomicBool,
    /// Once-per-batch "To Process" wipe latch.
    pub purged: &'a AtomicBool,
}

fn rm(p: &Path) {
    let _ = fs::remove_file(p);
}

fn bflag(b: bool) -> &'static str {
    if b {
        "1"
    } else {
        "0"
    }
}

/// Replace the final extension of a file name (`a.ts` → `a.remux.mkv`).
pub fn with_ext(name: &str, new_ext: &str) -> String {
    let stem = Path::new(name).file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    format!("{stem}{new_ext}")
}

/// Output name for a `.tmp.ts` / `.tmp.mp4` capture: `x.tmp.ts` → `x.mkv`.
pub fn tmp_clean_name(name: &str) -> String {
    let stem = Path::new(name).file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let stem = match stem.strip_suffix(".tmp") {
        Some(s) if !s.is_empty() => s.to_string(),
        _ => stem,
    };
    format!("{stem}.mkv")
}

/// Must this non-TS part be re-wrapped into Matroska before a concat copy?
/// True for a non-MKV part (in practice `.mp4`) when the concat list would
/// mix containers: an existing `0.mkv`, or any part with another extension
/// (`.ts` parts become `.remux.mkv`). A folder of only `.mp4` parts is left
/// alone. (The C++ tool concatenated mixed sets as-is and silently kept only
/// the first part.)
pub fn needs_mkv_rewrap(name: &str, merged_exists: bool, all_parts: &[String]) -> bool {
    let ext = ext_lower(Path::new(name));
    if ext == ".mkv" || ext == ".ts" {
        return false;
    }
    merged_exists || all_parts.iter().any(|p| ext_lower(Path::new(p)) != ext)
}

/// Is this `.mkv` a recorder part that Phase 1b should inspect?
pub fn is_checkable_mkv_part(name: &str) -> bool {
    let lower_ext = ext_lower(Path::new(name));
    lower_ext == ".mkv"
        && name != "0.mkv"
        && !name.ends_with(".norm.mkv")
        && !name.ends_with(".remux.mkv")
        && !name.ends_with(".fixing.mkv")
        && !name.starts_with("0~")
}

/// Does a file name make its folder a work folder?
pub fn is_work_media_name(name: &str) -> bool {
    name.ends_with(".tmp.ts")
        || name.ends_with(".tmp.mp4")
        || name == "0.mkv"
        || is_media_ext(&ext_lower(Path::new(name)))
}

fn regular_files(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Ok(rd) = fs::read_dir(dir) {
        for e in rd.flatten() {
            if e.file_type().map(|t| t.is_file()).unwrap_or(false) || e.path().is_file() {
                out.push(e.path());
            }
        }
    }
    out
}

fn dir_has_media(d: &Path) -> bool {
    regular_files(d).iter().any(|p| is_work_media_name(&file_name(p)))
}

/// Every folder under `root` (root included, first) that holds media to process.
pub fn find_work_folders(root: &Path) -> Vec<PathBuf> {
    let mut folders = Vec::new();
    if dir_has_media(root) {
        folders.push(root.to_path_buf());
    }
    let mut stack = vec![root.to_path_buf()];
    let mut found = Vec::new();
    while let Some(dir) = stack.pop() {
        let Ok(rd) = fs::read_dir(&dir) else { continue };
        let mut subs: Vec<PathBuf> = rd
            .flatten()
            .filter(|e| e.file_type().map(|t| t.is_dir()).unwrap_or(false))
            .map(|e| e.path())
            .collect();
        subs.sort_by(|a, b| nat_cmp(&file_name(a), &file_name(b)));
        for s in subs.iter().rev() {
            stack.push(s.clone());
        }
        if dir != root && dir_has_media(&dir) {
            found.push(dir);
        }
    }
    folders.extend(found);
    let mut seen = HashSet::new();
    folders.retain(|f| seen.insert(f.clone()));
    folders
}

/// Remove leftovers of an interrupted run.
pub fn purge_temp(folder: &Path) {
    for j in [
        "concat_list.txt", "concat_list_norm.txt", ".concat_native_abs.txt", "0~merge.mp4",
        MERGE_TMP, ".stage.mkv", ".merge2.mkv",
    ] {
        rm(&folder.join(j));
    }
    for p in regular_files(folder) {
        let name = file_name(&p);
        if name.ends_with(".norm.mkv") || name.ends_with(".fixing.mkv") {
            rm(&p);
        }
    }
}

/// Does the file start like Matroska / WebM or ISO-BMFF (MP4)?
fn has_container_header(p: &Path) -> bool {
    use std::io::Read;
    let mut h = [0u8; 12];
    let Ok(mut f) = fs::File::open(p) else { return false };
    if f.read_exact(&mut h).is_err() {
        return false;
    }
    h[..4] == [0x1A, 0x45, 0xDF, 0xA3] || &h[4..8] == b"ftyp" || &h[4..8] == b"moov" || &h[4..8] == b"mdat"
}

/// Inputs of a join, in order: an existing `0.mkv` first, then the parts.
pub fn concat_inputs(folder: &Path, parts: &[String], include_zero: bool) -> Vec<PathBuf> {
    let mut v = Vec::new();
    if include_zero {
        v.push(folder.join("0.mkv"));
    }
    v.extend(parts.iter().map(|p| folder.join(p)));
    v
}

/// Audio bit rate of the concat re-encode (`-b:a 160k`).
const CONCAT_AUDIO_BITRATE: u32 = 160_000;

/// Outcome of the stream-copy → multi-pass → salvage chain for one `.ts`.
#[derive(Debug, PartialEq)]
enum CopyOutcome {
    Done,
    /// All copy passes failed validation and salvage was not warranted.
    NotSalvageable,
}

impl<'a> Pipe<'a> {
    fn is_cuda_mode(&self) -> bool {
        self.cuda.load(Ordering::Relaxed)
    }

    fn encoders(&self) -> Vec<EncoderSpec> {
        enc::ladder(self.ctx.caps(), self.is_cuda_mode())
    }

    /// NVDEC zero-copy decode is worth a first pass for NVENC rungs.
    fn has_gpu_decode(&self) -> bool {
        self.is_cuda_mode() && self.ctx.caps().nvenc.as_ref().is_some_and(|n| n.nvdec)
    }

    fn stop_check(&self) -> PResult<()> {
        self.ctx.check()
    }

    /// `catch (std::exception)` + "don't swallow stop".
    fn swallow<T>(&self, r: PResult<T>) -> PResult<Result<T, PipeError>> {
        match r {
            Ok(v) => Ok(Ok(v)),
            Err(PipeError::Stop) => Err(PipeError::Stop),
            Err(_) if self.ctx.stop_requested() => Err(PipeError::Stop),
            Err(e) => Ok(Err(e)),
        }
    }

    fn make_symlink(&self, folder: &Path) {
        symlink::make_symlink(folder, &self.cfg.sm_config, &self.cfg.to_process, self.purged);
    }

    // ── Duration / validation ──────────────────────────────────────────────

    pub fn best_duration_with_fallback(&self, name: &str, folder: &Path, ref_total: f64) -> DurationInfo {
        let p = Path::new(name);
        let probed = self.ctx.probe(p, folder).map(|i| i.best_duration()).unwrap_or(0.0);
        let is_mkv = ext_lower(p) == ".mkv";
        let pkt = if need_packet_scan(is_mkv, probed, ref_total) {
            self.ctx.last_packet_pts(p, folder)
        } else {
            0.0
        };
        // Frame counting is never done: it reads the entire file.
        DurationInfo { best: probed.max(pkt), probed, pkt, frames: 0.0 }
    }

    pub fn validate_against_source(
        &self,
        folder: &Path,
        src: &str,
        out: &str,
        is_ts: bool,
        ignore_size: bool,
    ) -> ValidationResult {
        let out_path = folder.join(out);
        if !out_path.exists() {
            return ValidationResult { ok: false, msg: "Output does not exist".into(), ..Default::default() };
        }
        let src_size = match fs::metadata(folder.join(src)) {
            Ok(m) => m.len() as i64,
            Err(e) => return ValidationResult { ok: false, msg: e.to_string(), ..Default::default() },
        };
        let out_size = file_size(&out_path);
        let src_d = self.best_duration_with_fallback(src, folder, -1.0);
        let out_d = self.best_duration_with_fallback(out, folder, if src_d.best > 0.0 { src_d.best } else { -1.0 });
        eval_against_source(src_size, out_size, src_d, out_d, is_ts, ignore_size)
    }

    pub fn validate_merge(
        &self,
        folder: &Path,
        out: &str,
        target_bytes: i64,
        total_dur: f64,
        is_ts: bool,
        ignore_size: bool,
    ) -> ValidationResult {
        let out_size = file_size(&folder.join(out));
        let d = self.best_duration_with_fallback(out, folder, total_dur);
        eval_merge(out_size, d, target_bytes, total_dur, is_ts, ignore_size)
    }

    // ── Stream-copy steps ──────────────────────────────────────────────────

    /// Stream copy `srcs` (joined) into `dst`, with byte progress.
    #[allow(clippy::too_many_arguments)]
    fn run_copy(
        &self,
        folder: &Path,
        srcs: &[PathBuf],
        dst: &str,
        mode: TsMode,
        sel: TrackSel,
        stage: &str,
        src_size: i64,
        cb: &Cbs,
    ) -> PResult<()> {
        let mut prog = |_t: f64, written: i64, target: i64| {
            if let Some(g) = cb.gui {
                let (pct, tgt) = bytes_pct(written, target, src_size);
                g(pct, 0.0, written, tgt);
            }
        };
        let r = remux::copy(srcs, &folder.join(dst), mode, sel, self.ctx.stop_flag(), &mut prog, folder, stage)?;
        if !r.warnings.is_empty() && r.warnings != "none" {
            (cb.note)(&format!("{stage}: {}", head(&r.warnings, 300)));
        }
        if r.epochs > 1 {
            (cb.note)(&format!("{stage}: {} timestamp discontinuities closed", r.epochs - 1));
        }
        Ok(())
    }

    pub fn ts_streamcopy_postprocess(&self, folder: &Path, src: &str, dst: &str, cb: &Cbs) -> PResult<()> {
        (cb.note)(&format!("ts-postprocess {src} -> {dst}"));
        let src_size = file_size(&folder.join(src));
        self.run_copy(folder, &[folder.join(src)], dst, TsMode::Files, TrackSel::All, &format!("ts streamcopy [{src}]"), src_size, cb)
    }

    pub fn mkv_streamcopy_postprocess(&self, folder: &Path, src: &str, dst: &str, cb: &Cbs) -> PResult<()> {
        (cb.note)("merge postprocess streamcopy");
        let src_size = file_size(&folder.join(src));
        self.run_copy(folder, &[folder.join(src)], dst, TsMode::Files, TrackSel::All, "merge postprocess", src_size, cb)
    }

    /// Try the three copy strategies, validating after each.
    pub fn run_passes_with_validate(
        &self,
        folder: &Path,
        src: &str,
        dst: &str,
        is_ts: bool,
        prefix: &str,
        cb: &Cbs,
    ) -> PResult<(bool, ValidationMetrics)> {
        let mut last_met = ValidationMetrics::default();
        let src_size = file_size(&folder.join(src));
        for (i, mode) in PassMode::ALL.iter().enumerate() {
            let n = i + 1;
            (cb.note)(&format!("{prefix} {src} pass{n} [{}]", mode.label()));
            let ts_mode = match mode {
                PassMode::ADefault => TsMode::Gaps2s,
                PassMode::BNoWallclock => TsMode::Files,
                PassMode::CCopyTs => TsMode::Raw,
            };
            match self.run_copy(folder, &[folder.join(src)], dst, ts_mode, TrackSel::FirstVideoAllAudio, &format!("{prefix} pass{n}"), src_size, cb) {
                Ok(()) => {}
                Err(e) if e.is_pipeline() => {} // pass failed, validation decides
                Err(e) => return Err(e),
            }
            let vr = self.validate_against_source(folder, src, dst, is_ts, is_ts);
            self.stop_check()?;
            last_met = vr.met.clone();
            if let Some(m) = cb.metric {
                m(
                    &format!("{prefix} pass{n} [{}]", mode.label()),
                    vr.met.src_size,
                    vr.met.out_size,
                    vr.met.src_dur,
                    vr.met.out_dur,
                    &format!("size_ok={} dur_ok={}", bflag(vr.met.size_ok), bflag(vr.met.dur_ok)),
                );
            }
            // Pass A stamps packets with the wall clock; on a short file the
            // generous tail tolerance would accept the collapsed timeline.
            if *mode == PassMode::ADefault && timeline_collapsed(vr.met.src_dur, vr.met.out_dur) {
                (cb.note)(&format!("{prefix} pass{n} rejected: timeline collapsed"));
                rm(&folder.join(dst));
                continue;
            }
            if !vr.ok && is_ts && vr.met.dur_ok && folder.join(dst).exists() {
                (cb.note)(&format!("{prefix} pass{n} OK [TS dur match]"));
                return Ok((true, vr.met));
            }
            if vr.ok {
                (cb.note)(&format!("{prefix} pass{n} OK"));
                return Ok((true, vr.met));
            }
            rm(&folder.join(dst));
        }
        Ok((false, last_met))
    }

    // ── Re-encode ladders ──────────────────────────────────────────────────

    fn time_prog<'c>(&self, cb: &'c Cbs, src_dur: f64, src_size: i64, min_dur: f64) -> impl FnMut(f64, i64, i64) + 'c {
        let gui = cb.gui;
        move |out_time: f64, written: i64, target: i64| {
            if let Some(g) = gui {
                let pct = if src_dur > min_dur {
                    100.0 * ((out_time / src_dur) as f32).min(1.0)
                } else {
                    0.0
                };
                g(pct, 0.0, written, if target > 0 { target } else { src_size });
            }
        }
    }

    /// One re-encode attempt with one rung.
    fn attempt(&self, folder: &Path, job: &Job, spec: &EncoderSpec, gpu_decode: bool, stage: &str, prog: &mut dyn FnMut(f64, i64, i64), note: NoteCb) -> PResult<()> {
        let mut j = job.clone();
        j.gpu_decode = gpu_decode;
        let r = transcode::run(&j, spec, self.ctx.caps(), self.ctx.stop_flag(), prog, folder, stage)?;
        note(&format!(
            "{stage}: {} frames ({} dup / {} drop) in {:.1}s, {:.0} fps [{}{}; audio {}]",
            r.frames_out,
            r.dups,
            r.drops,
            r.elapsed_s,
            r.fps(),
            r.decoder,
            if r.gpu_path { " -> gpu" } else { "" },
            r.audio_encoder
        ));
        Ok(())
    }

    fn reencode_job(&self, folder: &Path, src: &str, dst: &str, timing: Timing) -> (Job, u32) {
        let sig = self.ctx.probe_signature(Path::new(src), folder);
        let fps = plan::pick_fps(sig.v_fps, self.cfg.default_fps).max(1) as u32;
        let job = Job {
            inputs: vec![folder.join(src)],
            output: folder.join(dst),
            timing,
            fps,
            geometry: None,
            audio_bitrate: crate::audio::DEFAULT_BITRATE,
            gpu_decode: false,
        };
        (job, fps)
    }

    /// Re-encode a file whose stream copy lost too much (rebuilds PTS).
    pub fn salvage_reencode(
        &self,
        folder: &Path,
        src: &str,
        dst: &str,
        is_ts: bool,
        prefix: &str,
        cb: &Cbs,
    ) -> PResult<bool> {
        let note = cb.note;
        let (job, fps) = self.reencode_job(folder, src, dst, Timing::Follow);
        let src_dur = self.ctx.best_duration(Path::new(src), folder).max(0.0);
        let src_size = file_size(&folder.join(src));
        let mut prog = self.time_prog(cb, src_dur, src_size, 1.0);
        let dst_path = folder.join(dst);

        let mut errs: Vec<String> = Vec::new();
        let has_cuda = self.has_gpu_decode();
        let mut hw_fail = 0u32;

        for enc in self.encoders() {
            let is_sw = enc.is_software();
            if !is_sw && hw_fail >= MAX_HW_FAILURES {
                continue;
            }
            // NVENC: try NVDEC decode on the GPU first, then CPU decode + NVENC.
            let passes = if has_cuda && enc.is_nvenc() { 2 } else { 1 };
            for pass in 0..passes {
                let cuda_dec = pass == 0 && has_cuda && enc.is_nvenc();
                let tag = format!("{}{}", enc.label, if cuda_dec { " +CUDA" } else { "" });
                note(&format!("{prefix} reencode [{tag}] ~{fps}fps"));
                match self.attempt(folder, &job, &enc, cuda_dec, &format!("{prefix} [{}]", enc.label), &mut prog, note) {
                    Ok(()) => {
                        let vr = self.validate_against_source(folder, src, dst, is_ts, SALVAGE_IGNORE_SIZE);
                        self.stop_check()?;
                        if vr.ok {
                            note(&format!("{prefix} OK [{tag}]"));
                            return Ok(true);
                        }
                        rm(&dst_path);
                        errs.push(format!("[{}] validate: {}", enc.label, vr.msg));
                        break; // not a CUDA decode problem: next encoder
                    }
                    Err(e) if e.is_pipeline() => {
                        rm(&dst_path);
                        errs.push(format!("[{tag}] {}", head(e.detail(), 500)));
                        if !is_sw {
                            hw_fail += 1;
                        }
                        if cuda_dec && passes > 1 {
                            note(&format!("GPU decode failed — retrying {} with CPU decode", enc.label));
                        }
                    }
                    Err(e) => return Err(e),
                }
            }
        }

        // One bare NVENC attempt before CPU (unless hardware is exhausted).
        if let Some(bare) = enc::nvenc_bare(self.ctx.caps()).filter(|_| hw_fail < MAX_HW_FAILURES) {
            let enc_name = "h264_nvenc";
            note(&format!("{prefix} fallback [{enc_name} bare]"));
            match self.attempt(folder, &job, &bare, false, &format!("{prefix} [{enc_name} bare]"), &mut prog, note) {
                Ok(()) => {
                    let vr = self.validate_against_source(folder, src, dst, is_ts, SALVAGE_IGNORE_SIZE);
                    self.stop_check()?;
                    if vr.ok {
                        note(&format!("{prefix} OK [{enc_name} bare]"));
                        return Ok(true);
                    }
                    rm(&dst_path);
                    errs.push(format!("[{enc_name} bare] validate: {}", vr.msg));
                }
                Err(e) if e.is_pipeline() => {
                    rm(&dst_path);
                    errs.push(format!("[{enc_name} bare] {}", head(e.detail(), 300)));
                    note(&format!("{prefix} [{enc_name} bare] failed: {}", head(e.detail(), 200)));
                }
                Err(e) => return Err(e),
            }
        }

        // Final fallback: software H.264 at constant QP 23.
        let safe = enc::software_safe();
        note(&format!("{prefix} fallback [{}]", safe.label));
        match self.swallow(self.attempt(folder, &job, &safe, false, &format!("{prefix} [{}]", safe.label), &mut prog, note))? {
            Ok(()) => Ok(true),
            Err(_) => {
                let all: String = errs.iter().map(|s| format!("{s}\n")).collect();
                Err(PipeError::pipeline(folder, prefix, format!("All encoders failed:\n{all}")))
            }
        }
    }

    /// Re-encode with sequential frame timestamps (`setpts=N/fps/TB`): keeps
    /// every decoded frame, no freezes, no drops, no gaps.
    pub fn repair_timestamps(&self, folder: &Path, src: &str, dst: &str, cb: &Cbs) -> PResult<bool> {
        let note = cb.note;
        let (job, fps) = self.reencode_job(folder, src, dst, Timing::Sequential);
        let src_size = file_size(&folder.join(src));
        let probed = self.ctx.best_duration(Path::new(src), folder);
        let src_dur = probed.max(1.0);
        let mut prog = self.time_prog(cb, src_dur, src_size, 0.0);
        let dst_path = folder.join(dst);

        let cuda = self.has_gpu_decode();
        let mut errs: Vec<String> = Vec::new();
        let mut hw_fail = 0u32;

        for enc in self.encoders() {
            let is_sw = enc.is_software();
            if !is_sw && hw_fail >= MAX_HW_FAILURES {
                continue;
            }
            let passes = if cuda && enc.is_nvenc() { 2 } else { 1 };
            for pass in 0..passes {
                let cuda_dec = pass == 0 && cuda && enc.is_nvenc();
                let tag = format!("[{}{}]", enc.label, if cuda_dec { " +CUDA" } else { "" });
                note(&format!("repair PTS {tag} ~{fps}fps"));
                match self.attempt(folder, &job, &enc, cuda_dec, &format!("repair PTS [{}]", enc.label), &mut prog, note) {
                    Ok(()) => {
                        note(&format!("repair PTS OK {tag}"));
                        return Ok(true);
                    }
                    Err(e) if e.is_pipeline() => {
                        rm(&dst_path);
                        errs.push(format!("{tag} {}", head(e.detail(), 300)));
                        if !is_sw {
                            hw_fail += 1;
                        }
                        if cuda_dec && passes > 1 {
                            note(&format!("GPU decode failed — retrying {} with CPU decode", enc.label));
                        } else {
                            note(&format!("repair PTS {tag} failed: {}", head(e.detail(), 200)));
                        }
                    }
                    Err(e) => return Err(e),
                }
            }
        }

        // Fallbacks: bare NVENC, software with the repair timing, and last a
        // software encode that simply follows the source timestamps.
        type Step<'s> = (&'s str, EncoderSpec, Timing, &'s str);
        let mut steps: Vec<Step> = Vec::new();
        if let Some(bare) = enc::nvenc_bare(self.ctx.caps()).filter(|_| hw_fail < MAX_HW_FAILURES) {
            steps.push(("h264_nvenc bare", bare, Timing::Sequential, "repair PTS fallback [h264_nvenc bare]"));
        }
        steps.push(("openh264_safe", enc::software_safe(), Timing::Sequential, "repair PTS fallback [openh264_safe]"));
        steps.push(("bare", enc::software_safe(), Timing::Follow, "repair PTS last-resort [bare]"));

        for (label, spec, timing, intro) in steps {
            note(intro);
            let mut j = job.clone();
            j.timing = timing;
            match self.attempt(folder, &j, &spec, false, &format!("repair PTS [{label}]"), &mut prog, note) {
                Ok(()) => {
                    note(&if label == "bare" {
                        "repair PTS OK [bare fallback]".to_string()
                    } else {
                        format!("repair PTS OK [{label}]")
                    });
                    return Ok(true);
                }
                Err(e) if e.is_pipeline() => {
                    if label != "bare" && label != "openh264_safe" {
                        rm(&dst_path);
                    }
                    errs.push(format!("[{label}] {}", head(e.detail(), 300)));
                    if label == "bare" {
                        let all: String = errs.iter().map(|s| format!("  {s}\n")).collect();
                        note(&format!("repair PTS FAILED — all encoders failed:\n{all}"));
                    } else {
                        note(&format!("repair PTS [{label}] failed: {}", head(e.detail(), 200)));
                    }
                }
                Err(e) => return Err(e),
            }
        }
        Ok(false)
    }

    /// Smart `.ts` pre-processor. Returns true when the file had broken PTS
    /// and was re-encoded into `mkv_out`; false means "use the normal path".
    pub fn fix_ts_pts(&self, folder: &Path, ts_file: &str, mkv_out: &str, cb: &Cbs) -> PResult<bool> {
        let note = cb.note;
        let full = folder.join(ts_file);
        if !full.exists() || !is_mpeg_ts_video(&full) {
            return Ok(false);
        }
        let size = file_size(&full);
        if size < PTS_CHECK_MIN_BYTES {
            return Ok(false);
        }
        note(&format!("scanning PTS: {ts_file} ({})", human_bytes(size)));
        let max_jump = self.ctx.detect_max_pts_jump(&full, folder);
        self.stop_check()?;
        if max_jump <= PTS_JUMP_THRESHOLD_SEC {
            note(&format!("PTS clean (max gap {}) — normal path", human_secs(max_jump)));
            return Ok(false);
        }
        note(&format!("PTS BROKEN (max gap {}) in {ts_file} -> re-encode to {mkv_out}", human_secs(max_jump)));
        if self.repair_timestamps(folder, ts_file, mkv_out, cb)? {
            note(&format!("PTS repair OK: {mkv_out}"));
            return Ok(true);
        }
        note(&format!("PTS repair FAILED for {ts_file} — falling back to normal path"));
        rm(&folder.join(mkv_out));
        Ok(false)
    }

    /// Recorder `.mkv` part: remux when it has no duration (unfinished
    /// recording), re-encode when PTS jumps, otherwise leave untouched. A
    /// failed repair always keeps the original.
    fn fix_mkv_part(&self, folder: &Path, mkv: &str, cb: &Cbs) -> PResult<()> {
        let note = cb.note;
        let full = folder.join(mkv);
        let Ok(meta) = fs::metadata(&full) else { return Ok(()) };
        if (meta.len() as i64) < PTS_CHECK_MIN_BYTES {
            return Ok(());
        }
        let tmp_name = with_ext(mkv, ".fixing.mkv");
        let tmp = folder.join(&tmp_name);

        let adopt = |what: &str| -> bool {
            if file_size(&tmp) == 0 {
                rm(&tmp);
                return false;
            }
            if fs::rename(&tmp, &full).is_err() {
                rm(&tmp);
                note(&format!("{what} could not replace {mkv} — keeping original"));
                return false;
            }
            note(&format!("{what} OK: {mkv}"));
            true
        };

        let Some(info) = self.ctx.probe(&full, folder) else {
            self.stop_check()?;
            return Ok(()); // unreadable: Phase 2 decides what to do with it
        };
        if info.duration() <= 0.0 {
            note(&format!("no duration (unfinished recording): {mkv} -> remux, no re-encode"));
            match self.swallow(self.mkv_streamcopy_postprocess(folder, mkv, &tmp_name, cb))? {
                Ok(()) => {
                    adopt("duration repair");
                }
                Err(e) => {
                    rm(&tmp);
                    note(&format!("duration repair failed for {mkv}: {e}"));
                }
            }
        }

        let max_jump = self.ctx.detect_max_pts_jump(&full, folder);
        self.stop_check()?;
        if max_jump <= PTS_JUMP_THRESHOLD_SEC {
            note(&format!("PTS clean (max gap {}) — {mkv} untouched", human_secs(max_jump)));
            return Ok(());
        }
        note(&format!("PTS BROKEN (max gap {}) in {mkv} -> re-encode", human_secs(max_jump)));
        if self.repair_timestamps(folder, mkv, &tmp_name, cb)? {
            adopt("PTS repair");
        } else {
            rm(&tmp);
            note(&format!("PTS repair FAILED for {mkv} — keeping original"));
        }
        Ok(())
    }

    // ── Concat ─────────────────────────────────────────────────────────────

    /// Join `inputs` by stream copy into the merge temp file.
    pub fn concat_copy_mkv(&self, folder: &Path, inputs: &[PathBuf], prog: &mut dyn FnMut(f64, i64, i64), stage_label: &str) -> PResult<()> {
        remux::copy(inputs, &folder.join(MERGE_TMP), TsMode::Files, TrackSel::All, self.ctx.stop_flag(), prog, folder, stage_label).map(|_| ())
    }

    /// Re-mux every part with AAC stereo audio so a concat copy can succeed.
    pub fn normalize_parts(&self, parts: &[String], folder: &Path, note: NoteCb) -> PResult<Vec<String>> {
        let mut norm = Vec::new();
        for p in parts {
            let out = with_ext(p, ".norm.mkv");
            note(&format!("normalize {p} -> AAC stereo"));
            transcode::normalize(&folder.join(p), &folder.join(&out), crate::audio::DEFAULT_BITRATE, self.ctx.stop_flag(), folder, &format!("normalize {p}"))?;
            norm.push(out);
        }
        Ok(norm)
    }

    /// Last resort: scale/pad everything to a common geometry and re-encode.
    /// `include_zero`: an existing `0.mkv` goes first (the original left it
    /// out, losing its content on commit).
    pub fn concat_reencode_filter(
        &self,
        parts: &[String],
        folder: &Path,
        include_zero: bool,
        note: NoteCb,
        prog: &mut dyn FnMut(f64, i64, i64),
    ) -> PResult<bool> {
        let inputs = concat_inputs(folder, parts, include_zero);
        let sigs: Vec<(i32, i32, f64)> = inputs
            .iter()
            .map(|p| {
                let s = self.ctx.probe_signature(p, folder);
                (s.v_w, s.v_h, s.v_fps)
            })
            .collect();
        let (w, h, fps) = plan::choose_target_geometry(&sigs, self.cfg.default_fps);
        let job = Job {
            inputs,
            output: folder.join(MERGE_TMP),
            timing: Timing::Follow,
            fps: fps.max(1) as u32,
            geometry: Some((w as u32, h as u32)),
            audio_bitrate: CONCAT_AUDIO_BITRATE,
            gpu_decode: false,
        };
        let has_cuda = self.has_gpu_decode();

        for enc in self.encoders() {
            let passes = if has_cuda && enc.is_nvenc() { 2 } else { 1 };
            for pass in 0..passes {
                let cuda_dec = pass == 0 && has_cuda && enc.is_nvenc();
                note(&format!(
                    "concat reencode [{}{}] {w}x{h}",
                    enc.label,
                    if cuda_dec { " +CUDA" } else { "" }
                ));
                match self.attempt(folder, &job, &enc, cuda_dec, &format!("concat reencode [{}]", enc.label), &mut *prog, note) {
                    Ok(()) => return Ok(true),
                    Err(e) if e.is_pipeline() => {
                        note(&format!("concat reencode [{}] failed: {}", enc.label, head(e.detail(), 200)));
                        if cuda_dec && passes > 1 {
                            note(&format!("GPU decode failed — retrying {} with CPU decode", enc.label));
                        }
                    }
                    Err(e) => return Err(e),
                }
            }
        }
        Err(PipeError::pipeline(folder, "concat-reencode", "All encoders failed"))
    }

    // ── `.ts` copy chain shared by convert / single / multi paths ──────────

    fn ts_copy_chain(
        &self,
        folder: &Path,
        src: &str,
        dst: &str,
        prefix: &str,
        short_note: &str,
        cb: &Cbs,
    ) -> PResult<CopyOutcome> {
        self.ts_streamcopy_postprocess(folder, src, dst, cb)?;
        let vr = self.validate_against_source(folder, src, dst, true, true);
        self.stop_check()?;
        if vr.ok {
            return Ok(CopyOutcome::Done);
        }
        let (ok2, met2) = self.run_passes_with_validate(folder, src, dst, true, prefix, cb)?;
        if ok2 {
            return Ok(CopyOutcome::Done);
        }
        self.salvage_or_give_up(folder, src, dst, true, &met2, prefix, short_note, cb)
    }

    #[allow(clippy::too_many_arguments)]
    fn salvage_or_give_up(
        &self,
        folder: &Path,
        src: &str,
        dst: &str,
        is_ts: bool,
        met: &ValidationMetrics,
        prefix: &str,
        short_note: &str,
        cb: &Cbs,
    ) -> PResult<CopyOutcome> {
        let dst_path = folder.join(dst);
        let src_dur = if met.src_dur > 0.0 { met.src_dur } else { self.ctx.best_duration(Path::new(src), folder) };
        let out_dur = if met.out_dur > 0.0 {
            met.out_dur
        } else if dst_path.exists() {
            self.ctx.best_duration(Path::new(dst), folder)
        } else {
            0.0
        };
        self.stop_check()?;
        if need_salvage(src_dur, out_dur, met, is_ts) {
            (cb.note)(short_note);
            rm(&dst_path);
            self.salvage_reencode(folder, src, dst, is_ts, &format!("{prefix}-salvage"), cb)?;
            Ok(CopyOutcome::Done)
        } else {
            Ok(CopyOutcome::NotSalvageable)
        }
    }

    /// Apply the "failed .ts" policy to a source that could not be converted.
    fn dispose_failed_ts(&self, t: &Path, note: NoteCb, mention_keep: bool) {
        let name = file_name(t);
        let size = file_size(t);
        let max = self.cfg.failed_ts_delete_max_bytes;
        match failed_ts_action(is_mpeg_ts_video(t), size, max) {
            FailedTsAction::SkipNonVideo => note(&format!("SKIP non-video .ts (not MPEG-TS): {name}")),
            FailedTsAction::Delete => {
                rm(t);
                note(&format!("deleted failed .ts ({} < {}): {name}", human_bytes(size), human_bytes(max)));
            }
            FailedTsAction::Keep => {
                if mention_keep {
                    note(&format!("keeping failed .ts ({} >= {}): {name}", human_bytes(size), human_bytes(max)));
                }
            }
        }
    }

    /// Phase 1 for a single `.tmp.ts` / `.tmp.mp4` capture.
    fn convert_tmp(&self, folder: &Path, t: &Path, cb: &Cbs) -> PResult<()> {
        let note = cb.note;
        let name = file_name(t);
        let clean = tmp_clean_name(&name);
        let clean_path = folder.join(&clean);
        let is_ts = name.ends_with(".ts");

        if is_ts && self.cfg.fix_pts {
            if self.fix_ts_pts(folder, &name, &clean, cb)? {
                rm(t);
                return Ok(());
            }
            match self.swallow(self.ts_copy_chain(folder, &name, &clean, "convert", "convert short -> salvage", cb))? {
                Ok(CopyOutcome::Done) => rm(t),
                Ok(CopyOutcome::NotSalvageable) => {
                    note(&format!("convert FAILED [{name}]"));
                    rm(&clean_path);
                    self.dispose_failed_ts(t, note, true);
                }
                Err(e) => {
                    note(&format!("convert ERROR: {e}"));
                    rm(&clean_path);
                    self.dispose_failed_ts(t, note, false);
                }
            }
            return Ok(());
        }

        let (ok, met) = self.run_passes_with_validate(folder, &name, &clean, false, "convert", cb)?;
        if !ok {
            match self.salvage_or_give_up(folder, &name, &clean, false, &met, "convert", "convert short -> salvage", cb)? {
                CopyOutcome::Done => {}
                CopyOutcome::NotSalvageable => {
                    return Err(PipeError::pipeline(folder, "convert-validate", "copy-remux failed and salvage not triggered"));
                }
            }
        }
        rm(t);
        Ok(())
    }

    // ── Main merge pipeline ────────────────────────────────────────────────

    /// Process one work folder end to end, leaving a single `0.mkv`.
    pub fn merge_folder(&self, folder: &Path, cb: &Cbs) -> PResult<()> {
        let note = cb.note;
        let gui = |pct: f32, eta: f32, w: i64, t: i64| {
            if let Some(g) = cb.gui {
                g(pct, eta, w, t);
            }
        };
        self.stop_check()?;
        purge_temp(folder);

        // Phase 1: convert .tmp.ts / .tmp.mp4 captures to .mkv
        for suffix in [".tmp.ts", ".tmp.mp4"] {
            let tmps: Vec<PathBuf> = regular_files(folder)
                .into_iter()
                .filter(|p| file_name(p).ends_with(suffix))
                .collect();
            for (idx, t) in tmps.iter().enumerate() {
                let tname = file_name(t);
                note(&format!("convert [{}/{}] {tname}", idx + 1, tmps.len()));
                if let Err(e) = self.swallow(self.convert_tmp(folder, t, cb))? {
                    note(&format!("conversion aborted: {e}"));
                    if tname.ends_with(".ts") {
                        self.dispose_failed_ts(t, note, false);
                    }
                    // Not fatal: the file drops out of the list, the rest continues.
                }
            }
        }

        // Phase 1b: recorder .mkv parts — repair only what is broken
        if self.cfg.fix_pts {
            let mut parts: Vec<String> = regular_files(folder)
                .iter()
                .map(|p| file_name(p))
                .filter(|n| is_checkable_mkv_part(n))
                .collect();
            parts.sort_by(|a, b| nat_cmp(a, b));
            for (idx, p) in parts.iter().enumerate() {
                note(&format!("check [{}/{}] {p}", idx + 1, parts.len()));
                self.fix_mkv_part(folder, p, cb)?;
            }
        }

        // Phase 2: collect media
        let merged = folder.join("0.mkv");
        rm(&folder.join("0.mp4"));

        let mut media: Vec<String> = regular_files(folder)
            .iter()
            .filter(|p| is_media_ext(&ext_lower(p)))
            .map(|p| file_name(p))
            .filter(|n| n != "0.mkv")
            .collect();
        media.sort_by(|a, b| nat_cmp(a, b));

        let mut good: Vec<String> = Vec::new();
        for f in &media {
            let path = folder.join(f);
            let ok = self.ctx.probe_ok(&path, folder);
            // A probe killed by Stop looks like an unreadable file: bail out
            // before anything is deleted on that basis.
            self.stop_check()?;
            if ok {
                good.push(f.clone());
                continue;
            }
            let ext = ext_lower(&path);
            let size = file_size(&path);
            if ext == ".ts" && !is_mpeg_ts_video(&path) {
                note(&format!("SKIP non-video .ts (not MPEG-TS): {f}"));
            } else if ext != ".ts" && size >= 1024 * 1024 && has_container_header(&path) {
                // A real container the native readers cannot open (unusual
                // codec or layout): never delete it on that basis.
                note(&format!("SKIP unreadable {f} ({}): kept untouched", human_bytes(size)));
            } else if ext == ".ts" && size > 0 && size < self.cfg.failed_ts_delete_max_bytes {
                note(&format!("delete unreadable .ts ({}): {f}", human_bytes(size)));
                rm(&path);
            } else {
                note(&format!("delete unreadable {f} ({})", human_bytes(size)));
                rm(&path);
            }
        }

        if !merged.exists() && good.is_empty() {
            note("nothing to do");
            gui(100.0, 0.0, 0, 0);
            return Ok(());
        }

        if merged.exists() && good.is_empty() {
            note("only symlink pass");
            if self.cfg.make_links {
                self.make_symlink(folder);
            }
            let sz = file_size(&merged);
            gui(100.0, 0.0, sz, sz);
            return Ok(());
        }

        // Single file shortcut
        if !merged.exists() && good.len() == 1 {
            let only = good[0].clone();
            let only_path = folder.join(&only);
            let ext = ext_lower(&only_path);
            if ext == ".ts" {
                let rem = with_ext(&only, ".remux.mkv");
                if self.cfg.fix_pts && self.fix_ts_pts(folder, &only, &rem, cb)? {
                    note("single .ts PTS-repaired -> finalizing");
                } else if self.ts_copy_chain(folder, &only, &rem, "remux", "single remux short -> salvage", cb)?
                    == CopyOutcome::NotSalvageable
                {
                    return Err(PipeError::pipeline(folder, "single-remux", "copy-remux failed and salvage not triggered"));
                }
                fs::rename(folder.join(&rem), &merged)?;
                if self.cfg.make_links {
                    self.make_symlink(folder);
                }
                if self.cfg.delete_ts_after_remux {
                    rm(&only_path);
                }
            } else {
                if ext == ".mkv" {
                    fs::rename(&only_path, &merged)?;
                } else {
                    let size = file_size(&only_path);
                    self.run_copy(folder, std::slice::from_ref(&only_path), "0.mkv", TsMode::Files, TrackSel::All, "finalize -> MKV", size, cb)?;
                    rm(&only_path);
                }
                if self.cfg.make_links {
                    self.make_symlink(folder);
                }
            }
            return Ok(());
        }

        // Phase 3: remux all TS parts
        let ts_total = good.iter().filter(|p| ext_lower(Path::new(p)) == ".ts").count();
        if ts_total > 0 {
            note(&format!(
                "remux {ts_total} TS part{} -> MKV ({} total files)",
                if ts_total > 1 { "s" } else { "" },
                good.len()
            ));
        } else {
            note(&format!("no TS parts to remux ({} files ready)", good.len()));
        }

        let mut parts: Vec<String> = Vec::new();
        // Sources replaced by a re-wrapped copy; deleted only after commit.
        let mut rewrapped_sources: Vec<String> = Vec::new();
        let merged_exists_before = merged.exists();
        let mut ts_count = 0;
        for p in &good {
            if ext_lower(Path::new(p)) != ".ts" {
                // The concat demuxer cannot stream-copy a mix of MP4 and
                // Matroska inputs (timestamps of the later files collapse),
                // so a non-MKV part in a mixed set is re-wrapped first.
                if needs_mkv_rewrap(p, merged_exists_before, &good) {
                    let wrapped = format!("{p}.norm.mkv");
                    note(&format!("re-wrap {p} -> MKV (mixed containers)"));
                    match self.run_copy(folder, &[folder.join(p)], &wrapped, TsMode::Files, TrackSel::All, &format!("re-wrap [{p}]"), file_size(&folder.join(p)), cb) {
                        Ok(()) if file_size(&folder.join(&wrapped)) > 0 => {
                            rewrapped_sources.push(p.clone());
                            parts.push(wrapped);
                            continue;
                        }
                        Ok(()) => rm(&folder.join(&wrapped)),
                        Err(e) if e.is_pipeline() => {
                            self.stop_check()?;
                            rm(&folder.join(&wrapped));
                        }
                        Err(e) => return Err(e),
                    }
                }
                parts.push(p.clone());
                continue;
            }
            ts_count += 1;
            let rem = with_ext(p, ".remux.mkv");
            note(&format!("remux TS [{ts_count}/{ts_total}] {p}"));
            let repaired = self.cfg.fix_pts && self.fix_ts_pts(folder, p, &rem, cb)?;
            if !repaired
                && self.ts_copy_chain(folder, p, &rem, "remux", "remux short -> salvage", cb)?
                    == CopyOutcome::NotSalvageable
            {
                return Err(PipeError::pipeline(folder, "remux-validate", "copy-remux failed and salvage not triggered"));
            }
            if self.cfg.delete_ts_after_remux {
                rm(&folder.join(p));
            }
            parts.push(rem);
        }

        // Phase 4: concat
        let merged_exists = merged.exists();
        note(&format!("concat {} parts -> MKV", parts.len()));

        let mut total_dur = if merged_exists { self.ctx.best_duration(&merged, folder) } else { 0.0 };
        let mut target_bytes = if merged_exists { file_size(&merged) } else { 0 };
        for p in &parts {
            total_dur += self.ctx.best_duration(Path::new(p), folder);
            target_bytes += file_size(&folder.join(p));
        }
        self.stop_check()?;
        if let Some(m) = cb.metric {
            m("total", target_bytes, 0, total_dur, 0.0, &format!("{} parts", parts.len()));
        }
        gui(0.0, 0.0, 0, target_bytes);

        let start = Instant::now();
        let mut last_written = 0i64;
        let mut prog = |sec: f64, bw: i64, tgt: i64| {
            if bw > 0 {
                last_written = bw;
            }
            let (pct, eta) = concat_progress(sec, last_written, total_dur, target_bytes, start.elapsed().as_secs_f64());
            gui(pct, eta, last_written, if tgt > 0 { tgt } else { target_bytes });
        };

        let mut used: Vec<String> = Vec::new();
        match self.concat_copy_mkv(folder, &concat_inputs(folder, &parts, merged_exists), &mut prog, "concat copy -> MKV") {
            Ok(()) => used.extend(parts.iter().cloned()),
            Err(e) if e.is_pipeline() => {
                self.stop_check()?;
                note(&format!("concat copy failed ({}) -> normalize", head(e.detail(), 200)));
                let norm = self.normalize_parts(&parts, folder, note)?;
                let zero = merged.exists();
                match self.concat_copy_mkv(folder, &concat_inputs(folder, &norm, zero), &mut prog, "concat copy (normalized) -> MKV") {
                    Ok(()) => {}
                    Err(e) if e.is_pipeline() => {
                        self.stop_check()?;
                        note(&format!("normalized concat copy failed ({}) -> re-encode", head(e.detail(), 200)));
                        self.concat_reencode_filter(&norm, folder, zero, note, &mut prog)?;
                    }
                    Err(e) => return Err(e),
                }
                used.extend(norm.iter().cloned());
                used.extend(parts.iter().cloned());
            }
            Err(e) => return Err(e),
        }

        // Phase 5: validate merged output (fast check first)
        let tmp = folder.join(MERGE_TMP);
        note("validating merged output...");
        let out_size = file_size(&tmp);
        let mut quick_valid = quick_merge_valid(out_size, target_bytes);

        if !quick_valid && tmp.exists() {
            quick_valid = self.validate_merge(folder, MERGE_TMP, target_bytes, total_dur, true, false).ok;
            self.stop_check()?;
        }
        if !quick_valid && tmp.exists() {
            // Last resort: accept any non-trivial file
            quick_valid = out_size > 1024 * 1024;
            if quick_valid {
                note("accepting merge output (size-based validation)");
            }
        }

        if !quick_valid {
            let tmp2_name = ".merge2.mkv";
            let tmp2 = folder.join(tmp2_name);
            let cleanup = || {
                for j in [MERGE_TMP, tmp2_name, "concat_list.txt", "concat_list_norm.txt"] {
                    rm(&folder.join(j));
                }
            };
            if let Err(e) = self.mkv_streamcopy_postprocess(folder, MERGE_TMP, tmp2_name, cb) {
                if e.is_pipeline() {
                    cleanup();
                }
                return Err(e);
            }
            let vr2 = self.validate_merge(folder, tmp2_name, target_bytes, total_dur, true, false);
            self.stop_check()?;
            if !vr2.ok {
                let vr3 = self.validate_merge(folder, tmp2_name, target_bytes, total_dur, true, true);
                self.stop_check()?;
                if !vr3.ok {
                    cleanup();
                    let msg = if vr3.msg.is_empty() { vr2.msg } else { vr3.msg };
                    return Err(PipeError::pipeline(folder, "merge-validate", msg));
                }
            }
            fs::rename(&tmp2, &tmp)?;
        }

        // Phase 6: commit
        note("commit merged MKV");
        rm(&merged);
        fs::rename(&tmp, &merged)?;

        for j in ["concat_list.txt", "concat_list_norm.txt", ".merge2.mkv"] {
            rm(&folder.join(j));
        }
        for p in regular_files(folder) {
            if file_name(&p).ends_with(".norm.mkv") {
                rm(&p);
            }
        }
        for f in used.iter().chain(rewrapped_sources.iter()) {
            let p = folder.join(f);
            if f != "0.mkv" && p.is_file() {
                rm(&p);
            }
        }

        // Phase 7: .ts parts were PTS-fixed before concat; segment boundaries
        // naturally carry PTS jumps, so the merged file is never re-encoded.
        if self.cfg.make_links {
            self.make_symlink(folder);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("sh_pipe_{tag}_{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn name_helpers() {
        assert_eq!(with_ext("a.ts", ".remux.mkv"), "a.remux.mkv");
        assert_eq!(with_ext("a.b.mkv", ".norm.mkv"), "a.b.norm.mkv");
        assert_eq!(with_ext("part 1.mkv", ".fixing.mkv"), "part 1.fixing.mkv");
        assert_eq!(tmp_clean_name("rec.tmp.ts"), "rec.mkv");
        assert_eq!(tmp_clean_name("rec.tmp.mp4"), "rec.mkv");
        assert_eq!(tmp_clean_name(".tmp.ts"), ".tmp.mkv");
        assert_eq!(tmp_clean_name("plain.ts"), "plain.mkv");
    }

    #[test]
    fn mixed_containers_are_rewrapped() {
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        // mp4 next to mkv / ts parts, or appended to an existing 0.mkv
        assert!(needs_mkv_rewrap("1.mp4", false, &s(&["1.mp4", "2.mkv", "10.ts"])));
        assert!(needs_mkv_rewrap("2.MP4", false, &s(&["1.mkv", "2.MP4"])));
        assert!(needs_mkv_rewrap("1.mp4", true, &s(&["1.mp4"])));
        // uniform mp4 set, and mkv / ts parts, are left alone
        assert!(!needs_mkv_rewrap("1.mp4", false, &s(&["1.mp4", "2.mp4"])));
        assert!(!needs_mkv_rewrap("2.mkv", true, &s(&["1.mp4", "2.mkv"])));
        assert!(!needs_mkv_rewrap("10.ts", true, &s(&["1.mp4", "10.ts"])));
    }

    #[test]
    fn mkv_part_filter() {
        assert!(is_checkable_mkv_part("2024-01-01.mkv"));
        assert!(is_checkable_mkv_part("A.MKV"));
        assert!(!is_checkable_mkv_part("0.mkv"));
        assert!(!is_checkable_mkv_part("a.norm.mkv"));
        assert!(!is_checkable_mkv_part("a.remux.mkv"));
        assert!(!is_checkable_mkv_part("a.fixing.mkv"));
        assert!(!is_checkable_mkv_part("0~merge.mkv"));
        assert!(!is_checkable_mkv_part("a.ts"));
    }

    #[test]
    fn work_media_names() {
        for n in ["a.tmp.ts", "a.tmp.mp4", "0.mkv", "x.TS", "x.mp4", "y.mkv"] {
            assert!(is_work_media_name(n), "{n}");
        }
        for n in ["a.jpg", "notes.txt", "x.thumb.jpg", "ts"] {
            assert!(!is_work_media_name(n), "{n}");
        }
    }

    #[test]
    fn work_folder_discovery() {
        let root = temp_dir("find");
        fs::write(root.join("root.ts"), b"x").unwrap();
        fs::create_dir_all(root.join("b").join("deep")).unwrap();
        fs::create_dir_all(root.join("a")).unwrap();
        fs::create_dir_all(root.join("empty")).unwrap();
        fs::write(root.join("a").join("1.mkv"), b"x").unwrap();
        fs::write(root.join("b").join("readme.txt"), b"x").unwrap();
        fs::write(root.join("b").join("deep").join("0.mkv"), b"x").unwrap();
        let found = find_work_folders(&root);
        assert_eq!(found, vec![root.clone(), root.join("a"), root.join("b").join("deep")]);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn temp_purge_keeps_real_media() {
        let d = temp_dir("purge");
        for n in ["concat_list.txt", "0~merge.mkv", ".merge2.mkv", "a.norm.mkv", "b.fixing.mkv", "keep.mkv", "0.mkv", "c.remux.mkv"] {
            fs::write(d.join(n), b"x").unwrap();
        }
        purge_temp(&d);
        let mut left: Vec<String> = regular_files(&d).iter().map(|p| file_name(p)).collect();
        left.sort();
        assert_eq!(left, vec!["0.mkv", "c.remux.mkv", "keep.mkv"]);
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn concat_inputs_order() {
        let d = Path::new("/x");
        let parts = vec!["1.mkv".to_string(), "2.remux.mkv".to_string()];
        let v = concat_inputs(d, &parts, true);
        assert_eq!(v, vec![d.join("0.mkv"), d.join("1.mkv"), d.join("2.remux.mkv")]);
        assert_eq!(concat_inputs(d, &parts, false).len(), 2);
    }

    #[test]
    fn container_header_sniffing() {
        let d = temp_dir("sniff");
        fs::write(d.join("a.mkv"), [0x1A, 0x45, 0xDF, 0xA3, 0, 0, 0, 0, 0, 0, 0, 0]).unwrap();
        fs::write(d.join("b.mp4"), b"\0\0\0\x18ftypisom\0\0").unwrap();
        fs::write(d.join("c.mkv"), b"garbage garbage").unwrap();
        assert!(has_container_header(&d.join("a.mkv")));
        assert!(has_container_header(&d.join("b.mp4")));
        assert!(!has_container_header(&d.join("c.mkv")));
        assert!(!has_container_header(&d.join("missing")));
        let _ = fs::remove_dir_all(&d);
    }

    fn pipe_parts() -> (Ctx, PipeCfg, AtomicBool, AtomicBool) {
        let paths = Paths::resolve(|_| None, Path::new("."));
        let cfg = PipeCfg::from_settings(&Settings::default(), &paths, serde_json::Value::Null);
        (Ctx::new(), cfg, AtomicBool::new(false), AtomicBool::new(false))
    }

    #[test]
    fn merge_folder_joins_parts_natively() {
        let d = temp_dir("merge");
        crate::testmedia::write_mkv(&d.join("1.mkv"), 1.0, 30, true);
        crate::testmedia::write_mkv(&d.join("2.mkv"), 1.5, 30, true);
        let (ctx, mut cfg, cuda, purged) = pipe_parts();
        cfg.fix_pts = false;
        let pipe = Pipe { ctx: &ctx, cfg: &cfg, cuda: &cuda, purged: &purged };
        let notes = std::sync::Mutex::new(Vec::<String>::new());
        let note = |m: &str| notes.lock().unwrap().push(m.to_string());
        let cb = Cbs { note: &note, gui: None, metric: None };
        pipe.merge_folder(&d, &cb).unwrap();
        let left: Vec<String> = regular_files(&d).iter().map(|p| file_name(p)).collect();
        assert_eq!(left, vec!["0.mkv"], "{:?}", notes.lock().unwrap());
        let p = crate::media::probe_file(&d.join("0.mkv")).unwrap();
        assert!((p.best_duration() - 2.5).abs() < 0.15, "{}", p.best_duration());
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn mismatched_parts_fall_back_to_normalize_and_reencode() {
        let d = temp_dir("merge2");
        crate::testmedia::write_mkv(&d.join("1.mkv"), 1.0, 30, true);
        crate::testmedia::write_mkv(&d.join("2.mkv"), 1.0, 30, false);
        let (ctx, mut cfg, cuda, purged) = pipe_parts();
        cfg.fix_pts = false;
        let pipe = Pipe { ctx: &ctx, cfg: &cfg, cuda: &cuda, purged: &purged };
        let notes = std::sync::Mutex::new(Vec::<String>::new());
        let note = |m: &str| notes.lock().unwrap().push(m.to_string());
        let cb = Cbs { note: &note, gui: None, metric: None };
        pipe.merge_folder(&d, &cb).unwrap();
        let p = crate::media::probe_file(&d.join("0.mkv")).unwrap();
        assert!(p.sig.has_v && p.sig.has_a);
        assert!((p.best_duration() - 2.0).abs() < 0.2, "{} {:?}", p.best_duration(), notes.lock().unwrap());
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn salvage_and_repair_reencode_natively() {
        let d = temp_dir("salvage");
        // 3 s at 30 fps with a 2 s hole in the video timestamps
        crate::testmedia::write_mkv_with(&d.join("a.mkv"), 3.0, 30, true, |i| if i < 45 { i as f64 / 30.0 } else { i as f64 / 30.0 + 2.0 });
        let (ctx, cfg, cuda, purged) = pipe_parts();
        let pipe = Pipe { ctx: &ctx, cfg: &cfg, cuda: &cuda, purged: &purged };
        let note = |_m: &str| {};
        let cb = Cbs { note: &note, gui: None, metric: None };
        assert!(pipe.salvage_reencode(&d, "a.mkv", "s.mkv", false, "t", &cb).unwrap());
        let s = crate::media::probe_file(&d.join("s.mkv")).unwrap();
        assert!((s.best_duration() - 5.0).abs() < 0.2, "salvage keeps the hole: {}", s.best_duration());
        assert!(pipe.repair_timestamps(&d, "a.mkv", "r.mkv", &cb).unwrap());
        let r = crate::media::probe_file(&d.join("r.mkv")).unwrap();
        assert!((r.best_duration() - 3.0).abs() < 0.2, "repair closes it: {}", r.best_duration());
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn settings_map_to_pipe_cfg() {
        let paths = Paths::resolve(|_| None, Path::new("."));
        let mut s = Settings::default();
        s.failed_ts_max_mb = 3;
        s.symlinks = true;
        s.repair_pts = false;
        let c = PipeCfg::from_settings(&s, &paths, serde_json::Value::Null);
        assert_eq!(c.failed_ts_delete_max_bytes, 3 * 1024 * 1024);
        assert!(c.make_links && !c.fix_pts && c.delete_ts_after_remux);
        assert_eq!((c.default_fps, c.audio_sr, c.audio_ch), (30, 48000, 2));
    }

    #[test]
    fn empty_folder_is_nothing_to_do() {
        let d = temp_dir("empty");
        let (ctx, cfg, cuda, purged) = pipe_parts();
        let pipe = Pipe { ctx: &ctx, cfg: &cfg, cuda: &cuda, purged: &purged };
        let notes = std::sync::Mutex::new(Vec::<String>::new());
        let note = |m: &str| notes.lock().unwrap().push(m.to_string());
        let cb = Cbs { note: &note, gui: None, metric: None };
        pipe.merge_folder(&d, &cb).unwrap();
        assert_eq!(notes.lock().unwrap().as_slice(), ["nothing to do"]);

        // Stop is honoured before any work starts.
        ctx.request_stop();
        assert_eq!(pipe.merge_folder(&d, &cb), Err(PipeError::Stop));
        let _ = fs::remove_dir_all(&d);
    }
}
