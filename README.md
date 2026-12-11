# TuxDrop2: AirDrop and LocalSend for Linux

Send and receive files between Linux and iPhone, Mac, Android, Windows or
another Linux PC, from one GTK4 / libadwaita app.

<p>
  <img src="docs/screenshots/send.png" width="360"
       alt="TuxDrop2 send window listing nearby LocalSend and AirDrop devices on Linux">
  <img src="docs/screenshots/main.png" width="360"
       alt="TuxDrop2 main window: drop files to send, receive over LocalSend or AirDrop">
</p>

- **AirDrop** to and from nearby Apple devices, through
  [owly](https://github.com/t4t5/owly), on supported Wi-Fi cards
- **LocalSend** to and from any device running
  [LocalSend](https://localsend.org) on the same network (any Wi-Fi card)
- Right-click **Send with TuxDrop2** in Dolphin (KDE Plasma) and GNOME Files
- Accept or Decline incoming transfers from a notification
- Live list of nearby devices, tray icon, optional start at login

## Install

### Arch Linux (self-contained: includes owly)

Download the package from the
[latest release](https://github.com/sangaritta/tuxdrop2/releases/latest) and
install it (x86_64):

```sh
curl -LO https://github.com/sangaritta/tuxdrop2/releases/download/v0.1.0/tuxdrop2-0.1.0-1-x86_64.pkg.tar.zst
sudo pacman -U ./tuxdrop2-0.1.0-1-x86_64.pkg.tar.zst
```

Or build it yourself. TuxDrop2 is not on the AUR yet.

```sh
git clone https://github.com/sangaritta/tuxdrop2
cd tuxdrop2/packaging/arch
makepkg -si
```

It replaces the `owly` package. `python-nautilus` adds the GNOME Files menu entry.

### Flatpak (any distribution)

```sh
curl -LO https://github.com/sangaritta/tuxdrop2/releases/download/v0.1.0/TuxDrop2.flatpak
flatpak install --user ./TuxDrop2.flatpak
```

The Flatpak does LocalSend on its own. AirDrop also needs owlyd, owly's system
service, installed on the host. The Flatpak is not on Flathub.

### From source

Needs Rust, GTK 4.14+ and libadwaita 1.6+.

```sh
cargo build --release
```

AirDrop needs owly built with `send --json`
([branch](https://github.com/sangaritta/owly/tree/owly-send-json), proposed
upstream in [t4t5/owly#168](https://github.com/t4t5/owly/pull/168));
`sh data/install-desk.sh /path/to/that/owly` installs for your user.

## Setting up AirDrop

- Run `owly doctor` to see whether your Wi-Fi card works. See owly's
  [supported hardware](https://github.com/t4t5/owly#supported-hardware).
- On the Apple device, set AirDrop to **Everyone for 10 Minutes**.
- On many cards, including every Intel card owly has tested bar one AX211
  variant, **Wi-Fi disconnects while AirDrop is in use** and returns afterwards.
- Tested here with a Mac, both directions. An iPhone did not discover the
  Linux PC in testing.

## Firewall

| Used for | Open |
|---|---|
| LocalSend | TCP and UDP 53317 |
| Receiving over AirDrop | TCP 8771 on `awdl0` |

If the LocalSend app runs on the same PC, the two share port 53317; run one
of them at a time.

## Troubleshooting

- **Phone not listed (LocalSend):** both devices must be on the same network,
  and guest Wi-Fi often blocks devices from seeing each other.
- **No tray icon on GNOME:** install the AppIndicator extension.

## Credits and license

The AirDrop protocol work is [owly](https://github.com/t4t5/owly)'s, by t4t5.
LocalSend support implements the LocalSend v2 protocol. TuxDrop2 is not
affiliated with Apple or LocalSend. MIT license, see [LICENSE](LICENSE).
