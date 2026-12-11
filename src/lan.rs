//! LocalSend in the app: turning receiving on and off, and the notifications
//! for what arrives. Sending is in the send window.

use std::path::PathBuf;
use std::rc::Rc;

use gtk4::gio::{self, prelude::*};
use gtk4::glib::{self, prelude::ToVariant};

use crate::localsend::{Event, LocalSend};
use crate::Shell;

/// How much of a file list fits in a notification.
const BODY_CHARS: usize = 200;

fn request_id(id: u64) -> String {
    format!("lan-request-{id}")
}

/// Sets LocalSend up and turns receiving on if it was left on. Call once, in
/// the instance that stays running.
pub fn start(shell: &Rc<Shell>) {
    let dir = glib::user_config_dir().join("tuxdrop2");
    let (localsend, events) = match LocalSend::new(&dir, &glib::host_name()) {
        Ok(made) => made,
        Err(err) => {
            shell.notify("lan-failed", "LocalSend is unavailable", &err.to_string());
            return;
        }
    };
    if shell.localsend.set(localsend).is_err() {
        return;
    }
    {
        let shell = shell.clone();
        glib::spawn_future_local(async move {
            while let Ok(event) = events.recv().await {
                on_event(&shell, event);
            }
        });
    }
    let wanted = shell.settings.borrow().localsend;
    if wanted {
        if let Err(err) = set_receiving(shell, true) {
            shell.notify("lan-failed", "Couldn't receive with LocalSend", &err);
        }
    }
}

/// Turns receiving on or off. While it is on the app stays running.
pub fn set_receiving(shell: &Shell, on: bool) -> Result<(), String> {
    let localsend = shell.localsend.get().ok_or("LocalSend is unavailable.")?;
    let dir = on.then(|| shell.settings.borrow().download_dir.clone());
    if let Some(dir) = &dir {
        std::fs::create_dir_all(dir)
            .map_err(|err| format!("Couldn't create {}: {err}", dir.display()))?;
    }
    localsend
        .set_receiving(dir)
        .map_err(|err| format!("Couldn't use the network: {err}"))?;
    let mut hold = shell.lan_hold.borrow_mut();
    if !on {
        *hold = None;
    } else if hold.is_none() {
        *hold = Some(shell.app.hold());
    }
    Ok(())
}

pub fn answer(shell: &Shell, id: u64, accept: bool) {
    if let Some(localsend) = shell.localsend.get() {
        localsend.answer(id, accept);
    }
    shell.app.withdraw_notification(&request_id(id));
}

fn on_event(shell: &Shell, event: Event) {
    match event {
        Event::Request {
            id,
            sender,
            files,
            size,
        } => {
            let title = format!("{sender} wants to send you {}", count(files.len()));
            let notification = gio::Notification::new(&title);
            let body = format!(
                "{} · {}",
                shorten(&files.join(", ")),
                glib::format_size(size)
            );
            notification.set_body(Some(&body));
            notification.set_priority(gio::NotificationPriority::Urgent);
            let target = id.to_variant();
            notification.add_button_with_target_value("Accept", "app.lan-accept", Some(&target));
            notification.add_button_with_target_value("Decline", "app.lan-decline", Some(&target));
            notification.set_default_action("app.show");
            shell
                .app
                .send_notification(Some(&request_id(id)), &notification);
        }
        Event::Withdrawn { id } => shell.app.withdraw_notification(&request_id(id)),
        Event::Received { id, paths } => received(shell, id, &paths),
        Event::Failed { id, reason } => {
            shell.app.withdraw_notification(&request_id(id));
            shell.notify("lan-failed", "Transfer failed", &reason);
        }
    }
}

fn received(shell: &Shell, id: u64, paths: &[PathBuf]) {
    shell.app.withdraw_notification(&request_id(id));
    let names: Vec<_> = paths
        .iter()
        .filter_map(|path| path.file_name())
        .map(|name| name.to_string_lossy())
        .collect();
    let notification = gio::Notification::new(&format!("Saved {}", count(paths.len())));
    notification.set_body(Some(&shorten(&names.join(", "))));
    let folder = shell.settings.borrow().download_dir.clone();
    let folder = gio::File::for_path(folder).uri();
    notification.add_button_with_target_value(
        "Show Folder",
        "app.open-folder",
        Some(&folder.to_variant()),
    );
    shell
        .app
        .send_notification(Some(&format!("lan-received-{id}")), &notification);
}

fn shorten(text: &str) -> String {
    match text.char_indices().nth(BODY_CHARS) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text.to_owned(),
    }
}

fn count(n: usize) -> String {
    if n == 1 {
        "1 file".to_owned()
    } else {
        format!("{n} files")
    }
}
