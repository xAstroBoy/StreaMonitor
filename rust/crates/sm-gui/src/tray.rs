//! System tray icon, app icon and autostart-on-login.

use eframe::egui;
use std::sync::mpsc;
use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};

static ICON_ICO: &[u8] = include_bytes!("../../../../src/resources/app_icon.ico");

/// Decode the largest image of the app icon as RGBA.
pub fn icon_rgba() -> Option<(Vec<u8>, u32, u32)> {
    let img = image::load_from_memory_with_format(ICON_ICO, image::ImageFormat::Ico).ok()?.to_rgba8();
    let (w, h) = (img.width(), img.height());
    Some((img.into_raw(), w, h))
}

pub fn window_icon() -> Option<egui::IconData> {
    icon_rgba().map(|(rgba, width, height)| egui::IconData { rgba, width, height })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayCmd {
    Toggle,
    Show,
    StartAll,
    StopAll,
    Exit,
}

pub struct Tray {
    _icon: TrayIcon,
    status_item: MenuItem,
    rx: mpsc::Receiver<TrayCmd>,
    tx: mpsc::Sender<TrayCmd>,
    last_status: String,
}

impl Tray {
    /// Must be called on the thread that runs the window event loop.
    pub fn new(ctx: &egui::Context) -> Result<Self, String> {
        let (rgba, w, h) = icon_rgba().ok_or("icon decode failed")?;
        let icon = Icon::from_rgba(rgba, w, h).map_err(|e| e.to_string())?;

        let status_item = MenuItem::new("StreaMonitor", false, None);
        let show = MenuItem::new("Show / Hide", true, None);
        let start_all = MenuItem::new("Start all", true, None);
        let stop_all = MenuItem::new("Stop all", true, None);
        let exit = MenuItem::new("Exit", true, None);
        let menu = Menu::new();
        menu.append_items(&[
            &status_item,
            &PredefinedMenuItem::separator(),
            &show,
            &start_all,
            &stop_all,
            &PredefinedMenuItem::separator(),
            &exit,
        ])
        .map_err(|e| e.to_string())?;

        let tray = TrayIconBuilder::new()
            .with_icon(icon)
            .with_tooltip("StreaMonitor")
            .with_menu(Box::new(menu))
            .with_menu_on_left_click(false)
            .build()
            .map_err(|e| e.to_string())?;

        let (tx, rx) = mpsc::channel();
        // Handlers run inside the OS message pump. They only queue a command
        // and wake the app; `App::logic` runs even while the window is hidden.
        {
            let (tx, ctx) = (tx.clone(), ctx.clone());
            TrayIconEvent::set_event_handler(Some(move |ev: TrayIconEvent| {
                let cmd = match ev {
                    TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. } => {
                        Some(TrayCmd::Toggle)
                    }
                    TrayIconEvent::DoubleClick { button: MouseButton::Left, .. } => Some(TrayCmd::Show),
                    _ => None,
                };
                if let Some(cmd) = cmd {
                    let _ = tx.send(cmd);
                    ctx.request_repaint();
                }
            }));
        }
        {
            let (tx, ctx) = (tx.clone(), ctx.clone());
            let (show_id, start_id, stop_id, exit_id) =
                (show.id().clone(), start_all.id().clone(), stop_all.id().clone(), exit.id().clone());
            MenuEvent::set_event_handler(Some(move |ev: MenuEvent| {
                let cmd = if ev.id == show_id {
                    TrayCmd::Toggle
                } else if ev.id == start_id {
                    TrayCmd::StartAll
                } else if ev.id == stop_id {
                    TrayCmd::StopAll
                } else if ev.id == exit_id {
                    TrayCmd::Exit
                } else {
                    return;
                };
                let _ = tx.send(cmd);
                ctx.request_repaint();
            }));
        }

        Ok(Self { _icon: tray, status_item, rx, tx, last_status: String::new() })
    }

    pub fn poll(&self) -> Option<TrayCmd> {
        self.rx.try_recv().ok()
    }

    /// Queue a command as if it came from the tray (self-test).
    pub fn inject(&self, cmd: TrayCmd) {
        let _ = self.tx.send(cmd);
    }

    /// Update tooltip and the status line of the menu (only when changed).
    pub fn set_status(&mut self, text: &str) {
        if self.last_status != text {
            self.last_status = text.to_owned();
            self.status_item.set_text(text);
            let _ = self._icon.set_tooltip(Some(format!("StreaMonitor\n{text}")));
        }
    }
}

impl Drop for Tray {
    fn drop(&mut self) {
        TrayIconEvent::set_event_handler(None::<fn(TrayIconEvent)>);
        MenuEvent::set_event_handler(None::<fn(MenuEvent)>);
    }
}

// ── Autostart (HKCU\Software\Microsoft\Windows\CurrentVersion\Run) ──────

pub const AUTOSTART_VALUE: &str = "StreaMonitor";

#[cfg(windows)]
const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";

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
    let key = winreg::RegKey::predef(HKEY_CURRENT_USER)
        .open_subkey_with_flags(RUN_KEY, KEY_SET_VALUE)
        .map_err(|e| e.to_string())?;
    if enable {
        let exe = std::env::current_exe().map_err(|e| e.to_string())?;
        // Launched at login: start hidden in the tray.
        key.set_value(value, &format!("\"{}\" --minimized", exe.display())).map_err(|e| e.to_string())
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

/// The registered command is exactly what `set_autostart` would write for
/// this exe (path compared case-insensitively, as Windows does).
pub fn autostart_is_current() -> bool {
    let Some(cmd) = autostart_command(AUTOSTART_VALUE) else { return false };
    let Ok(exe) = std::env::current_exe() else { return true };
    cmd.eq_ignore_ascii_case(&format!("\"{}\" --minimized", exe.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn app_icon_decodes() {
        let (rgba, w, h) = icon_rgba().expect("icon decodes");
        assert!(w >= 16 && h >= 16);
        assert_eq!(rgba.len(), (w * h * 4) as usize);
        assert!(rgba.chunks(4).any(|p| p[3] != 0), "icon is not fully transparent");
    }

    /// Real registry round trip under a throw-away value name, so a user's
    /// own autostart entry is never touched.
    #[cfg(windows)]
    #[test]
    fn autostart_registry_round_trip() {
        let name = format!("StreaMonitorSelfTest{}", std::process::id());
        assert_eq!(autostart_command(&name), None);
        set_autostart(&name, true).expect("write Run key");
        let cmd = autostart_command(&name).expect("value exists after enabling");
        let exe = std::env::current_exe().unwrap();
        assert_eq!(cmd, format!("\"{}\" --minimized", exe.display()), "quoted path of this executable");
        set_autostart(&name, false).expect("delete Run value");
        assert_eq!(autostart_command(&name), None);
        set_autostart(&name, false).expect("disabling twice is fine");
    }
}
