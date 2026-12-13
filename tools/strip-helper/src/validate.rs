//! Pure validation / decision logic for the pipeline (port of the validator
//! half of `pipeline.cpp`). Nothing here touches the filesystem.

use crate::config::*;

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct DurationInfo {
    pub best: f64,
    pub probed: f64,
    pub pkt: f64,
    pub frames: f64,
}

/// Should the expensive last-packet scan run? Only for non-MKV files whose
/// container duration is missing or far below the reference total.
pub fn need_packet_scan(is_mkv: bool, probed: f64, ref_total: f64) -> bool {
    !is_mkv && (probed <= 0.0 || (ref_total > 0.0 && probed < ref_total * 0.20))
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct ValidationMetrics {
    pub src_size: i64,
    pub out_size: i64,
    pub src_dur: f64,
    pub out_dur: f64,
    pub src_probe: f64,
    pub src_pkt: f64,
    pub src_frames: f64,
    pub out_probe: f64,
    pub out_pkt: f64,
    pub out_frames: f64,
    pub min_size: i64,
    pub min_dur: f64,
    pub size_ok: bool,
    pub dur_ok: bool,
    pub tail_delta: f64,
    pub tail_allowed: f64,
    pub accept_reason: String,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct ValidationResult {
    pub ok: bool,
    pub msg: String,
    pub met: ValidationMetrics,
}

fn join_reasons(parts: &[&str]) -> String {
    parts.iter().filter(|s| !s.is_empty()).copied().collect::<Vec<_>>().join(" | ")
}

/// Did a remux squash the timeline? True when both durations are known and
/// the output runs for less than half of the source. Used to reject the
/// wall-clock copy pass, whose result the absolute tail tolerance (minutes)
/// would otherwise accept for any clip shorter than the tolerance — the C++
/// tool kept such files with all packets stamped within a few milliseconds.
pub fn timeline_collapsed(src_dur: f64, out_dur: f64) -> bool {
    src_dur > 0.0 && out_dur > 0.0 && out_dur < src_dur * 0.5
}

/// Compare a remuxed output against its source.
pub fn eval_against_source(
    src_size: i64,
    out_size: i64,
    src: DurationInfo,
    out: DurationInfo,
    is_ts: bool,
    ignore_size: bool,
) -> ValidationResult {
    let min_size_ratio = if is_ts { MIN_SIZE_RATIO_TS2MUX } else { MIN_SIZE_RATIO_GENERIC };
    let min_dur_ratio = if is_ts { MIN_DUR_RATIO_TS2MUX } else { MIN_DUR_RATIO_GENERIC };
    let tail_allowed = if is_ts { TAIL_TOL_SEC_TS2MUX } else { TAIL_TOL_SEC_GENERIC };

    let min_size = (src_size as f64 * min_size_ratio) as i64;
    let min_dur = src.best * min_dur_ratio;

    let size_ok = ignore_size || out_size >= min_size;
    let mut dur_ok = src.best <= 0.0 || out.best <= 0.0 || out.best >= min_dur;

    let tail_delta = if src.best > 0.0 && out.best > 0.0 { src.best - out.best } else { 0.0 };
    let dur_tol_ok = size_ok && src.best > 0.0 && out.best > 0.0 && tail_delta <= tail_allowed;
    let dur_ok_before_relax = dur_ok;

    // TS probe bogus relaxation: the source container duration is nonsense.
    let mut dur_relaxed = false;
    if is_ts && src.pkt <= 0.0 && out.best >= 600.0 && src.probed >= out.best * 1.20 {
        dur_ok = true;
        dur_relaxed = true;
    }

    let ok = size_ok && (dur_ok || dur_tol_ok);
    let mut r = ValidationResult {
        ok,
        msg: String::new(),
        met: ValidationMetrics {
            src_size,
            out_size,
            src_dur: src.best,
            out_dur: out.best,
            src_probe: src.probed,
            src_pkt: src.pkt,
            src_frames: src.frames,
            out_probe: out.probed,
            out_pkt: out.pkt,
            out_frames: out.frames,
            min_size,
            min_dur,
            size_ok,
            dur_ok,
            tail_delta,
            tail_allowed,
            accept_reason: String::new(),
        },
    };
    if ok {
        let tol = if !dur_ok_before_relax && !dur_relaxed && dur_tol_ok {
            format!("tail-tolerance (d={} <= {})", human_secs(tail_delta), human_secs(tail_allowed))
        } else {
            String::new()
        };
        r.met.accept_reason = join_reasons(&[
            if ignore_size { "size ignored" } else { "" },
            &tol,
            if dur_relaxed { "ts_probe_bogus" } else { "" },
        ]);
    } else {
        r.msg = format!(
            "Validation failed: out={}B/{}s vs src={}B/{}s",
            out_size, out.best, src_size, src.best
        );
    }
    r
}

/// Validate the merged output against the expected totals.
pub fn eval_merge(
    out_size: i64,
    d: DurationInfo,
    target_bytes: i64,
    total_dur: f64,
    is_ts: bool,
    ignore_size: bool,
) -> ValidationResult {
    let min_size_ratio = if is_ts { MIN_SIZE_RATIO_TS2MUX } else { MIN_SIZE_RATIO_GENERIC };
    let min_dur_ratio = if is_ts { MIN_DUR_RATIO_TS2MUX } else { MIN_DUR_RATIO_GENERIC };
    let min_size = (target_bytes as f64 * min_size_ratio) as i64;
    let min_dur = total_dur * min_dur_ratio;
    let tail_delta = if total_dur > 0.0 && d.best > 0.0 { total_dur - d.best } else { 0.0 };

    let size_ok = ignore_size || out_size >= min_size;
    let mut dur_ok = total_dur <= 0.0 || d.best <= 0.0 || d.best >= min_dur;
    let dur_tol_ok = size_ok && total_dur > 0.0 && d.best > 0.0 && tail_delta <= TAIL_TOL_SEC_MERGE;
    let dur_ok_before_relax = dur_ok;

    let mut dur_relaxed = false;
    if is_ts && d.pkt <= 0.0 && d.best >= 600.0 && d.probed >= d.best * 1.20 {
        dur_ok = true;
        dur_relaxed = true;
    }

    let ok = size_ok && (dur_ok || dur_tol_ok);
    let mut r = ValidationResult {
        ok,
        msg: String::new(),
        met: ValidationMetrics {
            src_size: target_bytes,
            out_size,
            src_dur: total_dur,
            out_dur: d.best,
            out_probe: d.probed,
            out_pkt: d.pkt,
            out_frames: d.frames,
            min_size,
            min_dur,
            size_ok,
            dur_ok,
            tail_delta,
            tail_allowed: TAIL_TOL_SEC_MERGE,
            ..Default::default()
        },
    };
    if ok {
        r.met.accept_reason = join_reasons(&[
            if ignore_size { "size ignored" } else { "" },
            if !dur_ok_before_relax && !dur_relaxed && dur_tol_ok { "tail-tolerance" } else { "" },
            if dur_relaxed { "ts_probe_bogus" } else { "" },
        ]);
    } else {
        r.msg = format!(
            "merge-validate FAIL: out={}B/{}s need>={}B/>={}s (target={}B/{}s)",
            out_size, d.best, min_size, min_dur, target_bytes, total_dur
        );
    }
    r
}

/// Tail loss beyond the tolerance means a stream copy lost too much.
pub fn should_salvage(met: &ValidationMetrics, is_ts: bool) -> bool {
    let tail_allowed = if is_ts { TAIL_TOL_SEC_TS2MUX } else { TAIL_TOL_SEC_GENERIC };
    met.tail_delta > tail_allowed
}

/// After all copy passes failed: is a salvage re-encode warranted?
pub fn need_salvage(src_dur: f64, out_dur: f64, met: &ValidationMetrics, is_ts: bool) -> bool {
    (src_dur > 0.0
        && (src_dur - out_dur) >= SALVAGE_MIN_DELTA_SEC
        && out_dur < src_dur * SALVAGE_TRIG_RATIO)
        || should_salvage(met, is_ts)
}

/// What to do with a `.ts` whose conversion failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailedTsAction {
    /// Not an MPEG-TS at all (e.g. TypeScript): never touch it.
    SkipNonVideo,
    /// Small enough to be junk: delete.
    Delete,
    Keep,
}

pub fn failed_ts_action(is_mpeg_ts: bool, size: i64, max_bytes: i64) -> FailedTsAction {
    if !is_mpeg_ts {
        FailedTsAction::SkipNonVideo
    } else if size > 0 && size < max_bytes {
        FailedTsAction::Delete
    } else {
        FailedTsAction::Keep
    }
}

/// Fast acceptance of the merged file: non-empty and at least 80% of the
/// expected byte total.
pub fn quick_merge_valid(out_size: i64, target_bytes: i64) -> bool {
    out_size > 0 && (target_bytes <= 0 || out_size as f64 >= target_bytes as f64 * 0.80)
}

/// Progress / ETA for the concat stage, combining time- and byte-based
/// estimates. Returns `(pct, eta_secs)`; pct is capped at 99.9 until commit.
pub fn concat_progress(
    sec: f64,
    written: i64,
    total_dur: f64,
    target_bytes: i64,
    elapsed: f64,
) -> (f32, f32) {
    let pct_time = if total_dur > 0.0 && sec > 0.0 { (sec / total_dur * 100.0) as f32 } else { 0.0 };
    let pct_bytes = if target_bytes > 0 && written > 0 {
        (written as f64 / target_bytes as f64 * 100.0) as f32
    } else {
        0.0
    };
    let pct = pct_time.max(pct_bytes).clamp(0.0, 99.9);
    let mut eta = 0.0f32;
    if pct_time > 1.0 && sec > 0.0 {
        let speed = if elapsed > 0.0 { sec / elapsed } else { 0.0 };
        if speed > 0.0 {
            eta = ((total_dur - sec) / speed) as f32;
        }
    } else if pct_bytes > 1.0 && written > 0 {
        let bps = if elapsed > 0.0 { written as f64 / elapsed } else { 0.0 };
        if bps > 0.0 {
            eta = ((target_bytes - written) as f64 / bps) as f32;
        }
    }
    (pct, eta)
}

/// Byte-based percentage used by the copy stages.
pub fn bytes_pct(written: i64, target: i64, src_size: i64) -> (f32, i64) {
    let tgt = if target > 0 {
        target
    } else if src_size > 0 {
        src_size
    } else {
        1
    };
    (100.0 * (written as f32 / tgt as f32).min(1.0), tgt)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(best: f64) -> DurationInfo {
        DurationInfo { best, probed: best, pkt: 0.0, frames: 0.0 }
    }

    #[test]
    fn collapsed_timeline_detected() {
        // 4 s clip remuxed with wall-clock stamps: passes the tail tolerance...
        let r = eval_against_source(1000, 1000, d(4.0), d(0.07), false, false);
        assert!(r.ok && !r.met.dur_ok);
        // ...but is recognised as collapsed
        assert!(timeline_collapsed(4.0, 0.07));
        assert!(!timeline_collapsed(4.0, 3.9));
        assert!(!timeline_collapsed(4.0, 2.0));
        // unknown durations never count as collapsed
        assert!(!timeline_collapsed(0.0, 1.0));
        assert!(!timeline_collapsed(4.0, 0.0));
    }

    #[test]
    fn packet_scan_gate() {
        assert!(need_packet_scan(false, 0.0, -1.0));
        assert!(!need_packet_scan(true, 0.0, -1.0));
        assert!(need_packet_scan(false, 10.0, 100.0));
        assert!(!need_packet_scan(false, 30.0, 100.0));
        assert!(!need_packet_scan(false, 30.0, -1.0));
    }

    #[test]
    fn source_validation_basic() {
        let r = eval_against_source(1000, 950, d(100.0), d(99.0), false, false);
        assert!(r.ok);
        assert_eq!(r.met.min_size, 900);
        assert!(r.met.size_ok && r.met.dur_ok);
        assert_eq!(r.met.accept_reason, "");

        // too small
        let r = eval_against_source(1000, 800, d(100.0), d(99.0), false, false);
        assert!(!r.ok);
        assert!(r.msg.starts_with("Validation failed: out=800B/99s vs src=1000B/100s"));

        // TS threshold is looser, and size can be ignored
        assert!(eval_against_source(1000, 860, d(100.0), d(99.0), true, false).ok);
        let r = eval_against_source(1000, 10, d(100.0), d(99.0), true, true);
        assert!(r.ok);
        assert_eq!(r.met.accept_reason, "size ignored");
    }

    #[test]
    fn source_validation_tail_tolerance() {
        // 4000s source, 3500s output: below 90% but within 600s TS tail tolerance
        let r = eval_against_source(1000, 1000, d(4000.0), d(3500.0), true, false);
        assert!(r.ok);
        assert!(!r.met.dur_ok);
        assert_eq!(r.met.accept_reason, "tail-tolerance (d=00:08:20 <= 00:10:00)");
        // generic tolerance is 300s → fails
        let r = eval_against_source(1000, 1000, d(4000.0), d(3500.0), false, false);
        assert!(!r.ok);
        assert!(should_salvage(&r.met, false));
        assert!(!should_salvage(&r.met, true));
    }

    #[test]
    fn source_validation_unknown_durations_pass() {
        assert!(eval_against_source(1000, 1000, d(0.0), d(50.0), false, false).ok);
        assert!(eval_against_source(1000, 1000, d(50.0), d(0.0), false, false).ok);
    }

    #[test]
    fn ts_probe_bogus_relaxation() {
        // source claims 10h, output is 1h, no packet duration → source probe is bogus
        let src = DurationInfo { best: 36000.0, probed: 36000.0, pkt: 0.0, frames: 0.0 };
        let r = eval_against_source(1000, 1000, src, d(3600.0), true, true);
        assert!(r.ok);
        assert!(r.met.dur_ok);
        assert_eq!(r.met.accept_reason, "size ignored | ts_probe_bogus");
        // not relaxed for non-TS
        assert!(!eval_against_source(1000, 1000, src, d(3600.0), false, true).ok);
        // not relaxed for short outputs
        assert!(!eval_against_source(1000, 1000, src, d(500.0), true, true).ok);
    }

    #[test]
    fn merge_validation() {
        let r = eval_merge(950, d(1000.0), 1000, 1000.0, false, false);
        assert!(r.ok);
        let r = eval_merge(100, d(1000.0), 1000, 1000.0, true, false);
        assert!(!r.ok);
        assert!(r.msg.starts_with("merge-validate FAIL: out=100B/1000s need>=850B/>=900s (target=1000B/1000s)"));
        let r = eval_merge(100, d(1000.0), 1000, 1000.0, true, true);
        assert!(r.ok);
        assert_eq!(r.met.accept_reason, "size ignored");
        // duration short by 500s of 6000 → below 90%? 5500/6000=0.916 ok
        assert!(eval_merge(1000, d(5500.0), 1000, 6000.0, true, false).met.dur_ok);
        // 7000 total, 6500 out → 0.928 ok; 10000 total, 8500 out → fail dur, tail 1500 > 600
        let r = eval_merge(1000, d(8500.0), 1000, 10000.0, true, false);
        assert!(!r.ok);
        // 5000 total, 4450 → 0.89 fails ratio but tail 550 <= 600 passes
        let r = eval_merge(1000, d(4450.0), 1000, 5000.0, true, false);
        assert!(r.ok);
        assert_eq!(r.met.accept_reason, "tail-tolerance");
    }

    #[test]
    fn salvage_decision() {
        let met = ValidationMetrics::default();
        assert!(need_salvage(1000.0, 900.0, &met, true));
        assert!(!need_salvage(1000.0, 990.0, &met, true)); // within ratio
        assert!(!need_salvage(100.0, 50.0, &met, true)); // delta < 60s
        assert!(!need_salvage(0.0, 0.0, &met, true));
        let met = ValidationMetrics { tail_delta: 700.0, ..Default::default() };
        assert!(need_salvage(0.0, 0.0, &met, true));
        let met = ValidationMetrics { tail_delta: 400.0, ..Default::default() };
        assert!(!need_salvage(0.0, 0.0, &met, true));
        assert!(need_salvage(0.0, 0.0, &met, false));
    }

    #[test]
    fn failed_ts_policy() {
        let max = 100 * 1024 * 1024;
        assert_eq!(failed_ts_action(false, 10, max), FailedTsAction::SkipNonVideo);
        assert_eq!(failed_ts_action(true, 10, max), FailedTsAction::Delete);
        assert_eq!(failed_ts_action(true, 0, max), FailedTsAction::Keep);
        assert_eq!(failed_ts_action(true, max, max), FailedTsAction::Keep);
        assert_eq!(failed_ts_action(true, 10, 0), FailedTsAction::Keep); // disabled
    }

    #[test]
    fn quick_merge_check() {
        assert!(quick_merge_valid(800, 1000));
        assert!(!quick_merge_valid(799, 1000));
        assert!(!quick_merge_valid(0, 0));
        assert!(quick_merge_valid(1, 0));
    }

    #[test]
    fn progress_math() {
        let (pct, eta) = concat_progress(50.0, 0, 100.0, 0, 10.0);
        assert_eq!(pct, 50.0);
        assert!((eta - 10.0).abs() < 1e-3); // 5x realtime, 50s left
        let (pct, eta) = concat_progress(0.0, 500, 0.0, 1000, 5.0);
        assert_eq!(pct, 50.0);
        assert!((eta - 5.0).abs() < 1e-3);
        let (pct, _) = concat_progress(200.0, 0, 100.0, 0, 1.0);
        assert_eq!(pct, 99.9);
        assert_eq!(concat_progress(0.0, 0, 0.0, 0, 0.0), (0.0, 0.0));

        assert_eq!(bytes_pct(50, 100, 0), (50.0, 100));
        assert_eq!(bytes_pct(500, 0, 250), (100.0, 250));
        assert_eq!(bytes_pct(0, 0, 0), (0.0, 1));
    }
}
