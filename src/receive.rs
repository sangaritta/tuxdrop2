//! Receive windows. While one is open the radio is held and `owly receive`
//! runs. Each incoming request becomes a notification with Accept and
//! Decline buttons. The window closes by itself after
//! `RECEIVE_WINDOW_SECONDS`, and the radio goes back to Wi-Fi.

use std::cell::{Cell, RefCell};
use std::path::Path;
use std::rc::Rc;

use gtk4::gio::{self, prelude::*};
use gtk4::glib::{self, prelude::ToVariant};

use crate::owly::{self, Event, Handle, Message, Request};
use crate::radio::{Lease, DEAD_MAN_MARGIN_SECONDS, RECEIVE_WINDOW_SECONDS};
use crate::Shell;

/// What `Shell` keeps for the receive feature.
#[derive(Default)]
pub struct Slot {
    next_gen: Cell<u64>,
    /// Generation of a start that is waiting for the radio.
    pending: Cell<Option<u64>>,
    active: RefCell<Option<Active>>,
}

struct Active {
    gen: u64,
    handle: Handle,
    /// Holds the radio up. Dropping it lets Wi-Fi come back.
    _lease: Lease,
    /// Keeps the app running after its windows are closed.
    _hold: gio::ApplicationHoldGuard,
    /// Called when the session ends for any reason, so the switch can reset.
    on_end: Rc<dyn Fn()>,
}

pub fn request_id(id: u64) -> String {
    format!("request-{id}")
}

/// Starts a receive window. Does nothing if one is already open or starting.
pub fn start(shell: &Rc<Shell>, on_end: Rc<dyn Fn()>) {
    let slot = &shell.receive;
    if slot.pending.get().is_some() || slot.active.borrow().is_some() {
        return;
    }
    let gen = slot.next_gen.get() + 1;
    slot.next_gen.set(gen);
    slot.pending.set(Some(gen));

    let shell = shell.clone();
    glib::spawn_future_local(async move {
        let radio = shell.radio.clone();
        let lease = radio
            .acquire(RECEIVE_WINDOW_SECONDS + DEAD_MAN_MARGIN_SECONDS)
            .await;

        // A stop() during the wait cancels this start.
        if shell.receive.pending.get() != Some(gen) {
            return;
        }
        shell.receive.pending.set(None);

        let lease = match lease {
            Ok(lease) => lease,
            Err(err) => {
                shell.notify("receive-failed", "Couldn't receive", &err);
                on_end();
                return;
            }
        };

        let dir = shell.settings.borrow().download_dir.clone();
        // A missing folder would fail the first transfer; owly reports that.
        let _ = std::fs::create_dir_all(&dir);
        let (handle, rx) = match owly::spawn_with(&shell.bin, &owly::receive_args(&dir)) {
            Ok(child) => child,
            Err(err) => {
                shell.notify("receive-failed", "Couldn't receive", &err.to_string());
                on_end();
                return;
            }
        };

        *shell.receive.active.borrow_mut() = Some(Active {
            gen,
            handle,
            _lease: lease,
            _hold: shell.app.hold(),
            on_end,
        });

        let timer_shell = shell.clone();
        glib::timeout_add_seconds_local_once(RECEIVE_WINDOW_SECONDS, move || {
            if is_current(&timer_shell, gen) {
                window_timed_out(&timer_shell);
            }
        });

        while let Ok(msg) = rx.recv().await {
            if !is_current(&shell, gen) {
                break;
            }
            handle_message(&shell, msg);
        }
    });
}

/// Ends the receive window now. Safe to call when nothing is running.
pub fn stop(shell: &Shell) {
    shell.receive.pending.set(None);
    let active = shell.receive.active.borrow_mut().take();
    if let Some(active) = active {
        let _ = active.handle.terminate();
        (active.on_end)();
    }
}

/// Accepts or declines a request and clears its notification.
pub fn answer(shell: &Shell, id: u64, accept: bool) {
    if let Some(active) = shell.receive.active.borrow_mut().as_mut() {
        if let Err(err) = active.handle.answer(id, accept) {
            eprintln!("tuxdrop2: couldn't answer request {id}: {err}");
        }
    }
    shell.app.withdraw_notification(&request_id(id));
}

fn is_current(shell: &Shell, gen: u64) -> bool {
    shell
        .receive
        .active
        .borrow()
        .as_ref()
        .is_some_and(|active| active.gen == gen)
}

fn window_timed_out(shell: &Shell) {
    shell.notify(
        "receive-ended",
        "Receive window ended",
        "Wi-Fi is back on. Turn receiving on again to accept more files.",
    );
    stop(shell);
}

fn handle_message(shell: &Shell, msg: Message) {
    match msg {
        Message::Event(Event::Ready) => {}
        Message::Event(Event::Request(req)) => request_notification(shell, &req),
        Message::Event(Event::Withdrawn { id }) => {
            shell.app.withdraw_notification(&request_id(id));
        }
        Message::Event(Event::Received { id, paths }) => {
            shell.app.withdraw_notification(&request_id(id));
            received_notification(shell, id, &paths);
        }
        Message::Event(Event::Urls { id, urls }) => {
            shell.app.withdraw_notification(&request_id(id));
            urls_notification(shell, id, &urls);
        }
        Message::Event(Event::Failed { id, reason }) => {
            if let Some(id) = id {
                shell.app.withdraw_notification(&request_id(id));
            }
            shell.notify("receive-failed", "Transfer failed", &reason);
        }
        // Send events never come from `owly receive`.
        Message::Event(_) => {}
        Message::Malformed(line) | Message::Diagnostic(line) => {
            eprintln!("owly: {line}");
        }
        Message::Exited(code) => {
            let ended = shell.receive.active.borrow_mut().take();
            if let Some(active) = ended {
                if code != Some(0) {
                    let status = code.map_or("was killed".to_owned(), |c| format!("status {c}"));
                    shell.notify(
                        "receive-failed",
                        "Receiving stopped",
                        &format!("owly exited with {status}."),
                    );
                }
                (active.on_end)();
            }
        }
    }
}

fn request_notification(shell: &Shell, req: &Request) {
    let title = format!(
        "{} wants to send you {}",
        req.sender,
        count(req.items.len())
    );
    let notification = gio::Notification::new(&title);
    notification.set_body(Some(&req.items.join(", ")));
    notification.set_priority(gio::NotificationPriority::Urgent);
    let target = req.id.to_variant();
    notification.add_button_with_target_value("Accept", "app.transfer-accept", Some(&target));
    notification.add_button_with_target_value("Decline", "app.transfer-decline", Some(&target));
    notification.set_default_action("app.show");
    shell
        .app
        .send_notification(Some(&request_id(req.id)), &notification);
}

fn received_notification(shell: &Shell, id: u64, paths: &[String]) {
    let dir = shell.settings.borrow().download_dir.clone();
    let names: Vec<String> = paths
        .iter()
        .map(|p| {
            Path::new(p)
                .file_name()
                .map_or_else(|| p.clone(), |n| n.to_string_lossy().into_owned())
        })
        .collect();
    let notification = gio::Notification::new(&format!("Saved {}", count(paths.len())));
    notification.set_body(Some(&names.join(", ")));
    let folder = gio::File::for_path(&dir).uri();
    notification.add_button_with_target_value(
        "Show Folder",
        "app.open-folder",
        Some(&folder.to_variant()),
    );
    shell
        .app
        .send_notification(Some(&format!("received-{id}")), &notification);
}

fn urls_notification(shell: &Shell, id: u64, urls: &[String]) {
    let notification = gio::Notification::new("Link received");
    notification.set_body(Some(&urls.join("\n")));
    if let Some(first) = urls.first() {
        notification.add_button_with_target_value(
            "Open",
            "app.open-uri",
            Some(&first.to_variant()),
        );
    }
    shell
        .app
        .send_notification(Some(&format!("urls-{id}")), &notification);
}

fn count(n: usize) -> String {
    if n == 1 {
        "1 item".to_owned()
    } else {
        format!("{n} items")
    }
}
