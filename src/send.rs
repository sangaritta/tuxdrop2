//! The send window. It holds the radio while it looks for nearby devices and
//! while the files go out, then releases it so Wi-Fi comes back. The device
//! list updates live; the search gives up after `SEARCH_SECONDS`.

use std::cell::RefCell;
use std::ffi::OsString;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::Duration;

use gtk4::prelude::*;
use gtk4::{gio, glib};
use libadwaita as adw;
use libadwaita::prelude::*;

use crate::nearby::{Nearby, Seen};
use crate::owly::{self, Device, Event, Handle, Message};
use crate::radio::{self, Lease, SEARCH_SECONDS, SEND_SECONDS};
use crate::Shell;

/// How long one round of the search lasts.
const ROUND_SECONDS: u64 = 10;
/// Keeps a browse that exits at once from being restarted in a tight loop.
const ROUND_PAUSE: Duration = Duration::from_millis(500);

const EMPTY_SEARCHING: &str =
    "No devices yet. On the other device, open AirDrop and choose \u{201C}Everyone for 10 Minutes\u{201D}.";

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Idle,
    Scanning,
    Sending,
}

struct State {
    /// Identifies the child process whose messages we still accept.
    gen: u64,
    mode: Mode,
    child: Option<Handle>,
    lease: Option<Lease>,
    devices: Nearby,
    /// Identifies the current search, so an old one's timer does nothing.
    search: u64,
    /// The current search has not been stopped or timed out.
    searching: bool,
    target: Option<Device>,
    /// A terminal result (delivered, declined, failed) has been shown.
    finished: bool,
    cancelled: bool,
    closed: bool,
}

struct Window {
    shell: Rc<Shell>,
    files: Vec<PathBuf>,
    win: adw::Window,
    stack: gtk4::Stack,
    list: gtk4::ListBox,
    summary: gtk4::Label,
    searching: gtk4::Box,
    empty: gtk4::Label,
    refresh: gtk4::Button,
    sending_title: gtk4::Label,
    progress: gtk4::ProgressBar,
    done: adw::StatusPage,
    state: RefCell<State>,
}

/// Opens a send window for `files`. Works from the file manager or from the
/// main window.
pub fn present(shell: &Rc<Shell>, files: Vec<PathBuf>) {
    if files.is_empty() {
        return;
    }
    let ui = build(shell, files);
    ui.win.present();
    if shell.send_json {
        ui.scan();
    } else {
        ui.show_result(
            "dialog-error-symbolic",
            "Sending needs a newer owly",
            "This owly build has no JSON output for `owly send`. Set OWLY_BIN to the patched binary and try again.",
        );
    }
}

fn build(shell: &Rc<Shell>, files: Vec<PathBuf>) -> Rc<Window> {
    let win = adw::Window::builder()
        .application(&shell.app)
        .title("Send with TuxDrop2")
        .default_width(420)
        .default_height(520)
        .build();

    let header = adw::HeaderBar::new();
    let refresh = gtk4::Button::from_icon_name("view-refresh-symbolic");
    refresh.set_tooltip_text(Some("Search again"));
    header.pack_end(&refresh);

    // Devices page
    let summary = gtk4::Label::new(None);
    summary.add_css_class("dim-label");
    summary.set_wrap(true);
    summary.set_justify(gtk4::Justification::Center);

    let spinner = gtk4::Spinner::new();
    spinner.start();
    let searching_label = gtk4::Label::new(Some("Looking for nearby devices…"));
    let searching = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
    searching.set_halign(gtk4::Align::Center);
    searching.append(&spinner);
    searching.append(&searching_label);

    let list = gtk4::ListBox::new();
    list.add_css_class("boxed-list");
    list.set_selection_mode(gtk4::SelectionMode::None);

    let empty = gtk4::Label::new(None);
    empty.add_css_class("dim-label");
    empty.set_wrap(true);
    empty.set_justify(gtk4::Justification::Center);
    empty.set_visible(false);

    let devices_page = gtk4::Box::new(gtk4::Orientation::Vertical, 18);
    devices_page.set_margin_top(18);
    devices_page.set_margin_bottom(18);
    devices_page.set_margin_start(18);
    devices_page.set_margin_end(18);
    devices_page.append(&summary);
    devices_page.append(&searching);
    devices_page.append(&list);
    devices_page.append(&empty);

    let clamp = adw::Clamp::builder()
        .maximum_size(480)
        .child(&devices_page)
        .build();
    let scroller = gtk4::ScrolledWindow::builder()
        .hscrollbar_policy(gtk4::PolicyType::Never)
        .vexpand(true)
        .child(&clamp)
        .build();

    // Sending page
    let sending_title = gtk4::Label::new(None);
    sending_title.add_css_class("title-2");
    sending_title.set_wrap(true);
    sending_title.set_justify(gtk4::Justification::Center);
    let progress = gtk4::ProgressBar::new();
    progress.set_width_request(280);
    let cancel = gtk4::Button::with_label("Cancel");
    cancel.add_css_class("pill");
    let sending_page = gtk4::Box::new(gtk4::Orientation::Vertical, 18);
    sending_page.set_halign(gtk4::Align::Center);
    sending_page.set_valign(gtk4::Align::Center);
    sending_page.set_vexpand(true);
    sending_page.set_margin_start(24);
    sending_page.set_margin_end(24);
    sending_page.append(&sending_title);
    sending_page.append(&progress);
    sending_page.append(&cancel);

    // Result page
    let again = gtk4::Button::with_label("Send to Another Device");
    again.add_css_class("pill");
    let close = gtk4::Button::with_label("Close");
    close.add_css_class("suggested-action");
    close.add_css_class("pill");
    let actions = gtk4::Box::new(gtk4::Orientation::Vertical, 12);
    actions.append(&again);
    actions.append(&close);
    let done = adw::StatusPage::new();
    done.set_child(Some(&actions));

    let stack = gtk4::Stack::new();
    stack.set_transition_type(gtk4::StackTransitionType::Crossfade);
    stack.add_named(&scroller, Some("devices"));
    stack.add_named(&sending_page, Some("sending"));
    stack.add_named(&done, Some("done"));

    let toolbar = adw::ToolbarView::new();
    toolbar.add_top_bar(&header);
    toolbar.set_content(Some(&stack));
    win.set_content(Some(&toolbar));

    let ui = Rc::new(Window {
        shell: shell.clone(),
        files,
        win: win.clone(),
        stack,
        list,
        summary,
        searching,
        empty,
        refresh: refresh.clone(),
        sending_title,
        progress,
        done,
        state: RefCell::new(State {
            gen: 0,
            mode: Mode::Idle,
            child: None,
            lease: None,
            devices: Nearby::default(),
            search: 0,
            searching: false,
            target: None,
            finished: false,
            cancelled: false,
            closed: false,
        }),
    });

    ui.summary.set_label(&describe_files(&ui.files));

    {
        let ui = ui.clone();
        refresh.connect_clicked(move |_| ui.scan());
    }
    {
        let ui = ui.clone();
        ui.list.clone().connect_row_activated(move |_, row| {
            let Ok(index) = usize::try_from(row.index()) else {
                return;
            };
            let device = ui.state.borrow().devices.get(index).cloned();
            if let Some(device) = device {
                ui.send_to(device);
            }
        });
    }
    {
        let ui = ui.clone();
        cancel.connect_clicked(move |_| ui.cancel());
    }
    {
        let ui = ui.clone();
        again.connect_clicked(move |_| ui.scan());
    }
    {
        let win = win.clone();
        close.connect_clicked(move |_| win.close());
    }
    {
        let ui = ui.clone();
        win.connect_close_request(move |_| {
            ui.close();
            glib::Propagation::Proceed
        });
    }

    ui
}

impl Window {
    /// Starts a new search with an empty list. It runs round after round until
    /// a device is picked, the window closes, or `SEARCH_SECONDS` pass.
    fn scan(self: &Rc<Self>) {
        self.stack.set_visible_child_name("devices");
        self.refresh.set_sensitive(false);
        self.searching.set_visible(true);
        self.empty.set_visible(false);
        self.summary.set_label(&describe_files(&self.files));
        self.clear_devices();

        let search = {
            let mut st = self.state.borrow_mut();
            st.search += 1;
            st.searching = true;
            st.search
        };
        let this = self.clone();
        glib::timeout_add_seconds_local_once(SEARCH_SECONDS, move || this.time_out(search));
        self.round(search);
    }

    fn is_searching(&self, search: u64) -> bool {
        let st = self.state.borrow();
        st.searching && st.search == search && !st.closed
    }

    /// One `owly browse` run, turning the radio on first if needed.
    fn round(self: &Rc<Self>, search: u64) {
        let this = self.clone();
        glib::spawn_future_local(async move {
            if !this.is_searching(search) {
                return;
            }
            // A lease outlives the radio when its time limit runs out.
            let needs_radio =
                this.state.borrow().lease.is_none() || this.shell.radio.state() != radio::State::Up;
            if needs_radio {
                let radio = this.shell.radio.clone();
                match radio.acquire(SEND_SECONDS).await {
                    Ok(lease) => {
                        // The window may have closed or timed out meanwhile.
                        if !this.is_searching(search) {
                            return;
                        }
                        this.state.borrow_mut().lease = Some(lease);
                    }
                    Err(err) => {
                        if this.is_searching(search) {
                            this.state.borrow_mut().searching = false;
                            this.show_result(
                                "dialog-error-symbolic",
                                "Couldn't turn on the radio",
                                &err,
                            );
                        }
                        return;
                    }
                }
            }
            let ble = this.shell.settings.borrow().ble;
            if let Err(err) = this.spawn(&owly::browse_args(ROUND_SECONDS, ble), Mode::Scanning) {
                this.search_failed(&err);
            }
        });
    }

    /// Drops the devices that went quiet and goes again.
    fn round_ended(self: &Rc<Self>) {
        let (gone, empty, search) = {
            let mut st = self.state.borrow_mut();
            let gone = st.devices.end_round();
            (gone, st.devices.is_empty(), st.search)
        };
        for row in gone {
            if let Some(row) = i32::try_from(row)
                .ok()
                .and_then(|row| self.list.row_at_index(row))
            {
                self.list.remove(&row);
            }
        }
        self.empty.set_label(EMPTY_SEARCHING);
        self.empty.set_visible(empty);
        let this = self.clone();
        glib::timeout_add_local_once(ROUND_PAUSE, move || this.round(search));
    }

    fn search_failed(self: &Rc<Self>, reason: &str) {
        let lease = self.stop_searching();
        drop(lease);
        self.show_result("dialog-error-symbolic", "Couldn't search", reason);
    }

    /// Ends the search and hands back the radio hold for the caller to drop.
    fn stop_searching(&self) -> Option<Lease> {
        let mut st = self.state.borrow_mut();
        st.searching = false;
        if st.mode == Mode::Scanning {
            st.mode = Mode::Idle;
            // The child's remaining messages are stale now.
            st.gen += 1;
            if let Some(child) = st.child.take() {
                let _ = child.terminate();
            }
        }
        st.lease.take()
    }

    /// Gives the radio back after a long search, so a forgotten window doesn't
    /// keep Wi-Fi off. The list goes too: its devices can't be reached now.
    fn time_out(&self, search: u64) {
        // Once a device is picked the search is over and this does nothing.
        if !self.is_searching(search) || self.state.borrow().mode == Mode::Sending {
            return;
        }
        let lease = self.stop_searching();
        drop(lease);
        self.clear_devices();
        self.searching.set_visible(false);
        self.refresh.set_sensitive(true);
        self.empty.set_label(&format!(
            "Stopped searching after {} minutes. Press \u{21BB} to search again.",
            SEARCH_SECONDS / 60
        ));
        self.empty.set_visible(true);
    }

    fn send_to(self: &Rc<Self>, device: Device) {
        let ble = self.shell.settings.borrow().ble;
        let args = owly::send_args(&device.id, &self.files, ble);
        {
            let mut st = self.state.borrow_mut();
            st.searching = false;
            st.target = Some(device.clone());
            st.finished = false;
            st.cancelled = false;
        }
        self.sending_title
            .set_label(&format!("Sending to {}", device.name));
        self.progress.set_fraction(0.0);
        self.stack.set_visible_child_name("sending");
        if let Err(err) = self.spawn(&args, Mode::Sending) {
            self.finish_failed(&err);
        }
    }

    fn cancel(&self) {
        let mut st = self.state.borrow_mut();
        st.cancelled = true;
        if let Some(child) = st.child.as_ref() {
            let _ = child.terminate();
        }
    }

    /// Starts `owly` with `args`, replacing any child still running. Messages
    /// from the replaced child are ignored.
    fn spawn(self: &Rc<Self>, args: &[OsString], mode: Mode) -> Result<(), String> {
        let (handle, rx) = owly::spawn_with(&self.shell.bin, args)
            .map_err(|err| format!("Couldn't start owly: {err}"))?;
        let gen = {
            let mut st = self.state.borrow_mut();
            if let Some(old) = st.child.take() {
                let _ = old.terminate();
            }
            st.gen += 1;
            st.mode = mode;
            st.child = Some(handle);
            st.gen
        };
        let this = self.clone();
        glib::spawn_future_local(async move {
            while let Ok(msg) = rx.recv().await {
                if this.state.borrow().gen != gen {
                    break;
                }
                this.on_message(msg);
            }
        });
        Ok(())
    }

    fn on_message(self: &Rc<Self>, msg: Message) {
        match msg {
            Message::Event(Event::Receiver(device)) => self.add_device(device),
            Message::Event(Event::Accepted) => {
                let name = self.target_name();
                self.sending_title
                    .set_label(&format!("Waiting for {name} to accept…"));
            }
            Message::Event(Event::Progress { sent, total }) => {
                let fraction = sent as f64 / total.max(1) as f64;
                self.progress.set_fraction(fraction.clamp(0.0, 1.0));
                let name = self.target_name();
                self.sending_title.set_label(&format!("Sending to {name}"));
            }
            Message::Event(Event::Delivered) => {
                let name = self.target_name();
                self.finish(
                    "emblem-ok-symbolic",
                    &format!("Sent to {name}"),
                    &describe_files(&self.files),
                );
            }
            Message::Event(Event::Declined) => {
                let name = self.target_name();
                self.finish(
                    "action-unavailable-symbolic",
                    &format!("{name} declined"),
                    "Nothing was sent. You can try again or pick another device.",
                );
            }
            Message::Event(Event::Failed { reason, .. }) => self.finish_failed(&reason),
            Message::Event(_) => {}
            Message::Malformed(line) | Message::Diagnostic(line) => {
                eprintln!("owly: {line}");
            }
            Message::Exited(code) => self.on_exit(code),
        }
    }

    fn on_exit(self: &Rc<Self>, code: Option<i32>) {
        let (mode, cancelled, finished) = {
            let mut st = self.state.borrow_mut();
            let snapshot = (st.mode, st.cancelled, st.finished);
            st.child = None;
            st.mode = Mode::Idle;
            snapshot
        };
        match mode {
            Mode::Scanning if code == Some(0) => self.round_ended(),
            Mode::Scanning => {
                let status = code.map_or("was killed".to_owned(), |c| format!("status {c}"));
                self.search_failed(&format!("owly stopped unexpectedly ({status})."));
            }
            Mode::Sending if !finished => {
                if cancelled {
                    self.finish(
                        "process-stop-symbolic",
                        "Sending cancelled",
                        "Nothing more was sent.",
                    );
                } else {
                    let status = code.map_or("was killed".to_owned(), |c| format!("status {c}"));
                    self.finish_failed(&format!("owly stopped unexpectedly ({status})."));
                }
            }
            _ => {}
        }
    }

    fn add_device(self: &Rc<Self>, device: Device) {
        let name = device.name.clone();
        let seen = self.state.borrow_mut().devices.saw(device);
        if let Seen::Known(row) = seen {
            let row = i32::try_from(row)
                .ok()
                .and_then(|row| self.list.row_at_index(row))
                .and_downcast::<adw::ActionRow>();
            if let Some(row) = row {
                row.set_title(&name);
            }
            return;
        }
        let icon = if name.contains("iPhone") || name.contains("iPad") {
            "phone-symbolic"
        } else {
            "computer-symbolic"
        };
        let row = adw::ActionRow::builder()
            .title(&name)
            .subtitle("Send here")
            .activatable(true)
            .build();
        row.add_prefix(&gtk4::Image::from_icon_name(icon));
        row.add_suffix(&gtk4::Image::from_icon_name("go-next-symbolic"));
        self.list.append(&row);
        self.empty.set_visible(false);
    }

    fn clear_devices(&self) {
        while let Some(row) = self.list.row_at_index(0) {
            self.list.remove(&row);
        }
        self.state.borrow_mut().devices.clear();
    }

    fn target_name(&self) -> String {
        self.state
            .borrow()
            .target
            .as_ref()
            .map_or_else(|| "device".to_owned(), |d| d.name.clone())
    }

    fn finish(self: &Rc<Self>, icon: &str, title: &str, description: &str) {
        let lease = {
            let mut st = self.state.borrow_mut();
            st.finished = true;
            st.lease.take()
        };
        // Wi-Fi comes back as soon as nothing else holds the radio.
        drop(lease);
        self.show_result(icon, title, description);
    }

    fn finish_failed(self: &Rc<Self>, reason: &str) {
        self.finish("dialog-error-symbolic", "Couldn't send", reason);
    }

    fn show_result(&self, icon: &str, title: &str, description: &str) {
        self.done.set_icon_name(Some(icon));
        self.done.set_title(title);
        self.done.set_description(Some(description));
        self.stack.set_visible_child_name("done");
    }

    fn close(&self) {
        let (lease, child) = {
            let mut st = self.state.borrow_mut();
            st.closed = true;
            st.searching = false;
            st.mode = Mode::Idle;
            (st.lease.take(), st.child.take())
        };
        if let Some(child) = child {
            let _ = child.terminate();
        }
        drop(lease);
    }
}

fn describe_files(files: &[PathBuf]) -> String {
    let total: u64 = files
        .iter()
        .filter_map(|p| std::fs::metadata(p).ok())
        .map(|m| m.len())
        .sum();
    let count = if files.len() == 1 {
        "1 file".to_owned()
    } else {
        format!("{} files", files.len())
    };
    format!("{count} · {}", glib::format_size(total))
}

/// Used by main window to pick files with the portal-backed dialog.
pub fn files_from_model(model: &gio::ListModel) -> Vec<PathBuf> {
    (0..model.n_items())
        .filter_map(|i| model.item(i))
        .filter_map(|item| item.downcast::<gio::File>().ok())
        .filter_map(|file| file.path())
        .collect()
}
