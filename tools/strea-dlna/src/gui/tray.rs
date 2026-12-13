//! System tray icon and "Start with Windows" (same approach as the main
//! StreaMonitor GUI: the `tray-icon` crate, handlers that only queue a command
//! and wake the app).

use std::path::PathBuf;
use std::sync::{mpsc, Arc};

use eframe::egui;
use parking_lot::Mutex;
use tray_icon::menu::{CheckMenuItem, Menu, MenuEvent, MenuId, MenuItem, PredefinedMenuItem, Submenu};
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};

use super::theme;

/// What the icon's badge says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayState {
    /// Running, nobody is watching.
    Idle,
    /// At least one stream is running.
    Streaming,
    /// A stream or a recorder is stuck.
    Stalled,
    Paused,
    /// No server could start (port in use).
    Down,
}

impl TrayState {
    fn badge(self) -> Option<[u8; 3]> {
        match self {
            TrayState::Idle => None,
            TrayState::Streaming => Some([0x3d, 0xd6, 0x8c]),
            TrayState::Stalled => Some([0xff, 0x9f, 0x43]),
            TrayState::Paused => Some([0x9a, 0xa0, 0xaa]),
            TrayState::Down => Some([0xf0, 0x5d, 0x5e]),
        }
    }
}

/// The app icon with a coloured dot in the corner for `state` (RGBA, square).
pub fn icon_rgba(state: TrayState) -> (Vec<u8>, u32) {
    let base = theme::app_icon();
    let n = base.width as usize;
    let mut rgba = base.rgba;
    if state == TrayState::Paused {
        // a paused server is shown greyed out
        for p in rgba.chunks_exact_mut(4) {
            let g = ((p[0] as u32 * 30 + p[1] as u32 * 59 + p[2] as u32 * 11) / 100) as u8;
            p[..3].copy_from_slice(&[g, g, g]);
        }
    }
    if let Some(color) = state.badge() {
        // dot with a dark ring, bottom right, big enough to read at 16 px
        let r = n as f32 * 0.30;
        let (cx, cy) = (n as f32 - r - 1.0, n as f32 - r - 1.0);
        for y in 0..n {
            for x in 0..n {
                let d = (x as f32 + 0.5 - cx).hypot(y as f32 + 0.5 - cy);
                let i = (y * n + x) * 4;
                if d <= r * 0.74 {
                    rgba[i..i + 4].copy_from_slice(&[color[0], color[1], color[2], 255]);
                } else if d <= r {
                    rgba[i..i + 4].copy_from_slice(&[0x10, 0x13, 0x18, 255]);
                }
            }
        }
    }
    (rgba, n as u32)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrayCmd {
    Toggle,
    Show,
    PauseResume,
    Rescan,
    OpenFolder(PathBuf),
    Autostart,
    Quit,
}

pub struct Tray {
    icon: TrayIcon,
    status_item: MenuItem,
    pause_item: MenuItem,
    autostart_item: CheckMenuItem,
    folders_menu: Submenu,
    folder_items: Vec<MenuItem>,
    /// Menu ids of the folder entries, read by the menu handler.
    folder_ids: Arc<Mutex<Vec<(MenuId, PathBuf)>>>,
    folders: Vec<PathBuf>,
    rx: mpsc::Receiver<TrayCmd>,
    last_status: String,
    last_state: Option<TrayState>,
    last_paused: Option<bool>,
}

impl Tray {
    /// Must be called on the thread that runs the window event loop.
    pub fn new(ctx: &egui::Context) -> Result<Tray, String> {
        let (rgba, n) = icon_rgba(TrayState::Idle);
        let icon = Icon::from_rgba(rgba, n, n).map_err(|e| e.to_string())?;

        let status_item = MenuItem::new("StreaDLNA", false, None);
        let show = MenuItem::new("Show / Hide window", true, None);
        let pause_item = MenuItem::new("Pause server", true, None);
        let rescan = MenuItem::new("Rescan library", true, None);
        let folders_menu = Submenu::new("Open library folder", true);
        let autostart_item = CheckMenuItem::new("Start with Windows", true, autostart_enabled(), None);
        let quit = MenuItem::new("Quit", true, None);
        let menu = Menu::new();
        menu.append_items(&[
            &status_item,
            &PredefinedMenuItem::separator(),
            &show,
            &pause_item,
            &rescan,
            &folders_menu,
            &autostart_item,
            &PredefinedMenuItem::separator(),
            &quit,
        ])
        .map_err(|e| e.to_string())?;

        let icon = TrayIconBuilder::new().with_icon(icon).with_tooltip("StreaDLNA").with_menu(Box::new(menu)).with_menu_on_left_click(false).build().map_err(|e| e.to_string())?;

        let (tx, rx) = mpsc::channel();
        // Handlers run inside the OS message pump. They only queue a command
        // and wake the app; `App::logic` runs even while the window is hidden.
        {
            let (tx, ctx) = (tx.clone(), ctx.clone());
            TrayIconEvent::set_event_handler(Some(move |ev: TrayIconEvent| {
                let cmd = match ev {
                    TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. } => TrayCmd::Toggle,
                    TrayIconEvent::DoubleClick { button: MouseButton::Left, .. } => TrayCmd::Show,
                    _ => return,
                };
                let _ = tx.send(cmd);
                ctx.request_repaint();
            }));
        }
        let folder_ids: Arc<Mutex<Vec<(MenuId, PathBuf)>>> = Arc::default();
        {
            let ctx = ctx.clone();
            let ids = folder_ids.clone();
            let (show_id, pause_id, rescan_id, auto_id, quit_id) = (show.id().clone(), pause_item.id().clone(), rescan.id().clone(), autostart_item.id().clone(), quit.id().clone());
            MenuEvent::set_event_handler(Some(move |ev: MenuEvent| {
                let cmd = if ev.id == show_id {
                    TrayCmd::Toggle
                } else if ev.id == pause_id {
                    TrayCmd::PauseResume
                } else if ev.id == rescan_id {
                    TrayCmd::Rescan
                } else if ev.id == auto_id {
                    TrayCmd::Autostart
                } else if ev.id == quit_id {
                    TrayCmd::Quit
                } else if let Some((_, path)) = ids.lock().iter().find(|(id, _)| *id == ev.id) {
                    TrayCmd::OpenFolder(path.clone())
                } else {
                    return;
                };
                let _ = tx.send(cmd);
                ctx.request_repaint();
            }));
        }

        Ok(Tray {
            icon,
            status_item,
            pause_item,
            autostart_item,
            folders_menu,
            folder_items: Vec::new(),
            folder_ids,
            folders: Vec::new(),
            rx,
            last_status: String::new(),
            last_state: None,
            last_paused: None,
        })
    }

    pub fn poll(&self) -> Option<TrayCmd> {
        self.rx.try_recv().ok()
    }

    /// Tooltip, the status line of the menu, the badge and the pause entry
    /// (each only when it changed).
    pub fn set_status(&mut self, text: &str, state: TrayState, paused: bool) {
        if self.last_status != text {
            self.last_status = text.to_owned();
            self.status_item.set_text(text.lines().next().unwrap_or("StreaDLNA"));
            let _ = self.icon.set_tooltip(Some(format!("StreaDLNA\n{text}")));
        }
        if self.last_state != Some(state) {
            self.last_state = Some(state);
            let (rgba, n) = icon_rgba(state);
            if let Ok(icon) = Icon::from_rgba(rgba, n, n) {
                let _ = self.icon.set_icon(Some(icon));
            }
        }
        if self.last_paused != Some(paused) {
            self.last_paused = Some(paused);
            self.pause_item.set_text(if paused { "Resume server" } else { "Pause server" });
        }
    }

    /// The entries of "Open library folder".
    pub fn set_folders(&mut self, folders: &[PathBuf]) {
        if self.folders == folders {
            return;
        }
        for item in self.folder_items.drain(..) {
            let _ = self.folders_menu.remove(&item);
        }
        let mut ids = Vec::new();
        for f in folders {
            let item = MenuItem::new(f.display().to_string(), true, None);
            if self.folders_menu.append(&item).is_ok() {
                ids.push((item.id().clone(), f.clone()));
                self.folder_items.push(item);
            }
        }
        self.folders_menu.set_enabled(!folders.is_empty());
        *self.folder_ids.lock() = ids;
        self.folders = folders.to_vec();
    }

    pub fn set_autostart_checked(&self, on: bool) {
        self.autostart_item.set_checked(on);
    }
}

impl Drop for Tray {
    fn drop(&mut self) {
        TrayIconEvent::set_event_handler(None::<fn(TrayIconEvent)>);
        MenuEvent::set_event_handler(None::<fn(MenuEvent)>);
    }
}

// ── Autostart (HKCU\Software\Microsoft\Windows\CurrentVersion\Run) ──────

pub const AUTOSTART_VALUE: &str = "StreaDLNA";

#[cfg(windows)]
const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";

/// What is run at login: this program, hidden in the tray.
pub fn autostart_line() -> Result<String, String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    Ok(format!("\"{}\" --minimized", exe.display()))
}

/// Command line registered for autostart, if any.
#[cfg(windows)]
pub fn autostart_command(value: &str) -> Option<String> {
    use winreg::enums::HKEY_CURRENT_USER;
    let key = winreg::RegKey::predef(HKEY_CURRENT_USER).open_subkey(RUN_KEY).ok()?;
    key.get_value::<String, _>(value).ok()
}

#[cfg(windows)]
pub fn set_autostart(value: &str, enable: bool) -> Result<(), String> {
    use winreg::enums::{HKEY_CURRENT_USER, KEY_SET_VALUE};
    let key = winreg::RegKey::predef(HKEY_CURRENT_USER).open_subkey_with_flags(RUN_KEY, KEY_SET_VALUE).map_err(|e| e.to_string())?;
    if enable {
        key.set_value(value, &autostart_line()?).map_err(|e| e.to_string())
    } else {
        match key.delete_value(value) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e.to_string()),
        }
    }
}

#[cfg(not(windows))]
pub fn autostart_command(_value: &str) -> Option<String> {
    None
}
#[cfg(not(windows))]
pub fn set_autostart(_value: &str, _enable: bool) -> Result<(), String> {
    Err("autostart is only supported on Windows".into())
}

pub fn autostart_enabled() -> bool {
    autostart_command(AUTOSTART_VALUE).is_some()
}

/// The registered command starts this executable, hidden (not an older build
/// or a copy that has since been moved).
pub fn autostart_is_current(value: &str) -> bool {
    match (autostart_command(value), autostart_line()) {
        (Some(have), Ok(want)) => have.trim().eq_ignore_ascii_case(&want),
        _ => false,
    }
}

/// When autostart is on but registered for another executable or other
/// arguments, register this one. Returns the old command when it was replaced.
pub fn refresh_autostart(value: &str) -> Option<String> {
    let old = autostart_command(value)?;
    if autostart_is_current(value) {
        return None;
    }
    set_autostart(value, true).ok().map(|()| old)
}

// ── start-up entries of the old launcher script ─────────────────────────

/// A way the old server (`Start-StreaDLNA.ps1`) is started at login. These are
/// only reported; removing one happens when the user asks for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LegacyStartup {
    /// A file in the user's Startup folder.
    Shortcut(PathBuf),
    /// A scheduled task, by its full name.
    Task(String),
}

impl LegacyStartup {
    pub fn describe(&self) -> String {
        match self {
            LegacyStartup::Shortcut(p) => format!("Startup folder: {}", p.display()),
            LegacyStartup::Task(name) => format!("Scheduled task: {name}"),
        }
    }

    pub fn remove(&self) -> Result<(), String> {
        match self {
            LegacyStartup::Shortcut(p) => std::fs::remove_file(p).map_err(|e| e.to_string()),
            LegacyStartup::Task(name) => {
                let out = quiet("schtasks.exe").args(["/delete", "/tn", name, "/f"]).output().map_err(|e| e.to_string())?;
                if out.status.success() {
                    Ok(())
                } else {
                    Err(String::from_utf8_lossy(&out.stderr).trim().to_owned())
                }
            }
        }
    }
}

fn quiet(program: &str) -> std::process::Command {
    let mut c = std::process::Command::new(program);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        c.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    c
}

fn mentions_streadlna(s: &str) -> bool {
    s.to_ascii_lowercase().contains("streadlna")
}

/// Task names in `schtasks /query /fo csv /nh` output that belong to StreaDLNA.
pub fn legacy_tasks(csv: &str) -> Vec<String> {
    let mut names: Vec<String> = csv
        .lines()
        .filter_map(|l| l.trim().strip_prefix('"')?.split('"').next().map(str::to_owned))
        .filter(|name| mentions_streadlna(name))
        .collect();
    names.sort();
    names.dedup();
    names
}

/// Look in the Startup folder and the Task Scheduler (read-only; may take a
/// moment, call off the UI thread).
pub fn find_legacy_startup() -> Vec<LegacyStartup> {
    let mut found = Vec::new();
    if let Some(appdata) = std::env::var_os("APPDATA") {
        let dir = PathBuf::from(appdata).join(r"Microsoft\Windows\Start Menu\Programs\Startup");
        for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            if mentions_streadlna(&e.file_name().to_string_lossy()) {
                found.push(LegacyStartup::Shortcut(e.path()));
            }
        }
    }
    if cfg!(windows) {
        if let Ok(out) = quiet("schtasks.exe").args(["/query", "/fo", "csv", "/nh"]).output() {
            found.extend(legacy_tasks(&String::from_utf8_lossy(&out.stdout)).into_iter().map(LegacyStartup::Task));
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn badge_changes_the_icon() {
        let (idle, n) = icon_rgba(TrayState::Idle);
        assert!(n >= 16 && idle.len() == (n * n * 4) as usize);
        let states = [TrayState::Streaming, TrayState::Stalled, TrayState::Paused, TrayState::Down];
        let icons: Vec<Vec<u8>> = states.iter().map(|s| icon_rgba(*s).0).collect();
        for (i, icon) in icons.iter().enumerate() {
            assert_ne!(*icon, idle, "{:?} looks like idle", states[i]);
            for other in &icons[i + 1..] {
                assert_ne!(icon, other);
            }
        }
        // the badge sits in the bottom right corner, in the state's colour
        let px = |icon: &[u8], x: u32, y: u32| icon[((y * n + x) * 4) as usize..][..3].to_vec();
        let at = n - (n as f32 * 0.30) as u32 - 1;
        assert_eq!(px(&icons[0], at, at), [0x3d, 0xd6, 0x8c]);
        assert_eq!(px(&icons[1], at, at), [0xff, 0x9f, 0x43]);
        // the top left of the picture is untouched by a badge
        assert_eq!(px(&icons[0], n / 4, n / 4), px(&idle, n / 4, n / 4));
    }

    /// Real registry round trip under a throw-away value name, so a user's
    /// own autostart entry is never touched.
    #[cfg(windows)]
    #[test]
    fn autostart_registry_round_trip() {
        let name = format!("StreaDLNASelfTest{}", std::process::id());
        assert_eq!(autostart_command(&name), None);
        set_autostart(&name, true).expect("write Run key");
        let cmd = autostart_command(&name).expect("value exists after enabling");
        let exe = std::env::current_exe().unwrap();
        assert_eq!(cmd, format!("\"{}\" --minimized", exe.display()), "this executable, started in the tray");
        assert!(autostart_is_current(&name));
        assert_eq!(refresh_autostart(&name), None, "nothing to fix");
        // registered for another program (an old build): replaced with this one
        {
            use winreg::enums::{HKEY_CURRENT_USER, KEY_SET_VALUE};
            let key = winreg::RegKey::predef(HKEY_CURRENT_USER).open_subkey_with_flags(RUN_KEY, KEY_SET_VALUE).unwrap();
            key.set_value(&name, &r#""C:\old\StreaDLNA.exe" --name StreaMonitor"#).unwrap();
        }
        assert!(!autostart_is_current(&name));
        assert_eq!(refresh_autostart(&name).as_deref(), Some(r#""C:\old\StreaDLNA.exe" --name StreaMonitor"#));
        assert!(autostart_is_current(&name));
        set_autostart(&name, false).expect("delete Run value");
        assert_eq!(autostart_command(&name), None);
        assert_eq!(refresh_autostart(&name), None, "off stays off");
        set_autostart(&name, false).expect("disabling twice is fine");
    }

    #[test]
    fn old_launcher_tasks_are_recognised() {
        let csv = "\"\\Microsoft\\Windows\\Defrag\\ScheduledDefrag\",\"N/A\",\"Ready\"\r\n\"\\StreaDLNA hosts\",\"N/A\",\"Ready\"\r\n\"\\Start-streadlna\",\"N/A\",\"Running\"\r\n\"\\StreaDLNA hosts\",\"N/A\",\"Ready\"\r\nINFO: junk\r\n";
        assert_eq!(legacy_tasks(csv), ["\\Start-streadlna", "\\StreaDLNA hosts"]);
        assert!(legacy_tasks("").is_empty());
        assert_eq!(LegacyStartup::Task("\\X".into()).describe(), "Scheduled task: \\X");
    }
}
