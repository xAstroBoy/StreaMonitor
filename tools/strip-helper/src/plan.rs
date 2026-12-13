//! Small planning decisions shared by the pipeline: which copy strategy runs
//! in which order, the frame rate a re-encode targets, and the canvas a
//! concat re-encode scales every part onto.

/// The three stream-copy remux strategies tried in order. They map onto
/// [`crate::remux::TsMode`]: A rebases with 2 s gap closing, B rebases per
/// file, C keeps the source timestamps shifted to zero.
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

/// Round the probed frame rate; fall back to the configured default.
pub fn pick_fps(probed: f64, default_fps: i32) -> i32 {
    let fps = (probed.round() as i32).max(0);
    if fps == 0 {
        default_fps
    } else {
        fps
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pass_order_and_labels() {
        assert_eq!(PassMode::ALL.map(|m| m.label()), ["A_default", "B_nowallclock", "C_copyts"]);
    }

    #[test]
    fn fps_rounding() {
        assert_eq!(pick_fps(29.97, 30), 30);
        assert_eq!(pick_fps(59.94, 30), 60);
        assert_eq!(pick_fps(0.0, 25), 25);
        assert_eq!(pick_fps(-4.0, 25), 25);
    }

    #[test]
    fn geometry_selection() {
        assert_eq!(choose_target_geometry(&[(1280, 720, 30.0), (1921, 1081, 59.94)], 30), (1920, 1080, 60));
        assert_eq!(choose_target_geometry(&[(0, 0, 0.0)], 24), (640, 360, 24));
        assert_eq!(choose_target_geometry(&[], 30), (640, 360, 30));
        assert_eq!(choose_target_geometry(&[(640, 480, 0.2)], 30), (640, 480, 1));
    }
}
