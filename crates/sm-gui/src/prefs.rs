//! UI preferences (`gui_prefs.json`, next to the configuration): view,
//! tile size, volume, sort, filters, column widths and window geometry.
//! A missing or unreadable file simply yields the defaults.

use crate::app::{SortKey, StatusFilter, ViewMode};
use serde::{Deserialize, Serialize};
use std::path::Path;

pub const FILE_NAME: &str = "gui_prefs.json";
/// Number of table columns whose width is remembered.
pub const TABLE_COLUMNS: usize = 13;

/// Window placement in egui points. `x`/`y` are the outer position.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct WindowGeom {
    pub x: Option<f32>,
    pub y: Option<f32>,
    pub w: f32,
    pub h: f32,
    pub maximized: bool,
    /// Physical pixels per point when it was saved (to test visibility).
    pub scale: f32,
}

impl Default for WindowGeom {
    fn default() -> Self {
        Self { x: None, y: None, w: 1480.0, h: 880.0, maximized: false, scale: 1.0 }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Prefs {
    pub view: ViewMode,
    pub tile_w: f32,
    pub volume: f32,
    pub muted: bool,
    pub sort: SortKey,
    pub sort_ascending: bool,
    pub filter: StatusFilter,
    pub site_filter: Option<String>,
    pub show_detail: bool,
    pub show_log: bool,
    pub log_levels: [bool; 5],
    /// Widths of the table columns, left to right (empty = defaults).
    pub col_widths: Vec<f32>,
    pub window: Option<WindowGeom>,
    pub light_theme: bool,
}

impl Default for Prefs {
    fn default() -> Self {
        Self {
            view: ViewMode::Table,
            tile_w: 260.0,
            volume: 0.8,
            muted: false,
            sort: SortKey::Smart,
            sort_ascending: true,
            filter: StatusFilter::All,
            site_filter: None,
            show_detail: true,
            show_log: false,
            log_levels: [false, true, true, true, true],
            col_widths: Vec::new(),
            window: None,
            light_theme: false,
        }
    }
}

impl Prefs {
    /// Bring hand-edited or damaged values back into range.
    pub fn sanitized(mut self) -> Self {
        let d = Prefs::default();
        self.tile_w = if self.tile_w.is_finite() { self.tile_w.clamp(160.0, 520.0) } else { d.tile_w };
        self.volume = if self.volume.is_finite() { self.volume.clamp(0.0, 1.0) } else { d.volume };
        if self.col_widths.len() != TABLE_COLUMNS || self.col_widths.iter().any(|w| !w.is_finite() || *w < 10.0 || *w > 4000.0) {
            self.col_widths.clear();
        }
        if let Some(g) = &mut self.window {
            let ok = g.w.is_finite() && g.h.is_finite() && g.w >= 300.0 && g.h >= 200.0 && g.w <= 20000.0 && g.h <= 20000.0;
            if !ok {
                self.window = None;
            } else {
                if !g.scale.is_finite() || g.scale < 0.25 || g.scale > 8.0 {
                    g.scale = 1.0;
                }
                let pos_ok = matches!((g.x, g.y), (Some(x), Some(y)) if x.is_finite() && y.is_finite() && x.abs() < 100_000.0 && y.abs() < 100_000.0);
                if !pos_ok {
                    g.x = None;
                    g.y = None;
                }
            }
        }
        self
    }

    pub fn load(path: &Path) -> Self {
        std::fs::read_to_string(path)
            .ok()
            .and_then(|s| serde_json::from_str::<Prefs>(&s).ok())
            .map(Prefs::sanitized)
            .unwrap_or_default()
    }

    /// Write atomically (temp file, then rename) so a crash cannot leave a
    /// half-written file.
    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let json = serde_json::to_string_pretty(self).map_err(std::io::Error::other)?;
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, json)?;
        std::fs::rename(&tmp, path)
    }
}

/// Is the point (physical pixels, virtual-desktop coordinates) on a
/// connected monitor? Keeps a remembered position from putting the window
/// on a display that is no longer there.
#[cfg(windows)]
pub fn on_screen(x: i32, y: i32) -> bool {
    #[repr(C)]
    struct Point {
        x: i32,
        y: i32,
    }
    #[link(name = "user32")]
    extern "system" {
        fn MonitorFromPoint(pt: Point, flags: u32) -> *mut std::ffi::c_void;
    }
    const MONITOR_DEFAULTTONULL: u32 = 0;
    // SAFETY: plain value arguments; the call has no preconditions.
    !unsafe { MonitorFromPoint(Point { x, y }, MONITOR_DEFAULTTONULL) }.is_null()
}

#[cfg(not(windows))]
pub fn on_screen(_x: i32, _y: i32) -> bool {
    true
}

impl WindowGeom {
    /// Position to restore, if its title bar would be reachable.
    pub fn restorable_pos(&self) -> Option<[f32; 2]> {
        let (x, y) = (self.x?, self.y?);
        // Probe two points of the title bar.
        let px = |v: f32| (v * self.scale).round() as i32;
        let visible = on_screen(px(x + 60.0), px(y + 12.0)) && on_screen(px(x + self.w.min(400.0) - 60.0), px(y + 12.0));
        visible.then_some([x, y])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(tag: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("sm-gui-prefs-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    #[test]
    fn every_field_survives_a_save_and_load() {
        let dir = temp("roundtrip");
        let path = dir.join("nested").join(FILE_NAME);
        let p = Prefs {
            view: ViewMode::Grid,
            tile_w: 333.0,
            volume: 0.25,
            muted: true,
            sort: SortKey::Size,
            sort_ascending: false,
            filter: StatusFilter::Recording,
            site_filter: Some("SC".into()),
            show_detail: false,
            show_log: true,
            log_levels: [true, false, true, false, true],
            col_widths: (0..TABLE_COLUMNS).map(|i| 40.0 + i as f32 * 7.5).collect(),
            window: Some(WindowGeom { x: Some(-1200.0), y: Some(64.0), w: 1300.0, h: 777.0, maximized: true, scale: 1.5 }),
            light_theme: true,
        };
        // No field may be left at its default, or the test proves nothing for it.
        let (a, b) = (serde_json::to_value(&p).unwrap(), serde_json::to_value(Prefs::default()).unwrap());
        for (k, v) in a.as_object().unwrap() {
            assert_ne!(Some(v), b.get(k), "test value for `{k}` equals the default");
        }
        p.save(&path).unwrap();
        assert_eq!(Prefs::load(&path), p);
        assert!(!path.with_extension("json.tmp").exists(), "temp file is renamed away");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn bad_files_fall_back_to_defaults_and_values_are_clamped() {
        let dir = temp("bad");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(FILE_NAME);
        assert_eq!(Prefs::load(&path), Prefs::default(), "missing file");
        std::fs::write(&path, "{ not json").unwrap();
        assert_eq!(Prefs::load(&path), Prefs::default(), "corrupt file");
        std::fs::write(&path, r#"{"view":"Hologram"}"#).unwrap();
        assert_eq!(Prefs::load(&path), Prefs::default(), "unknown enum value");

        // Partial file: unknown keys ignored, missing keys defaulted.
        std::fs::write(&path, r#"{"view":"Grid","future_key":1,"tile_w":9999,"volume":-3,"col_widths":[1,2],
            "window":{"w":50,"h":50}}"#)
        .unwrap();
        let p = Prefs::load(&path);
        assert_eq!(p.view, ViewMode::Grid);
        assert_eq!(p.tile_w, 520.0);
        assert_eq!(p.volume, 0.0);
        assert!(p.col_widths.is_empty(), "wrong column count is dropped");
        assert_eq!(p.window, None, "absurd window size is dropped");
        assert_eq!(p.sort, SortKey::Smart);

        std::fs::write(&path, r#"{"window":{"x":1e9,"y":5,"w":1000,"h":700,"scale":0}}"#).unwrap();
        let g = Prefs::load(&path).window.unwrap();
        assert_eq!((g.x, g.y, g.w, g.h, g.scale), (None, None, 1000.0, 700.0, 1.0));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn positions_off_every_monitor_are_not_restored() {
        let far = WindowGeom { x: Some(90_000.0), y: Some(90_000.0), ..Default::default() };
        if cfg!(windows) {
            assert_eq!(far.restorable_pos(), None);
        }
        assert_eq!(WindowGeom::default().restorable_pos(), None, "no saved position");
    }
}
