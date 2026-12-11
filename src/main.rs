//! TuxDrop2: a native front end for owly's AirDrop-compatible sending and
//! receiving. Right-click in the file manager, or drop files on the window.

mod lan;
mod localsend;
mod nearby;
mod network;
mod owly;
mod radio;
mod receive;
mod send;
mod settings;
mod tray;

use std::cell::{OnceCell, RefCell};
use std::path::PathBuf;
use std::rc::Rc;

use gtk4::prelude::*;
use gtk4::{gdk, gio, glib};
use libadwaita as adw;
use libadwaita::prelude::*;

use crate::localsend::LocalSend;
use crate::radio::Radio;
use crate::settings::Settings;

const APP_ID: &str = "io.github.sangaritta.TuxDrop2";

/// State shared by every window and callback. Lives on the main thread only.
pub struct Shell {
    pub app: adw::Application,
    pub radio: Radio,
    pub bin: PathBuf,
    /// Whether there is an owly to run, and so AirDrop. LocalSend needs none.
    pub airdrop: bool,
    /// False when the owly binary lacks `send --json`.
    pub send_json: bool,
    pub settings: RefCell<Settings>,
    pub receive: receive::Slot,
    /// Set in the instance that stays running.
    pub localsend: OnceCell<LocalSend>,
    /// While LocalSend receiving is on, the app keeps running.
    pub lan_hold: RefCell<Option<gio::ApplicationHoldGuard>>,
    main_window: RefCell<Option<adw::ApplicationWindow>>,
    toasts: RefCell<Option<adw::ToastOverlay>>,
    /// Keeps the tray icon alive. Dropping the handle removes the icon.
    tray: RefCell<Option<ksni::blocking::Handle<tray::Tray>>>,
    /// While the tray shows, the app keeps running with no window open.
    hold: RefCell<Option<gio::ApplicationHoldGuard>>,
}

impl Shell {
    fn new(app: &adw::Application) -> Rc<Self> {
        let bin = owly::binary();
        let airdrop = owly::installed(&bin) && owly::daemon_installed();
        let send_json = owly::send_supports_json(&bin);
        let radio_app = app.clone();
        let radio = Radio::new(bin.clone(), move |reason| {
            let notification = gio::Notification::new("Owly radio stopped");
            notification.set_body(Some(&reason));
            radio_app.send_notification(Some("radio-down"), &notification);
            radio_app.activate_action("radio-down", None);
        });
        Rc::new(Self {
            app: app.clone(),
            radio,
            bin,
            airdrop,
            send_json,
            settings: RefCell::new(Settings::load()),
            receive: receive::Slot::default(),
            localsend: OnceCell::new(),
            lan_hold: RefCell::new(None),
            main_window: RefCell::new(None),
            toasts: RefCell::new(None),
            tray: RefCell::new(None),
            hold: RefCell::new(None),
        })
    }

    /// Posts a desktop notification with the given id, replacing any earlier one.
    pub fn notify(&self, id: &str, title: &str, body: &str) {
        let notification = gio::Notification::new(title);
        notification.set_body(Some(body));
        self.app.send_notification(Some(id), &notification);
    }

    fn toast(&self, text: &str) {
        if let Some(overlay) = self.toasts.borrow().as_ref() {
            overlay.add_toast(adw::Toast::new(text));
        }
    }

    fn save_settings(&self) {
        if let Err(err) = self.settings.borrow().save() {
            self.toast(&format!("Couldn't save settings: {err}"));
        }
    }
}

fn main() -> glib::ExitCode {
    let app = adw::Application::builder()
        .application_id(APP_ID)
        .flags(gio::ApplicationFlags::HANDLES_OPEN)
        .build();
    let shell = Shell::new(&app);
    register_actions(&shell);

    {
        let shell = shell.clone();
        app.connect_startup(move |_| {
            start_tray(&shell);
            lan::start(&shell);
        });
    }
    {
        let shell = shell.clone();
        app.connect_activate(move |_| {
            show_main(&shell);
        });
    }
    {
        let shell = shell.clone();
        app.connect_open(move |_, files, _| {
            let paths: Vec<PathBuf> = files.iter().filter_map(|f| f.path()).collect();
            if paths.is_empty() {
                show_main(&shell);
            } else {
                send::present(&shell, paths);
            }
        });
    }
    {
        let shell = shell.clone();
        app.connect_shutdown(move |_| {
            receive::stop(&shell);
            shell.radio.stop_now();
        });
    }

    app.run()
}

/// Actions the notifications call. They are registered on the application so
/// that `app.*` names in notification buttons resolve.
fn register_actions(shell: &Rc<Shell>) {
    let app = &shell.app;

    let show = gio::SimpleAction::new("show", None);
    {
        let shell = shell.clone();
        show.connect_activate(move |_, _| {
            show_main(&shell);
        });
    }
    app.add_action(&show);

    // Without the radio a receive window is dead, so end it and reset the switch.
    let radio_down = gio::SimpleAction::new("radio-down", None);
    {
        let shell = shell.clone();
        radio_down.connect_activate(move |_, _| receive::stop(&shell));
    }
    app.add_action(&radio_down);

    for (name, accept) in [("transfer-accept", true), ("transfer-decline", false)] {
        let action = gio::SimpleAction::new(name, Some(glib::VariantTy::UINT64));
        let shell = shell.clone();
        action.connect_activate(move |_, param| {
            if let Some(id) = param.and_then(|p| p.get::<u64>()) {
                receive::answer(&shell, id, accept);
            }
        });
        app.add_action(&action);
    }

    for (name, accept) in [("lan-accept", true), ("lan-decline", false)] {
        let action = gio::SimpleAction::new(name, Some(glib::VariantTy::UINT64));
        let shell = shell.clone();
        action.connect_activate(move |_, param| {
            if let Some(id) = param.and_then(|p| p.get::<u64>()) {
                lan::answer(&shell, id, accept);
            }
        });
        app.add_action(&action);
    }

    for name in ["open-folder", "open-uri"] {
        let action = gio::SimpleAction::new(name, Some(glib::VariantTy::STRING));
        action.connect_activate(|_, param| {
            if let Some(uri) = param.and_then(|p| p.get::<String>()) {
                let launched =
                    gio::AppInfo::launch_default_for_uri(&uri, None::<&gio::AppLaunchContext>);
                if let Err(err) = launched {
                    eprintln!("tuxdrop2: couldn't open {uri}: {err}");
                }
            }
        });
        app.add_action(&action);
    }
}

/// Shows the main window, building it if needed, and returns it.
fn show_main(shell: &Rc<Shell>) -> adw::ApplicationWindow {
    if let Some(win) = shell.main_window.borrow().as_ref() {
        win.present();
        return win.clone();
    }
    let win = build_main(shell);
    *shell.main_window.borrow_mut() = Some(win.clone());
    win.present();
    win
}

/// Starts the tray icon and the loop that acts on its menu. With a tray up,
/// the app keeps running after its window closes. Without one (GNOME without
/// AppIndicator, say), it behaves as a plain window app.
fn start_tray(shell: &Rc<Shell>) {
    let (tx, rx) = async_channel::unbounded::<tray::Command>();
    let Some(handle) = tray::start(tx) else {
        return;
    };
    *shell.tray.borrow_mut() = Some(handle);
    *shell.hold.borrow_mut() = Some(shell.app.hold());

    let shell = shell.clone();
    glib::spawn_future_local(async move {
        while let Ok(command) = rx.recv().await {
            match command {
                tray::Command::Show => {
                    show_main(&shell);
                }
                tray::Command::SendFiles => {
                    let win = show_main(&shell);
                    pick_files(&shell, &win);
                }
                tray::Command::Quit => shell.app.quit(),
            }
        }
    });
}

/// Opens the file chooser and sends whatever the user picks.
fn pick_files(shell: &Rc<Shell>, win: &adw::ApplicationWindow) {
    let dialog = gtk4::FileDialog::builder()
        .title("Choose files to send")
        .modal(true)
        .build();
    let shell = shell.clone();
    dialog.open_multiple(Some(win), gio::Cancellable::NONE, move |result| {
        if let Ok(model) = result {
            let paths = send::files_from_model(&model);
            if !paths.is_empty() {
                send::present(&shell, paths);
            }
        }
    });
}

fn build_main(shell: &Rc<Shell>) -> adw::ApplicationWindow {
    let win = adw::ApplicationWindow::builder()
        .application(&shell.app)
        .title("TuxDrop2")
        .default_width(440)
        .default_height(720)
        .build();
    {
        // Forget the window when it closes, so the next "show" builds a new one.
        let shell = shell.clone();
        win.connect_close_request(move |_| {
            *shell.main_window.borrow_mut() = None;
            *shell.toasts.borrow_mut() = None;
            glib::Propagation::Proceed
        });
    }

    let header = adw::HeaderBar::new();
    let toolbar = adw::ToolbarView::new();
    toolbar.add_top_bar(&header);

    // Drop zone and file picker
    let drop_card = gtk4::Box::new(gtk4::Orientation::Vertical, 12);
    drop_card.add_css_class("card");
    drop_card.set_halign(gtk4::Align::Center);
    drop_card.set_size_request(340, 200);
    drop_card.set_margin_top(24);
    drop_card.set_margin_bottom(12);
    drop_card.set_margin_start(12);
    drop_card.set_margin_end(12);

    let icon = gtk4::Image::from_icon_name("document-send-symbolic");
    icon.set_pixel_size(64);
    icon.set_margin_top(18);
    let title = gtk4::Label::new(Some("Drop files to send"));
    title.add_css_class("title-2");
    let subtitle = gtk4::Label::new(Some("To a phone or computer nearby"));
    subtitle.add_css_class("dim-label");
    let choose = gtk4::Button::with_label("Choose Files…");
    choose.add_css_class("suggested-action");
    choose.add_css_class("pill");
    choose.set_margin_bottom(18);
    choose.set_halign(gtk4::Align::Center);
    drop_card.append(&icon);
    drop_card.append(&title);
    drop_card.append(&subtitle);
    drop_card.append(&choose);

    let drop = gtk4::DropTarget::new(gdk::FileList::static_type(), gdk::DragAction::COPY);
    {
        let shell = shell.clone();
        drop.connect_drop(move |_, value, _, _| match value.get::<gdk::FileList>() {
            Ok(list) => {
                let paths: Vec<PathBuf> = list.files().iter().filter_map(|f| f.path()).collect();
                if paths.is_empty() {
                    return false;
                }
                send::present(&shell, paths);
                true
            }
            Err(_) => false,
        });
    }
    drop_card.add_controller(drop);

    {
        let shell = shell.clone();
        let win = win.clone();
        choose.connect_clicked(move |_| pick_files(&shell, &win));
    }

    // Preferences
    let group = adw::PreferencesGroup::new();

    let lan_row = adw::SwitchRow::builder()
        .title("Receive with LocalSend")
        .subtitle("From phones and computers on this network. Wi-Fi stays on.")
        .active(shell.lan_hold.borrow().is_some())
        .sensitive(shell.localsend.get().is_some())
        .build();
    let receive_row = adw::SwitchRow::builder()
        .title("Receive over AirDrop")
        .subtitle("For 10 minutes. Wi-Fi is paused while this is on.")
        .visible(shell.airdrop)
        .build();
    let ble_row = adw::SwitchRow::builder()
        .title("Wake nearby devices over Bluetooth")
        .subtitle("Helps iPhones and Macs find you. Turn off if Bluetooth audio drops out.")
        .active(shell.settings.borrow().ble)
        .visible(shell.airdrop)
        .build();
    let dir_row = adw::ActionRow::builder()
        .title("Save received files to")
        .subtitle(shell.settings.borrow().download_dir.display().to_string())
        .build();
    let change = gtk4::Button::from_icon_name("folder-open-symbolic");
    change.set_tooltip_text(Some("Choose folder"));
    change.set_valign(gtk4::Align::Center);
    change.add_css_class("flat");
    dir_row.add_suffix(&change);
    dir_row.set_activatable_widget(Some(&change));
    group.add(&lan_row);
    group.add(&receive_row);
    group.add(&ble_row);
    group.add(&dir_row);
    // A Flatpak can't write the session's autostart folder.
    if !owly::sandboxed() {
        let login_row = adw::SwitchRow::builder()
            .title("Start at login")
            .subtitle("Waits in the tray, without opening a window")
            .active(settings::starts_at_login())
            .build();
        let shell = shell.clone();
        login_row.connect_active_notify(move |row| {
            if row.is_active() == settings::starts_at_login() {
                return;
            }
            if let Err(err) = settings::set_start_at_login(row.is_active()) {
                shell.toast(&format!("Couldn't change that: {err}"));
                row.set_active(settings::starts_at_login());
            }
        });
        group.add(&login_row);
    }

    let clamp = adw::Clamp::builder()
        .maximum_size(440)
        .child(&group)
        .margin_start(12)
        .margin_end(12)
        .margin_bottom(18)
        .build();

    let page = gtk4::Box::new(gtk4::Orientation::Vertical, 12);
    page.append(&drop_card);
    page.append(&clamp);

    let scroller = gtk4::ScrolledWindow::builder()
        .hscrollbar_policy(gtk4::PolicyType::Never)
        .child(&page)
        .vexpand(true)
        .build();
    let overlay = adw::ToastOverlay::new();
    overlay.set_child(Some(&scroller));
    *shell.toasts.borrow_mut() = Some(overlay.clone());
    toolbar.set_content(Some(&overlay));
    win.set_content(Some(&toolbar));

    if shell.airdrop && !shell.send_json {
        let toast = adw::Toast::new(
            "AirDrop sending needs owly with `send --json`. Set OWLY_BIN to that build.",
        );
        toast.set_timeout(0);
        overlay.add_toast(toast);
    }

    {
        // Receiving: the switch starts the receive window; when the window
        // ends for any reason, the switch turns itself off.
        let on_end_row = receive_row.clone();
        let on_end: Rc<dyn Fn()> = Rc::new(move || on_end_row.set_active(false));
        let shell = shell.clone();
        receive_row.connect_active_notify(move |row| {
            if row.is_active() {
                receive::start(&shell, on_end.clone());
            } else {
                receive::stop(&shell);
            }
        });
    }
    {
        let shell = shell.clone();
        lan_row.connect_active_notify(move |row| {
            let on = row.is_active();
            if let Err(err) = lan::set_receiving(&shell, on) {
                shell.toast(&err);
                row.set_active(false);
                return;
            }
            shell.settings.borrow_mut().localsend = on;
            shell.save_settings();
        });
    }
    {
        let shell = shell.clone();
        ble_row.connect_active_notify(move |row| {
            shell.settings.borrow_mut().ble = row.is_active();
            shell.save_settings();
        });
    }
    {
        let shell = shell.clone();
        let win = win.clone();
        let dir_row = dir_row.clone();
        change.connect_clicked(move |_| {
            let dialog = gtk4::FileDialog::builder()
                .title("Save received files to")
                .modal(true)
                .build();
            let shell = shell.clone();
            let dir_row = dir_row.clone();
            dialog.select_folder(Some(&win), gio::Cancellable::NONE, move |result| {
                let Ok(folder) = result else { return };
                let Some(path) = folder.path() else { return };
                dir_row.set_subtitle(&path.display().to_string());
                shell.settings.borrow_mut().download_dir = path;
                shell.save_settings();
                // Point LocalSend at the new folder.
                if shell.lan_hold.borrow().is_some() {
                    if let Err(err) = lan::set_receiving(&shell, true) {
                        shell.toast(&err);
                    }
                }
            });
        });
    }

    win
}
