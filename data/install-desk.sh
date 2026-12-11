#!/bin/sh
# Installs tuxdrop2 into ~/.local only. Nothing here needs root.
#
#   data/install-desk.sh [/path/to/owly]
#
# The path is an owly binary with `send --json` (default: owly on PATH). The
# packaged /usr/bin/owly may lack --json, so pass the patched build. It is
# copied to ~/.local/lib/tuxdrop2/owly, which TuxDrop2 prefers over PATH.
set -eu

here=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
owly_bin=${1:-owly}
case $owly_bin in
    /*) ;;
    *) owly_bin=$(command -v "$owly_bin") || { echo "owly not found: $1" >&2; exit 1; } ;;
esac

"$owly_bin" send --help | grep -q -- --json || {
    echo "$owly_bin has no 'send --json'; pass a patched build (see README)" >&2
    exit 1
}

prefix=$HOME/.local
tuxdrop2=$prefix/bin/tuxdrop2
private=$prefix/lib/tuxdrop2
apps=$prefix/share/applications
icons=$prefix/share/icons/hicolor/scalable/apps
symbolic=$prefix/share/icons/hicolor/symbolic/apps
servicemenus=$prefix/share/kio/servicemenus
nautilus=$prefix/share/nautilus/scripts

cargo install --path "$here/.." --root "$prefix" --locked

mkdir -p "$apps" "$icons" "$servicemenus" "$nautilus"

mkdir -p "$private"
[ "$owly_bin" -ef "$private/owly" ] || install -m 755 "$owly_bin" "$private/owly"

# Filling the placeholder: a path with these characters would break sed or Exec.
case $tuxdrop2 in
    *[\|\&\ ]*) echo "install path may not contain spaces, | or &" >&2; exit 1 ;;
esac
sed "s|@TUXDROP2@|$tuxdrop2|g" "$here/io.github.sangaritta.TuxDrop2.desktop.in" > "$apps/io.github.sangaritta.TuxDrop2.desktop"

sed "s|@TUXDROP2@|$tuxdrop2|g" "$here/tuxdrop2-servicemenu.desktop.in" \
    > "$servicemenus/tuxdrop2.desktop"
chmod +x "$servicemenus/tuxdrop2.desktop"

sed "s|@TUXDROP2@|$tuxdrop2|g" "$here/send-with-tuxdrop2.nautilus.in" \
    > "$nautilus/Send with TuxDrop2"
chmod +x "$nautilus/Send with TuxDrop2"

# Starts in the background at login: the tray icon shows, no window opens.
autostart=$HOME/.config/autostart
mkdir -p "$autostart"
sed "s|@TUXDROP2@|$tuxdrop2|g" "$here/io.github.sangaritta.TuxDrop2.autostart.desktop" \
    > "$autostart/io.github.sangaritta.TuxDrop2.desktop"

mkdir -p "$symbolic"
cp "$here/icon.svg" "$icons/io.github.sangaritta.TuxDrop2.svg"
# Panel icon: one color, recolored by the desktop (KDE tray uses the -symbolic name).
cp "$here/tuxdrop2-symbolic.svg" "$symbolic/io.github.sangaritta.TuxDrop2-symbolic.svg"
command -v gtk-update-icon-cache >/dev/null 2>&1 && gtk-update-icon-cache -q -t "$prefix/share/icons/hicolor" 2>/dev/null || true

command -v update-desktop-database >/dev/null 2>&1 && update-desktop-database "$apps" || true
command -v desktop-file-validate >/dev/null 2>&1 && desktop-file-validate \
    "$apps/io.github.sangaritta.TuxDrop2.desktop" || true

echo "Installed. Service menu: $servicemenus/tuxdrop2.desktop"
echo "Nautilus script: $nautilus/Send with TuxDrop2"
echo "Autostart: $autostart/io.github.sangaritta.TuxDrop2.desktop"
echo "Owly binary: $private/owly (copied from $owly_bin)"
