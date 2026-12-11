#!/bin/sh
# Builds TuxDrop2.flatpak, installable with: flatpak install TuxDrop2.flatpak
#
#   packaging/flatpak/build.sh [work-directory]
#
# Needs flatpak-builder and the flathub remote, which supplies the runtime.
set -eu

here=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
work=${1:-$here/../../target/flatpak}
id=io.github.sangaritta.TuxDrop2
mkdir -p "$work"

flatpak-builder --user --force-clean --install-deps-from=flathub \
    --state-dir="$work/state" --repo="$work/repo" \
    "$work/build" "$here/$id.yml"
flatpak build-bundle --runtime-repo=https://dl.flathub.org/repo/flathub.flatpakrepo \
    "$work/repo" "$work/TuxDrop2.flatpak" "$id"
echo "$work/TuxDrop2.flatpak"
