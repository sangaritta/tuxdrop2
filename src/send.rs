//! The send window. It looks for devices over LocalSend and AirDrop and lists
//! them live; the search gives up after `SEARCH_SECONDS`. For AirDrop it holds
//! the radio while searching and sending, then releases it so Wi-Fi comes
//! back. Where that would cut the only network, AirDrop waits for a button.

use std::cell::RefCell;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{Duration, Instant};

use gtk4::prelude::*;
use gtk4::{gio, glib};
use libadwaita as adw;
use libadwaita::prelude::*;

use crate::localsend::{Peer, Search, Sending, Transfer};
use crate::nearby::{Nearby, Seen};
use crate::network;
use crate::owly::{self, Device, Event, Handle, Message};
use crate::radio::{self, Lease, SEARCH_SECONDS, SEND_SECONDS};
use crate::Shell;

/// How long one round of the search lasts.
const ROUND_SECONDS: u64 = 10;
/// Keeps a browse that exits at once from being restarted in a tight loop.
const ROUND_PAUSE: Duration = Duration::from_millis(500);

/// A LocalSend device that has not answered for this long has left.
const PEER_TIMEOUT: Duration = Duration::from_secs(20);
const PEER_CHECK: Duration = Duration::from_secs(5);
/// How long to wait before suggesting what to do on the other device.
const HINT_AFTER_SECONDS: u32 = 4;

const HINT_BOTH: &str =
    "No devices yet. On the other device, open LocalSend, or open AirDrop and choose \u{201C}Everyone for 10 Minutes\u{201D}.";
const HINT_LOCALSEND: &str =
    "No devices yet. Open LocalSend on the other device, on the same network.";
const HINT_AIRDROP: &str =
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
    /// Devices found over AirDrop.
    devices: Nearby,
    /// Devices found over LocalSend, in the order of their rows.
    peers: Vec<(Peer, Instant)>,
    lan_search: Option<Search>,
    transfer: Option<Transfer>,
    /// Identifies the current search, so an old one's timer does nothing.
    search: u64,
    /// The AirDrop search has not been stopped or timed out.
    searching: bool,
    /// Enough time has passed to suggest what to do.
    hint: bool,
    /// Name of the device being sent to.
    target: Option<String>,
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
    lan_list: gtk4::ListBox,
    list_title: gtk4::Label,
    lan_title: gtk4::Label,
    air_note: gtk4::Label,
    air_button: gtk4::Button,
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
    ui.scan();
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

    let device_list = || {
        let list = gtk4::ListBox::new();
        list.add_css_class("boxed-list");
        list.set_selection_mode(gtk4::SelectionMode::None);
        list.set_visible(false);
        list
    };
    let list = device_list();
    let lan_list = device_list();
    let heading = |text| {
        let label = gtk4::Label::new(Some(text));
        label.add_css_class("heading");
        label.set_xalign(0.0);
        label.set_visible(false);
        label
    };
    let list_title = heading("AirDrop");
    let lan_title = heading("LocalSend");

    let air_note = gtk4::Label::new(None);
    air_note.add_css_class("dim-label");
    air_note.set_wrap(true);
    air_note.set_justify(gtk4::Justification::Center);
    air_note.set_visible(false);
    let air_button = gtk4::Button::with_label("Search with AirDrop");
    air_button.add_css_class("pill");
    air_button.set_halign(gtk4::Align::Center);
    air_button.set_visible(false);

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
    for (title, devices) in [(&lan_title, &lan_list), (&list_title, &list)] {
        let section = gtk4::Box::new(gtk4::Orientation::Vertical, 8);
        section.append(title);
        section.append(devices);
        devices_page.append(&section);
    }
    devices_page.append(&empty);
    devices_page.append(&air_note);
    devices_page.append(&air_button);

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
        lan_list,
        list_title,
        lan_title,
        air_note,
        air_button: air_button.clone(),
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
            peers: Vec::new(),
            lan_search: None,
            transfer: None,
            search: 0,
            searching: false,
            hint: false,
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
        ui.lan_list.clone().connect_row_activated(move |_, row| {
            let Ok(index) = usize::try_from(row.index()) else {
                return;
            };
            let peer = ui.state.borrow().peers.get(index).map(|(p, _)| p.clone());
            if let Some(peer) = peer {
                ui.send_lan(peer);
            }
        });
    }
    {
        let ui = ui.clone();
        air_button.connect_clicked(move |_| ui.search_airdrop_instead());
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
    /// Starts a new search with empty lists. It runs until a device is picked,
    /// the window closes, or `SEARCH_SECONDS` pass.
    fn scan(self: &Rc<Self>) {
        let lease = self.stop_searching();
        drop(lease);
        self.stack.set_visible_child_name("devices");
        self.refresh.set_sensitive(false);
        self.searching.set_visible(true);
        self.empty.set_visible(false);
        self.air_note.set_visible(false);
        self.air_button.set_visible(false);
        self.summary.set_label(&describe_files(&self.files));
        self.clear_devices();

        let search = {
            let mut st = self.state.borrow_mut();
            st.search += 1;
            st.hint = false;
            st.search
        };
        self.search_lan(search);
        if self.shell.airdrop && !self.shell.send_json {
            self.note("AirDrop sending needs a newer owly, one with `send --json`.");
        } else if self.shell.airdrop {
            if network::only_wifi() {
                self.note("AirDrop turns Wi-Fi off while it searches and sends.");
                self.air_button.set_visible(true);
            } else {
                self.search_airdrop(search);
            }
        }

        let this = self.clone();
        glib::timeout_add_seconds_local_once(SEARCH_SECONDS, move || this.time_out(search));
        let this = self.clone();
        glib::timeout_add_seconds_local_once(HINT_AFTER_SECONDS, move || {
            if this.state.borrow().search == search {
                this.state.borrow_mut().hint = true;
                this.update_lists();
            }
        });
    }

    fn note(&self, text: &str) {
        self.air_note.set_label(text);
        self.air_note.set_visible(true);
    }

    fn search_airdrop(self: &Rc<Self>, search: u64) {
        self.state.borrow_mut().searching = true;
        self.round(search);
    }

    /// The button shown when AirDrop would take the only network away. The
    /// LocalSend devices go, as they are about to be out of reach.
    fn search_airdrop_instead(self: &Rc<Self>) {
        let (lan_search, search) = {
            let mut st = self.state.borrow_mut();
            st.peers.clear();
            (st.lan_search.take(), st.search)
        };
        drop(lan_search);
        remove_rows(&self.lan_list);
        self.air_button.set_visible(false);
        self.air_note.set_visible(false);
        self.searching.set_visible(true);
        self.update_lists();
        self.search_airdrop(search);
    }

    fn search_lan(self: &Rc<Self>, search: u64) {
        let Some(localsend) = self.shell.localsend.get() else {
            return;
        };
        let (handle, peers) = match localsend.search() {
            Ok(started) => started,
            Err(err) => {
                eprintln!("tuxdrop2: LocalSend search: {err}");
                return;
            }
        };
        self.state.borrow_mut().lan_search = Some(handle);

        // The channel closes when the search is dropped.
        let this = self.clone();
        glib::spawn_future_local(async move {
            while let Ok(peer) = peers.recv().await {
                let current = {
                    let st = this.state.borrow();
                    st.search == search && st.lan_search.is_some()
                };
                if !current {
                    break;
                }
                this.add_peer(peer);
            }
        });

        let this = self.clone();
        glib::timeout_add_local(PEER_CHECK, move || {
            {
                let st = this.state.borrow();
                if st.search != search || st.lan_search.is_none() {
                    return glib::ControlFlow::Break;
                }
            }
            this.drop_quiet_peers();
            glib::ControlFlow::Continue
        });
    }

    fn add_peer(&self, peer: Peer) {
        let known = {
            let mut st = self.state.borrow_mut();
            let at = st
                .peers
                .iter()
                .position(|(p, _)| p.fingerprint == peer.fingerprint);
            match at {
                Some(at) => st.peers[at] = (peer.clone(), Instant::now()),
                None => st.peers.push((peer.clone(), Instant::now())),
            }
            at
        };
        if let Some(at) = known {
            let row = i32::try_from(at)
                .ok()
                .and_then(|at| self.lan_list.row_at_index(at))
                .and_downcast::<adw::ActionRow>();
            if let Some(row) = row {
                row.set_title(&glib::markup_escape_text(&peer.name));
            }
            return;
        }
        let phone = peer.device_type.as_deref() == Some("mobile");
        let icon = if phone {
            "phone-symbolic"
        } else {
            "computer-symbolic"
        };
        append_device(&self.lan_list, &peer.name, &peer.ip.to_string(), icon);
        self.update_lists();
    }

    fn drop_quiet_peers(&self) {
        let gone: Vec<usize> = {
            let mut st = self.state.borrow_mut();
            let gone: Vec<usize> = st
                .peers
                .iter()
                .enumerate()
                .rev()
                .filter(|(_, (_, seen))| seen.elapsed() > PEER_TIMEOUT)
                .map(|(at, _)| at)
                .collect();
            for &at in &gone {
                st.peers.remove(at);
            }
            gone
        };
        for at in gone {
            if let Some(row) = i32::try_from(at)
                .ok()
                .and_then(|at| self.lan_list.row_at_index(at))
            {
                self.lan_list.remove(&row);
            }
        }
        self.update_lists();
    }

    /// Shows the sections that have devices, or the hint when none do.
    fn update_lists(&self) {
        let (lan, air, hint, lan_on, air_on) = {
            let st = self.state.borrow();
            (
                !st.peers.is_empty(),
                !st.devices.is_empty(),
                st.hint,
                st.lan_search.is_some(),
                st.searching,
            )
        };
        self.lan_title.set_visible(lan);
        self.lan_list.set_visible(lan);
        self.list_title.set_visible(air);
        self.list.set_visible(air);
        self.empty.set_label(match (lan_on, air_on) {
            (true, true) => HINT_BOTH,
            (false, true) => HINT_AIRDROP,
            _ => HINT_LOCALSEND,
        });
        self.empty
            .set_visible(hint && !lan && !air && (lan_on || air_on));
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
                            this.airdrop_failed("Couldn't turn on the radio", &err);
                        }
                        return;
                    }
                }
            }
            let ble = this.shell.settings.borrow().ble;
            if let Err(err) = this.spawn(&owly::browse_args(ROUND_SECONDS, ble), Mode::Scanning) {
                this.airdrop_failed("Couldn't search", &err);
            }
        });
    }

    /// Drops the devices that went quiet and goes again.
    fn round_ended(self: &Rc<Self>) {
        let (gone, search) = {
            let mut st = self.state.borrow_mut();
            let gone = st.devices.end_round();
            st.hint = true;
            (gone, st.search)
        };
        for row in gone {
            if let Some(row) = i32::try_from(row)
                .ok()
                .and_then(|row| self.list.row_at_index(row))
            {
                self.list.remove(&row);
            }
        }
        self.update_lists();
        let this = self.clone();
        glib::timeout_add_local_once(ROUND_PAUSE, move || this.round(search));
    }

    /// With LocalSend still usable, an AirDrop failure is only a note.
    fn airdrop_failed(self: &Rc<Self>, title: &str, reason: &str) {
        let (lease, lan_search, search) = {
            let mut st = self.state.borrow_mut();
            st.searching = false;
            st.mode = Mode::Idle;
            st.devices.clear();
            (st.lease.take(), st.lan_search.is_some(), st.search)
        };
        drop(lease);
        remove_rows(&self.list);
        if self.shell.localsend.get().is_none() {
            self.show_result("dialog-error-symbolic", title, reason);
            return;
        }
        if !lan_search {
            self.search_lan(search);
        }
        self.note(&format!("{title} with AirDrop: {reason}"));
        self.air_button.set_visible(true);
        self.update_lists();
    }

    /// Ends both searches and hands back the radio hold for the caller to drop.
    fn stop_searching(&self) -> Option<Lease> {
        let (lan_search, lease) = {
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
            (st.lan_search.take(), st.lease.take())
        };
        drop(lan_search);
        lease
    }

    /// Gives the radio back after a long search, so a forgotten window doesn't
    /// keep Wi-Fi off. The lists go too: their devices can't be reached now.
    fn time_out(&self, search: u64) {
        // Once a device is picked the search is over and this does nothing.
        let over = {
            let st = self.state.borrow();
            st.search != search
                || st.closed
                || st.mode == Mode::Sending
                || !(st.searching || st.lan_search.is_some())
        };
        if over {
            return;
        }
        let lease = self.stop_searching();
        drop(lease);
        self.clear_devices();
        self.searching.set_visible(false);
        self.air_note.set_visible(false);
        self.air_button.set_visible(false);
        self.refresh.set_sensitive(true);
        self.empty.set_label(&format!(
            "Stopped searching after {} minutes. Press \u{21BB} to search again.",
            SEARCH_SECONDS / 60
        ));
        self.empty.set_visible(true);
    }

    fn show_sending(&self, name: &str) {
        {
            let mut st = self.state.borrow_mut();
            st.target = Some(name.to_owned());
            st.finished = false;
            st.cancelled = false;
        }
        self.sending_title.set_label(&format!("Sending to {name}"));
        self.progress.set_fraction(0.0);
        self.stack.set_visible_child_name("sending");
    }

    fn send_to(self: &Rc<Self>, device: Device) {
        let ble = self.shell.settings.borrow().ble;
        let args = owly::send_args(&device.id, &self.files, ble);
        let lan_search = {
            let mut st = self.state.borrow_mut();
            st.searching = false;
            st.lan_search.take()
        };
        drop(lan_search);
        self.show_sending(&device.name);
        if let Err(err) = self.spawn(&args, Mode::Sending) {
            self.finish_failed(&err);
        }
    }

    fn send_lan(self: &Rc<Self>, peer: Peer) {
        let Some(localsend) = self.shell.localsend.get() else {
            return;
        };
        // Also gives Wi-Fi back if AirDrop had it.
        let lease = self.stop_searching();
        drop(lease);
        self.show_sending(&peer.name);
        let (transfer, events) = localsend.send(peer, self.files.clone());
        let gen = {
            let mut st = self.state.borrow_mut();
            st.gen += 1;
            st.mode = Mode::Sending;
            st.transfer = Some(transfer);
            st.gen
        };
        let this = self.clone();
        glib::spawn_future_local(async move {
            while let Ok(event) = events.recv().await {
                if this.state.borrow().gen != gen {
                    break;
                }
                this.on_sending(event);
            }
        });
    }

    fn on_sending(self: &Rc<Self>, event: Sending) {
        match event {
            Sending::Waiting => self.on_message(Message::Event(Event::Accepted)),
            Sending::Progress { sent, total } => {
                self.on_message(Message::Event(Event::Progress { sent, total }));
            }
            Sending::Delivered => self.on_message(Message::Event(Event::Delivered)),
            Sending::Declined => self.on_message(Message::Event(Event::Declined)),
            Sending::Failed(reason) => self.finish_failed(&reason),
        }
    }

    fn cancel(self: &Rc<Self>) {
        let transfer = self.state.borrow_mut().transfer.take();
        if let Some(transfer) = transfer {
            // Dropping it tells the other device.
            drop(transfer);
            self.state.borrow_mut().gen += 1;
            self.finish(
                "process-stop-symbolic",
                "Sending cancelled",
                "Nothing more was sent.",
            );
            return;
        }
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
                self.airdrop_failed(
                    "Couldn't search",
                    &format!("owly stopped unexpectedly ({status})."),
                );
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
                row.set_title(&glib::markup_escape_text(&name));
            }
            return;
        }
        let icon = if name.contains("iPhone") || name.contains("iPad") {
            "phone-symbolic"
        } else {
            "computer-symbolic"
        };
        append_device(&self.list, &name, "Send here", icon);
        self.update_lists();
    }

    fn clear_devices(&self) {
        remove_rows(&self.list);
        remove_rows(&self.lan_list);
        {
            let mut st = self.state.borrow_mut();
            st.devices.clear();
            st.peers.clear();
        }
        self.update_lists();
    }

    fn target_name(&self) -> String {
        self.state
            .borrow()
            .target
            .clone()
            .unwrap_or_else(|| "device".to_owned())
    }

    fn finish(self: &Rc<Self>, icon: &str, title: &str, description: &str) {
        let lease = {
            let mut st = self.state.borrow_mut();
            st.finished = true;
            st.transfer = None;
            if st.child.is_none() {
                st.mode = Mode::Idle;
            }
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
        let (lease, child, lan_search, transfer) = {
            let mut st = self.state.borrow_mut();
            st.closed = true;
            st.searching = false;
            st.mode = Mode::Idle;
            (
                st.lease.take(),
                st.child.take(),
                st.lan_search.take(),
                st.transfer.take(),
            )
        };
        drop(lan_search);
        drop(transfer);
        if let Some(child) = child {
            let _ = child.terminate();
        }
        drop(lease);
    }
}

/// Titles are markup, and names come from other devices.
fn append_device(list: &gtk4::ListBox, name: &str, detail: &str, icon: &str) {
    let row = adw::ActionRow::builder()
        .title(glib::markup_escape_text(name))
        .subtitle(detail)
        .activatable(true)
        .build();
    row.add_prefix(&gtk4::Image::from_icon_name(icon));
    row.add_suffix(&gtk4::Image::from_icon_name("go-next-symbolic"));
    list.append(&row);
}

fn remove_rows(list: &gtk4::ListBox) {
    while let Some(row) = list.row_at_index(0) {
        list.remove(&row);
    }
}

/// How many files will go out and their size, looking inside folders.
fn tally(path: &Path, chosen: bool) -> (usize, u64) {
    // Links found inside a folder are not sent, so they are not counted either.
    if !chosen && path.is_symlink() {
        return (0, 0);
    }
    if path.is_dir() {
        return std::fs::read_dir(path)
            .into_iter()
            .flatten()
            .flatten()
            .map(|entry| tally(&entry.path(), false))
            .fold((0, 0), |(n, size), (m, more)| (n + m, size + more));
    }
    (1, std::fs::metadata(path).map_or(0, |m| m.len()))
}

fn describe_files(files: &[PathBuf]) -> String {
    let (count, total) = files
        .iter()
        .map(|path| tally(path, true))
        .fold((0, 0), |(n, size), (m, more)| (n + m, size + more));
    let count = if count == 1 {
        "1 file".to_owned()
    } else {
        format!("{count} files")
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_the_files_inside_folders() {
        let dir = std::env::temp_dir().join(format!("tuxdrop2-tally-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("inner")).unwrap();
        std::fs::write(dir.join("a"), "12345").unwrap();
        std::fs::write(dir.join("inner/b"), "123").unwrap();
        std::os::unix::fs::symlink(dir.join("a"), dir.join("inner/link")).unwrap();

        assert_eq!(tally(&dir, true), (2, 8));
        std::fs::remove_dir_all(dir).unwrap();
    }
}
