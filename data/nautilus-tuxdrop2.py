"""Nautilus (GNOME Files): "Send with TuxDrop2" in the right-click menu.

Needs python-nautilus. Installed to /usr/share/nautilus-python/extensions/.
"""

import subprocess

from gi.repository import GObject, Nautilus


class TuxDrop2MenuProvider(GObject.GObject, Nautilus.MenuProvider):
    def get_file_items(self, *args):
        # Nautilus 43+ passes only the selection; older ones pass a window first.
        files = args[-1]
        paths = [file.get_location().get_path() for file in files]
        # Files without a local path (a phone over MTP, a web share) are left out.
        paths = [path for path in paths if path]
        if not paths:
            return []
        item = Nautilus.MenuItem(
            name="TuxDrop2::Send",
            label="Send with TuxDrop2",
            icon="document-send-symbolic",
        )
        item.connect("activate", self._send, paths)
        return [item]

    def _send(self, _item, paths):
        subprocess.Popen(["tuxdrop2", *paths], start_new_session=True)
