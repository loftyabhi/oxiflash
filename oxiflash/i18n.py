# OxiFlash - Rufus-inspired bootable USB creator for Linux
# Copyright (C) 2026 OxiFlash contributors
# SPDX-License-Identifier: GPL-3.0-or-later

"""Internationalization (gettext) helpers with graceful fallback."""

import gettext
from pathlib import Path

DOMAIN = "oxiflash"
_LOCALE_DIR = Path("/usr/share/locale")


def _init_translation():
    localedir = str(_LOCALE_DIR) if _LOCALE_DIR.is_dir() else None
    return gettext.translation(DOMAIN, localedir=localedir, fallback=True)


_translation = _init_translation()
_ = _translation.gettext
ngettext = _translation.ngettext
