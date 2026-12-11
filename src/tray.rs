//! Tray icon (StatusNotifierItem), so TuxDrop2 sits on the panel and keeps
//! running with its window closed. KDE Plasma shows it natively. GNOME needs
//! the AppIndicator extension for it to appear.
//!
//! The tray runs its own thread. Its menu callbacks only send a `Command` over
//! a channel; the GTK main loop receives it and does the work.

use async_channel::Sender;
use ksni::blocking::TrayMethods;
use ksni::menu::{MenuItem, StandardItem};

/// Requests from the tray to the application.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Command {
    Show,
    SendFiles,
    Quit,
}

pub struct Tray {
    commands: Sender<Command>,
}

impl Tray {
    fn send(&self, command: Command) {
        // A full or closed channel means the app is going away; nothing to do.
        let _ = self.commands.try_send(command);
    }
}

impl ksni::Tray for Tray {
    fn id(&self) -> String {
        crate::APP_ID.into()
    }

    fn title(&self) -> String {
        "TuxDrop2".into()
    }

    fn icon_pixmap(&self) -> Vec<ksni::Icon> {
        // Send the pixels, not a theme name: a panel that was already running
        // when TuxDrop2 was installed cannot look the new name up.
        vec![ksni::Icon {
            width: 64,
            height: 64,
            data: include_bytes!("../data/tray-icon-64.argb").to_vec(),
        }]
    }

    fn activate(&mut self, _x: i32, _y: i32) {
        self.send(Command::Show);
    }

    fn menu(&self) -> Vec<MenuItem<Self>> {
        vec![
            StandardItem {
                label: "Open TuxDrop2".into(),
                icon_name: "window-new".into(),
                activate: Box::new(|tray: &mut Tray| tray.send(Command::Show)),
                ..Default::default()
            }
            .into(),
            StandardItem {
                label: "Send Files…".into(),
                icon_name: "document-send".into(),
                activate: Box::new(|tray: &mut Tray| tray.send(Command::SendFiles)),
                ..Default::default()
            }
            .into(),
            MenuItem::Separator,
            StandardItem {
                label: "Quit".into(),
                icon_name: "application-exit".into(),
                activate: Box::new(|tray: &mut Tray| tray.send(Command::Quit)),
                ..Default::default()
            }
            .into(),
        ]
    }
}

/// Puts the icon on the panel. Returns `None` when no tray host is running,
/// so the caller can fall back to a plain window app.
pub fn start(commands: Sender<Command>) -> Option<ksni::blocking::Handle<Tray>> {
    // At login the panel may not be up yet; keep retrying instead of giving up.
    let tray = Tray { commands };
    // A Flatpak may not own the per-process bus name a tray icon usually takes.
    match tray
        .disable_dbus_name(crate::owly::sandboxed())
        .assume_sni_available(true)
        .spawn()
    {
        Ok(handle) => Some(handle),
        Err(err) => {
            eprintln!("tuxdrop2: no system tray available: {err}");
            None
        }
    }
}
