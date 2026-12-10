# SPDX-License-Identifier: GPL-3.0-or-later
"""Integration coverage for the optional source check through the Start button."""
from contextlib import contextmanager
from functools import partial
import hashlib
import os
from pathlib import Path
import tempfile
import time
import unittest
from unittest.mock import patch

from oxiflash.devices import Device
from oxiflash.ui import show_window
from oxiflash.rust_backend import run_rust_write


@unittest.skipUnless(os.environ.get("DISPLAY") or os.environ.get("WAYLAND_DISPLAY"), "Graphical session required")
class CheckedWriteTests(unittest.TestCase):
    def test_mismatch_does_not_open_target_then_retry_without_readback(self):
        import gi
        gi.require_version("Gtk", "3.0")
        from gi.repository import GLib, Gtk

        with tempfile.TemporaryDirectory() as tmp:
            source = Path(tmp) / "sample.img"
            payload = bytes(510) + b"\x55\xaa" + b"a" * (2 * 1024**2 - 512)
            source.write_bytes(payload)
            disk = Path(tmp) / "usb"
            with disk.open("wb") as out:
                out.write(b"original")
                out.truncate(8 * 1024**2)
            # A file-backed test target has no kernel disk identity.
            dev = Device(str(disk), "Test USB", disk.stat().st_size, (), "", serial="fixture")

            @contextmanager
            def open_file(selected, confirm):
                self.assertEqual(selected, confirm())
                with disk.open("r+b") as out:
                    yield out.fileno()

            def children(widget):
                yield widget
                if isinstance(widget, Gtk.Container):
                    for child in widget.get_children():
                        yield from children(child)

            previous = set(Gtk.Window.list_toplevels())
            steps = []
            errors = []
            deadline = time.monotonic() + 30

            def drive_ui():
                windows = [win for win in Gtk.Window.list_toplevels() if win not in previous
                           and (win.get_title() or "").startswith("OxiFlash ")]
                try:
                    self.assertLess(time.monotonic(), deadline, steps)
                    win, = windows
                    controls = list(children(win))
                    start, = [w for w in controls if isinstance(w, Gtk.Button) and w.get_label() == "START"]
                    entry, = [w for w in controls if isinstance(w, Gtk.Entry) and w.get_placeholder_text()]
                    bar, = [w for w in controls if isinstance(w, Gtk.ProgressBar)]
                    if not steps and start.get_sensitive():
                        entry.set_text("invalid")
                        self.assertFalse(start.get_sensitive())
                        entry.set_text("0" * 64)
                        steps.append("mismatch")
                        start.clicked()
                    elif steps == ["mismatch"] and bar.get_text() == "Stopped":
                        self.assertTrue(any("does not match" in w.get_text() for w in controls if isinstance(w, Gtk.Label)))
                        opened.assert_not_called()
                        with disk.open("rb") as out:
                            self.assertEqual(out.read(8), b"original")
                        entry.set_text(hashlib.sha256(payload).hexdigest())
                        steps.append("retry")
                        start.clicked()
                    elif steps == ["mismatch", "retry"] and bar.get_text() == "Stopped":
                        self.fail([w.get_text() for w in controls if isinstance(w, Gtk.Label)])
                    elif steps == ["mismatch", "retry"] and bar.get_text() == "Written":
                        opened.assert_called_once()
                        with disk.open("rb") as out:
                            self.assertEqual(out.read(len(payload)), payload)
                        steps.append("done")
                        win.destroy()
                        return False
                except Exception as exc:
                    errors.append(exc)
                    Gtk.main_quit()
                    return False
                return True

            with patch("oxiflash.ui.scan", return_value=[dev]), \
                 patch("oxiflash.devices.scan", return_value=[dev]), \
                 patch("oxiflash.ui.run_rust_write", partial(run_rust_write, force_direct=True)), \
                 patch("oxiflash.ui.open_target", side_effect=open_file) as opened, \
                 patch.object(Gtk.MessageDialog, "run", return_value=Gtk.ResponseType.ACCEPT):
                GLib.timeout_add(80, drive_ui)
                show_window(initial_image=source, default_verify="off")
            if errors:
                raise errors[0]
            self.assertEqual(steps, ["mismatch", "retry", "done"])
