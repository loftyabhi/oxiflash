# OxiFlash - Rufus-inspired bootable USB creator for Linux
# Copyright (C) 2026 OxiFlash contributors
# SPDX-License-Identifier: GPL-3.0-or-later

"""Resolve bundled assets, locales, docs, and binaries across repo, .deb, .rpm, AppImage, and Flatpak."""

import os
from pathlib import Path
import shutil

PKG_ROOT = Path(__file__).resolve().parent.parent


def prefix_roots():
    """Return candidate installation prefixes (`/usr`, `/app`, `$APPDIR/usr`, etc.)."""
    roots = []
    if PKG_ROOT.name == "oxiflash" and PKG_ROOT.parent.name == "lib":
        roots.append(PKG_ROOT.parent.parent)
    appdir = os.environ.get("APPDIR")
    if appdir:
        roots.append(Path(appdir) / "usr")
    roots.extend((Path("/app"), Path("/usr")))
    seen = []
    for root in roots:
        if root not in seen:
            seen.append(root)
    return seen


def find_app_file(*parts):
    """Locate a bundled file under `assets/` (repo) or `<prefix>/share/oxiflash/` (installed packages)."""
    for candidate in (
        PKG_ROOT.joinpath("assets", *parts),
        *(root.joinpath("share", "oxiflash", *parts) for root in prefix_roots()),
    ):
        if candidate.is_file():
            return candidate
    return None


def find_app_dir(*parts):
    """Locate a bundled directory under `assets/` (repo) or `<prefix>/share/oxiflash/`."""
    for candidate in (
        PKG_ROOT.joinpath("assets", *parts),
        *(root.joinpath("share", "oxiflash", *parts) for root in prefix_roots()),
    ):
        if candidate.is_dir():
            return candidate
    return None


def find_locale_dir():
    """Locate compiled gettext `.mo` directory across repo and packaged installs."""
    for candidate in (
        PKG_ROOT / "locale",
        *(root.joinpath("share", "locale") for root in prefix_roots()),
    ):
        if candidate.is_dir():
            return candidate
    return None


def find_icon_file():
    """Locate the OxiFlash application icon across repo, hicolor, AppDir, Flatpak, and pixmaps."""
    for candidate in (
        *(root.joinpath("share", "icons", "hicolor", "512x512", "apps", "oxiflash.png") for root in prefix_roots()),
        *(root.joinpath("share", "icons", "hicolor", "512x512", "apps", "io.github.loftyabhi.OxiFlash.png") for root in prefix_roots()),
        *(root.joinpath("share", "pixmaps", "oxiflash.png") for root in prefix_roots()),
        PKG_ROOT / "assets" / "oxiflash.png",
    ):
        if candidate.is_file():
            return candidate
    return None


def find_license_file():
    """Locate copyright or GPL license text across installed packages and repo."""
    for candidate in (
        *(root.joinpath("share", "doc", "oxiflash", "copyright") for root in prefix_roots()),
        Path("/usr/share/common-licenses/GPL-3"),
        PKG_ROOT / "LICENSE",
    ):
        if candidate.is_file():
            return candidate
    return None


def find_core_binary():
    """Locate compiled `oxiflash-core` helper binary across repo and all package layouts."""
    override = os.environ.get("OXIFLASH_RUST_BIN")
    if override:
        p = Path(override)
        return p if p.is_file() and os.access(p, os.X_OK) else None
    candidates = [
        PKG_ROOT / "rust" / "oxiflash-core" / "target" / "release" / "oxiflash-core",
        PKG_ROOT / "oxiflash-core",
        *(root.joinpath("lib", "oxiflash", "oxiflash-core") for root in prefix_roots()),
    ]
    for candidate in candidates:
        if candidate.is_file() and os.access(candidate, os.X_OK):
            return candidate
    which_bin = shutil.which("oxiflash-core")
    return Path(which_bin) if which_bin else None
