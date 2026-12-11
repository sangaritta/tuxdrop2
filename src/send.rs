//! The send window. It holds the radio while it looks for nearby devices and
//! while the files go out, then releases it so Wi-Fi comes back.

use std::cell::RefCell;
use std::ffi::OsString;
use std::path::PathBuf;
use std::rc::Rc;

use gtk4::prelude::*;
use gtk4::{gio, glib};
use libadwaita as adw;
use libadwaita::prelude::*;

use crate::owly::{self, Device, Event, Handle, Message};
use crate::radio::{self, Lease, SEND_SECONDS};
use crate::Shell;

/// How long one device search lasts.
const SCAN_SECONDS: u64 = 10;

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
    devices: Vec<Device>,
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
        .title("Send with TuxDrop")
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

    let empty = gtk4::Label::new(Some(
        "No devices found. On the other device, open AirDrop and choose \u{201C}Everyone for 10 Minutes\u{201D}, then search again.",
    ));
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
            devices: Vec::new(),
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
    /// Gets the radio if needed, then searches for devices.
    fn scan(self: &Rc<Self>) {
        self.stack.set_visible_child_name("devices");
        self.refresh.set_sensitive(false);
        self.searching.set_visible(true);
        self.empty.set_visible(false);
        self.summary.set_label(&describe_files(&self.files));
        self.clear_devices();

        let this = self.clone();
        glib::spawn_future_local(async move {
            // A lease outlives the radio when its time limit runs out.
            let needs_radio =
                this.state.borrow().lease.is_none() || this.shell.radio.state() != radio::State::Up;
            if needs_radio {
                let radio = this.shell.radio.clone();
                match radio.acquire(SEND_SECONDS).await {
                    Ok(lease) => {
                        let mut st = this.state.borrow_mut();
                        if st.closed {
                            drop(lease);
                            return;
                        }
                        st.lease = Some(lease);
                    }
                    Err(err) => {
                        this.show_result(
                            "dialog-error-symbolic",
                            "Couldn't turn on the radio",
                            &err,
                        );
                        return;
                    }
                }
            }
            if this.state.borrow().closed {
                return;
            }
            let ble = this.shell.settings.borrow().ble;
            if let Err(err) = this.spawn(&owly::browse_args(SCAN_SECONDS, ble), Mode::Scanning) {
                this.show_result("dialog-error-symbolic", "Couldn't search", &err);
            }
        });
    }

    fn send_to(self: &Rc<Self>, device: Device) {
        let ble = self.shell.settings.borrow().ble;
        let args = owly::send_args(&device.id, &self.files, ble);
        {
            let mut st = self.state.borrow_mut();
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
            Mode::Scanning => {
                self.searching.set_visible(false);
                self.refresh.set_sensitive(true);
                let has_devices = !self.state.borrow().devices.is_empty();
                if !has_devices {
                    self.empty.set_visible(true);
                }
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
        if self
            .state
            .borrow()
            .devices
            .iter()
            .any(|known| known.id == device.id)
        {
            return;
        }
        let icon = if device.name.contains("iPhone") || device.name.contains("iPad") {
            "phone-symbolic"
        } else {
            "computer-symbolic"
        };
        let row = adw::ActionRow::builder()
            .title(&device.name)
            .subtitle("Send here")
            .activatable(true)
            .build();
        row.add_prefix(&gtk4::Image::from_icon_name(icon));
        row.add_suffix(&gtk4::Image::from_icon_name("go-next-symbolic"));
        self.list.append(&row);
        self.state.borrow_mut().devices.push(device);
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
