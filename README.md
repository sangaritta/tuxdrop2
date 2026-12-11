# TuxDrop2

TuxDrop2 is a native GTK4 / libadwaita front end for
[owly](https://github.com/t4t5/owly), an AirDrop-compatible command-line tool
for Linux. It is a word game on "Linux" and "AirDrop".

- **Send:** right-click a file in Dolphin or Nautilus, pick from a live list of
  nearby devices (the search stops after 5 minutes), and
  watch the progress. You can also drop files on the window or use the tray menu.
- **Receive:** turn on "Receive from nearby devices". Each incoming transfer
  shows a desktop notification with Accept and Decline buttons.
- **Tray:** a tray icon on the panel (KDE Plasma shows it natively). Left-click
  opens the window. The app keeps running in the tray with no window open.

## Wi-Fi trade-off

Owly drives the Wi-Fi radio into AWDL mode to talk AirDrop. On some cards this
disconnects normal Wi-Fi while the radio is up. The Intel AX210 is one of them:
`owly doctor` reports exclusive mode for it. TuxDrop2 therefore holds the radio
only while it is sending or while the receive window is open. When it is idle,
Wi-Fi is available again. A send or receive window takes Wi-Fi down for as long
as it runs.

Bluetooth is only touched for the short advert that wakes Apple receivers. The
"Wake nearby iPhones over Bluetooth" setting turns that off.

## Requirements

- owly built with `owly send --json`. That flag is not in upstream owly yet; the
  patch is on the `owly-send-json` branch of
  [sangaritta/owly](https://github.com/sangaritta/owly/tree/owly-send-json).
  Build it and pass its path to the install script, which keeps a private copy
  in `~/.local/lib/tuxdrop2/owly`. The packaged `/usr/bin/owly` may not have the
  flag. `OWLY_BIN` overrides the choice.
- owlyd running, with its polkit rule, as owly's own README describes.
- GTK 4.14+, libadwaita 1.6+, and a D-Bus session bus.
- For the tray icon on GNOME, install the AppIndicator / KStatusNotifierItem
  extension. Without a tray host, TuxDrop2 runs as a plain window app.

## Install

```sh
sh data/install-desk.sh /path/to/patched/owly
```

This builds TuxDrop2 and installs it to `~/.local/bin/tuxdrop2`. It also writes:

- `~/.local/share/applications/io.github.sangaritta.TuxDrop2.desktop`
- `~/.local/share/kio/servicemenus/tuxdrop2.desktop` (Dolphin)
- `~/.local/share/nautilus/scripts/Send with TuxDrop2` (Nautilus)
- the app icon under `~/.local/share/icons/hicolor/scalable/apps/`

Nothing needs root.

## Build

```sh
cargo build --release
cargo test
```

## Credits

TuxDrop2 does not implement AirDrop. All of the protocol work is owly's, by
[t4t5](https://github.com/t4t5), under the MIT license. TuxDrop2 only drives the
`owly` command.

## License

MIT. See [LICENSE](LICENSE).
