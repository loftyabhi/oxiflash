# OxiFlash - Rufus-inspired bootable USB creator for Linux
# Copyright (C) 2026 OxiFlash contributors
# SPDX-License-Identifier: GPL-3.0-or-later

import os
from pathlib import Path
import tempfile
import unittest

from oxiflash import i18n


class I18nTests(unittest.TestCase):
    def test_translation_catalogs_and_persistence(self):
        with tempfile.TemporaryDirectory() as cfg_home:
            orig_home = os.environ.get("XDG_CONFIG_HOME")
            orig_settings = i18n._SETTINGS_PATH
            try:
                i18n._SETTINGS_PATH = Path(cfg_home) / "oxiflash" / "settings.json"
                i18n.save_language("es")
                self.assertEqual(i18n.load_saved_language(), "es")
                i18n.set_language("es")
                self.assertEqual(i18n._("Ready"), "Listo")
                i18n.set_language("hi")
                self.assertEqual(i18n._("Ready"), "तैयार")
                i18n.set_language("en")
                self.assertEqual(i18n._("Ready"), "Ready")
            finally:
                i18n._SETTINGS_PATH = orig_settings
                if orig_home is not None:
                    os.environ["XDG_CONFIG_HOME"] = orig_home
                i18n.set_language("en")


if __name__ == "__main__":
    unittest.main()
