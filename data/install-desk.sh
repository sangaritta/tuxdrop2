#!/bin/sh
# Installs tuxdrop into ~/.local only. Nothing here needs root.
#
#   data/install-desk.sh [/path/to/owly]
#
# The path is the owly binary with `send --json` (default: owly on PATH).
# The system /usr/bin/owly on some installs lacks --json, so pass the patched
# build explicitly.
set -eu

here=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
owly_bin=${1:-owly}
case $owly_bin in
    /*) ;;
    *) owly_bin=$(command -v "$owly_bin") || { echo "owly not found: $1" >&2; exit 1; } ;;
esac

prefix=$HOME/.local
apps=$prefix/share/applications
icons=$prefix/share/icons/hicolor/scalable/apps
symbolic=$prefix/share/icons/hicolor/symbolic/apps
servicemenus=$prefix/share/kio/servicemenus
nautilus=$prefix/share/nautilus/scripts

cargo install --path "$here/.." --root "$prefix" --locked

mkdir -p "$apps" "$icons" "$servicemenus" "$nautilus"

# Filling the placeholder: a path with `|` or `&` would break sed, so reject it.
case $owly_bin in
    *[\|\&]*) echo "owly path may not contain | or &" >&2; exit 1 ;;
esac
sed "s|@OWLY_BIN@|$owly_bin|g" "$here/dev.tuxdrop.App.desktop.in" > "$apps/dev.tuxdrop.App.desktop"

sed "s|@OWLY_BIN@|$owly_bin|g" "$here/tuxdrop-servicemenu.desktop.in" \
    > "$servicemenus/tuxdrop.desktop"
chmod +x "$servicemenus/tuxdrop.desktop"

sed "s|@OWLY_BIN@|$owly_bin|g" "$here/send-with-tuxdrop.nautilus.in" \
    > "$nautilus/Send with TuxDrop"
chmod +x "$nautilus/Send with TuxDrop"

# Starts in the background at login: the tray icon shows, no window opens.
autostart=$HOME/.config/autostart
mkdir -p "$autostart"
cp "$here/dev.tuxdrop.App.autostart.desktop" "$autostart/dev.tuxdrop.App.desktop"

mkdir -p "$symbolic"
cp "$here/icon.svg" "$icons/dev.tuxdrop.App.svg"
# Panel icon: one color, recolored by the desktop (KDE tray uses the -symbolic name).
cp "$here/tuxdrop-symbolic.svg" "$symbolic/dev.tuxdrop.App-symbolic.svg"
command -v gtk-update-icon-cache >/dev/null 2>&1 && gtk-update-icon-cache -q -t "$prefix/share/icons/hicolor" 2>/dev/null || true

command -v update-desktop-database >/dev/null 2>&1 && update-desktop-database "$apps" || true
command -v desktop-file-validate >/dev/null 2>&1 && desktop-file-validate \
    "$apps/dev.tuxdrop.App.desktop" "$servicemenus/tuxdrop.desktop" || true

echo "Installed. Service menu: $servicemenus/tuxdrop.desktop"
echo "Nautilus script: $nautilus/Send with TuxDrop"
echo "Autostart: $autostart/dev.tuxdrop.App.desktop"
echo "Owly binary: $owly_bin"
