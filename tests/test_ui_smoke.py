import os
import unittest
from unittest.mock import patch


@unittest.skipUnless(os.environ.get("DISPLAY") or os.environ.get("WAYLAND_DISPLAY"), "Graphical session required")
class UiSmokeTests(unittest.TestCase):
    def test_window_initializes_and_exits_cleanly(self):
        import gi

        gi.require_version("Gtk", "3.0")
        from gi.repository import GLib, Gtk
        from oxiflash.ui import show_window

        with patch("oxiflash.ui.scan", return_value=[]):
            GLib.timeout_add(300, lambda: (Gtk.main_quit(), False)[1])
            show_window()


if __name__ == "__main__":
    unittest.main()
