//! Minimize-to-tray for the small egui tools, the way StreaMonitor and
//! StreaDLNA do it: the minimize button hides the window and leaves an icon
//! in the notification area; a click on the icon brings the window back.
//! The close button still quits.
//!
//! Create a [`TrayWindow`] on the UI thread (in the app creator) and call
//! [`TrayWindow::logic`] from `eframe::App::logic`, which eframe keeps calling
//! while the window is hidden. Elsewhere than on Windows it does nothing.

use egui::{Context, IconData, ViewportCommand};

#[cfg(windows)]
mod imp {
    use std::sync::mpsc;

    use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
    use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum Cmd {
        Toggle,
        Show,
        Quit,
    }

    pub struct Tray {
        _icon: TrayIcon,
        pub rx: mpsc::Receiver<Cmd>,
    }

    impl Tray {
        pub fn new(ctx: &egui::Context, name: &str, icon: &egui::IconData) -> Result<Tray, String> {
            let icon = Icon::from_rgba(icon.rgba.clone(), icon.width, icon.height).map_err(|e| e.to_string())?;
            let show = MenuItem::new(format!("Show {name}"), true, None);
            let quit = MenuItem::new("Quit", true, None);
            let menu = Menu::new();
            menu.append_items(&[&show, &PredefinedMenuItem::separator(), &quit]).map_err(|e| e.to_string())?;
            let tray = TrayIconBuilder::new().with_icon(icon).with_tooltip(name).with_menu(Box::new(menu)).with_menu_on_left_click(false).build().map_err(|e| e.to_string())?;
            let (tx, rx) = mpsc::channel();
            // the handlers run in the OS message pump: queue and wake the app
            {
                let (tx, ctx) = (tx.clone(), ctx.clone());
                TrayIconEvent::set_event_handler(Some(move |ev: TrayIconEvent| {
                    let cmd = match ev {
                        TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. } => Cmd::Toggle,
                        TrayIconEvent::DoubleClick { button: MouseButton::Left, .. } => Cmd::Show,
                        _ => return,
                    };
                    let _ = tx.send(cmd);
                    ctx.request_repaint();
                }));
            }
            {
                let ctx = ctx.clone();
                let (show_id, quit_id) = (show.id().clone(), quit.id().clone());
                MenuEvent::set_event_handler(Some(move |ev: MenuEvent| {
                    let cmd = if ev.id == show_id {
                        Cmd::Show
                    } else if ev.id == quit_id {
                        Cmd::Quit
                    } else {
                        return;
                    };
                    let _ = tx.send(cmd);
                    ctx.request_repaint();
                }));
            }
            Ok(Tray { _icon: tray, rx })
        }
    }

    impl Drop for Tray {
        fn drop(&mut self) {
            TrayIconEvent::set_event_handler(None::<fn(TrayIconEvent)>);
            MenuEvent::set_event_handler(None::<fn(MenuEvent)>);
        }
    }
}

/// The tray icon of a tool window and its minimize-to-tray behaviour.
pub struct TrayWindow {
    #[cfg(windows)]
    tray: Option<imp::Tray>,
    hidden: bool,
    update: sm_update::Watch,
    restarting: bool,
}

impl TrayWindow {
    /// `name`: tooltip and menu text. `icon`: the window icon (RGBA). If the
    /// icon cannot be created the window simply minimizes as usual.
    pub fn new(ctx: &Context, name: &str, icon: &IconData) -> TrayWindow {
        let wake = ctx.clone();
        let update = sm_update::Watch::start(move || wake.request_repaint());
        #[cfg(windows)]
        {
            let tray = imp::Tray::new(ctx, name, icon).ok();
            TrayWindow { tray, hidden: false, update, restarting: false }
        }
        #[cfg(not(windows))]
        {
            let _ = (ctx, name, icon);
            TrayWindow { hidden: false, update, restarting: false }
        }
    }

    /// The window is hidden in the tray (the UI need not do any work).
    pub fn hidden(&self) -> bool {
        self.hidden
    }

    fn has_tray(&self) -> bool {
        #[cfg(windows)]
        {
            self.tray.is_some()
        }
        #[cfg(not(windows))]
        {
            false
        }
    }

    pub fn hide(&mut self, ctx: &Context) {
        if self.has_tray() {
            self.hidden = true;
            ctx.send_viewport_cmd(ViewportCommand::Visible(false));
        }
    }

    pub fn show(&mut self, ctx: &Context) {
        self.hidden = false;
        ctx.send_viewport_cmd(ViewportCommand::Visible(true));
        ctx.send_viewport_cmd(ViewportCommand::Minimized(false));
        ctx.send_viewport_cmd(ViewportCommand::Focus);
        ctx.request_repaint();
    }

    /// Call every pass from `eframe::App::logic`. `busy`: a job is running;
    /// a waiting new build is only switched to when it is not.
    pub fn logic(&mut self, ctx: &Context, busy: bool) {
        if self.update.ready() && !busy && !self.restarting {
            // one attempt: a failure leaves the program running as it is
            self.restarting = true;
            if sm_update::restart_into_new().is_ok() {
                ctx.send_viewport_cmd(ViewportCommand::Close);
                return;
            }
        }
        #[cfg(windows)]
        {
            let cmds: Vec<imp::Cmd> = self.tray.as_ref().map(|t| t.rx.try_iter().collect()).unwrap_or_default();
            for c in cmds {
                match c {
                    imp::Cmd::Toggle if self.hidden => self.show(ctx),
                    imp::Cmd::Toggle => self.hide(ctx),
                    imp::Cmd::Show => self.show(ctx),
                    imp::Cmd::Quit => {
                        if self.hidden {
                            self.show(ctx);
                        }
                        ctx.send_viewport_cmd(ViewportCommand::Close);
                    }
                }
            }
        }
        if !self.hidden && self.has_tray() && ctx.input(|i| i.viewport().minimized) == Some(true) {
            // minimize button: into the tray instead of the taskbar
            ctx.send_viewport_cmd(ViewportCommand::Minimized(false));
            self.hide(ctx);
        }
    }
}
