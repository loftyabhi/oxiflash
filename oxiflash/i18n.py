# OxiFlash - Rufus-inspired bootable USB creator for Linux
# Copyright (C) 2026 OxiFlash contributors
# SPDX-License-Identifier: GPL-3.0-or-later

"""Internationalization (gettext) helpers with local/system catalogs and language persistence."""

import gettext
import json
import os
from pathlib import Path

DOMAIN = "oxiflash"
SUPPORTED_LANGUAGES = (
    ("system", "System Default"),
    ("en", "English"),
    ("es", "Español"),
    ("fr", "Français"),
    ("de", "Deutsch"),
    ("hi", "हिन्दी"),
)
_REPO_LOCALE_DIR = Path(__file__).resolve().parent.parent / "locale"
_SYS_LOCALE_DIR = Path("/usr/share/locale")
_SETTINGS_PATH = Path(os.environ.get("XDG_CONFIG_HOME", Path.home() / ".config")) / "oxiflash" / "settings.json"


def _locale_dir():
    if _REPO_LOCALE_DIR.is_dir():
        return str(_REPO_LOCALE_DIR)
    if _SYS_LOCALE_DIR.is_dir():
        return str(_SYS_LOCALE_DIR)
    return None


def load_saved_language():
    """Return the saved language code ('system' if unset or unreadable)."""
    try:
        data = json.loads(_SETTINGS_PATH.read_text(encoding="utf-8"))
        lang = str(data.get("language", "system")).strip()
        return lang if any(code == lang for code, _ in SUPPORTED_LANGUAGES) else "system"
    except (OSError, ValueError, TypeError):
        return "system"


def save_language(lang):
    """Persist the chosen UI language code under ~/.config/oxiflash/settings.json."""
    code = lang if any(c == lang for c, _ in SUPPORTED_LANGUAGES) else "system"
    _SETTINGS_PATH.parent.mkdir(parents=True, exist_ok=True)
    _SETTINGS_PATH.write_text(json.dumps({"language": code}, indent=2) + "\n", encoding="utf-8")
    return code


def set_language(lang=None):
    """Switch active gettext translation catalog and update module-level helpers."""
    global _translation, _, ngettext
    chosen = load_saved_language() if lang is None else lang
    languages = None if chosen in ("", "system") else [chosen]
    if chosen == "en":
        _translation = gettext.NullTranslations()
    else:
        _translation = gettext.translation(
            DOMAIN,
            localedir=_locale_dir(),
            languages=languages,
            fallback=True,
        )
    _ = _translation.gettext
    ngettext = _translation.ngettext
    return _translation


_translation = gettext.NullTranslations()
_ = _translation.gettext
ngettext = _translation.ngettext
set_language()
