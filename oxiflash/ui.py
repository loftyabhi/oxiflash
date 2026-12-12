# OxiFlash - Rufus-inspired bootable USB creator for Linux
# Copyright (C) 2026 OxiFlash contributors
# SPDX-License-Identifier: GPL-3.0-or-later

"""Rufus-faithful GTK 3 user interface for OxiFlash."""

from datetime import datetime
from pathlib import Path
import shutil
import subprocess
import tempfile
from threading import Event, Thread

from oxiflash import __app_name__, __version__
from oxiflash.checksums import checked_source, compute_checksums, load_sha256, normalize_sha256
from oxiflash.devices import cluster_sizes, current_target, format_cluster_label, scan
from oxiflash.i18n import SUPPORTED_LANGUAGES, _, load_saved_language, save_language, set_language
from oxiflash.images import find_freedos_dir, freedos_image, inspect_image, nonbootable_image, sanitize_label
from oxiflash.rust_backend import (
    apply_rust_wtg_partition,
    inspect_wim_editions,
    run_bad_blocks,
    run_rust_write,
    supports_rust_write,
)
from oxiflash.writer import Cancelled, MIB, checkpoint, open_partition, open_target, stage, write_and_verify, write_raw
from oxiflash.wue import WindowsOptions, sanitize_username


def _load_license_text():
    for candidate in (
        Path("/usr/share/doc/oxiflash/copyright"),
        Path("/usr/share/common-licenses/GPL-3"),
        Path(__file__).resolve().parent.parent / "LICENSE",
    ):
        if candidate.is_file():
            return candidate.read_text(encoding="utf-8", errors="replace")
    return "GNU General Public License version 3 (GPL-3.0-or-later)"


def show_window(include_fixed=False, initial_image=None, default_verify="full"):
    """Launch the OxiFlash GTK 3 window."""
    import gi

    gi.require_version("Gtk", "3.0")
    gi.require_version("Gdk", "3.0")
    from gi.repository import Gdk, Gio, GLib, Gtk

    Gdk.set_program_class("OxiFlash")
    if not Gtk.init_check()[0]:
        raise RuntimeError("A graphical session is required. Use --list in a terminal.")
    if GLib.get_application_name() != _(__app_name__):
        GLib.set_application_name(_(__app_name__))
    Gtk.Window.set_default_icon_name("drive-removable-media")
    for icon_path in (
        Path("/usr/share/icons/hicolor/512x512/apps/oxiflash.png"),
        Path("/usr/share/pixmaps/oxiflash.png"),
        Path(__file__).resolve().parent.parent / "assets" / "oxiflash.png",
    ):
        if icon_path.is_file():
            Gtk.Window.set_default_icon_from_file(str(icon_path))
            break

    window = Gtk.Window(title=f"{__app_name__} {__version__}")
    window.set_default_size(460, -1)
    window.set_resizable(False)
    window.set_border_width(14)

    root = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=6)
    window.add(root)

    def section_heading(text):
        lbl = Gtk.Label(xalign=0)
        lbl.set_markup(f"<b>{GLib.markup_escape_text(text)}</b>")
        lbl.set_margin_top(4)
        return lbl

    def field_label(text, widget=None):
        lbl = Gtk.Label.new_with_mnemonic(text)
        lbl.set_xalign(0)
        if widget is not None:
            lbl.set_mnemonic_widget(widget)
        return lbl

    # --- Drive Properties ---
    root.pack_start(section_heading(_("Drive Properties")), False, False, 0)

    combo = Gtk.ComboBoxText()
    combo.set_hexpand(True)
    refresh = Gtk.Button.new_from_icon_name("view-refresh-symbolic", Gtk.IconSize.BUTTON)
    refresh.set_tooltip_text(_("Refresh USB devices"))
    root.pack_start(field_label(_("_Device"), combo), False, False, 0)
    dev_row = Gtk.Box(spacing=6)
    dev_row.pack_start(combo, True, True, 0)
    dev_row.pack_start(refresh, False, False, 0)
    root.pack_start(dev_row, False, False, 0)

    boot_display = Gtk.ComboBoxText()
    hash_btn = Gtk.Button(label="#")
    hash_btn.set_tooltip_text(_("Compute image checksums (MD5, SHA-1, SHA-256, SHA-512)"))
    hash_btn.set_sensitive(False)
    select_btn = Gtk.Button(label=_("SELECT"))
    root.pack_start(field_label(_("_Boot selection"), select_btn), False, False, 0)
    boot_row = Gtk.Box(spacing=6)
    boot_row.pack_start(boot_display, True, True, 0)
    boot_row.pack_start(hash_btn, False, False, 0)
    boot_row.pack_start(select_btn, False, False, 0)
    root.pack_start(boot_row, False, False, 0)

    modes = Gtk.ComboBoxText()
    modes.set_sensitive(False)
    root.pack_start(field_label(_("_Image option"), modes), False, False, 0)
    root.pack_start(modes, False, False, 0)

    scheme_grid = Gtk.Grid(column_spacing=12, row_spacing=4, column_homogeneous=True)
    schemes = Gtk.ComboBoxText()
    schemes.set_sensitive(False)
    targets = Gtk.ComboBoxText()
    targets.set_sensitive(False)
    scheme_grid.attach(field_label(_("_Partition scheme"), schemes), 0, 0, 1, 1)
    scheme_grid.attach(field_label(_("_Target system"), targets), 1, 0, 1, 1)
    scheme_grid.attach(schemes, 0, 1, 1, 1)
    scheme_grid.attach(targets, 1, 1, 1, 1)
    root.pack_start(scheme_grid, False, False, 0)

    persist_row = Gtk.Box(spacing=8)
    persist_scale = Gtk.Scale.new_with_range(Gtk.Orientation.HORIZONTAL, 0, 1, 128)
    persist_scale.set_draw_value(False)
    persist_scale.set_hexpand(True)
    persist_scale.set_sensitive(False)
    persist_val = Gtk.Label(label=_("0 MB"), width_chars=9, xalign=1)
    persist_row.pack_start(persist_scale, True, True, 0)
    persist_row.pack_start(persist_val, False, False, 0)
    root.pack_start(field_label(_("Persistent _partition size"), persist_scale), False, False, 0)
    root.pack_start(persist_row, False, False, 0)

    adv_drive = Gtk.Expander(label=_("Show advanced drive properties"))
    adv_drive_box = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=4)
    adv_drive_box.set_margin_start(12)
    fixed = Gtk.CheckButton(label=_("List USB Hard Drives"))
    fixed.set_active(include_fixed)
    adv_drive_box.pack_start(fixed, False, False, 0)
    adv_drive.add(adv_drive_box)
    root.pack_start(adv_drive, False, False, 0)

    # --- Format Options ---
    root.pack_start(section_heading(_("Format Options")), False, False, 0)

    vol_entry = Gtk.Entry()
    vol_entry.set_sensitive(False)
    root.pack_start(field_label(_("_Volume label"), vol_entry), False, False, 0)
    root.pack_start(vol_entry, False, False, 0)

    fmt_grid = Gtk.Grid(column_spacing=12, row_spacing=4, column_homogeneous=True)
    filesystems = Gtk.ComboBoxText()
    filesystems.set_sensitive(False)
    clusters = Gtk.ComboBoxText()
    clusters.set_sensitive(False)
    fmt_grid.attach(field_label(_("_File system"), filesystems), 0, 0, 1, 1)
    fmt_grid.attach(field_label(_("_Cluster size"), clusters), 1, 0, 1, 1)
    fmt_grid.attach(filesystems, 0, 1, 1, 1)
    fmt_grid.attach(clusters, 1, 1, 1, 1)
    root.pack_start(fmt_grid, False, False, 0)

    adv_fmt = Gtk.Expander(label=_("Show advanced format options"))
    adv_fmt_box = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=4)
    adv_fmt_box.set_margin_start(12)
    verify_combo = Gtk.ComboBoxText()
    verify_combo.append("full", _("Verification: Full SHA-256 readback (Recommended)"))
    verify_combo.append("fast", _("Verification: Fast boot + sample check"))
    verify_combo.append("off", _("Verification: Flush only (No readback)"))
    verify_combo.set_active_id(default_verify if default_verify in ("full", "fast", "off") else "full")
    adv_fmt_box.pack_start(verify_combo, False, False, 0)
    badblocks_check = Gtk.CheckButton(label=_("Check device for bad blocks"))
    badblocks_passes = Gtk.ComboBoxText()
    for p_num, p_label in (("1", _("1 pass")), ("2", _("2 passes")), ("3", _("3 passes")), ("4", _("4 passes"))):
        badblocks_passes.append(p_num, p_label)
    badblocks_passes.set_active_id("1")
    badblocks_passes.set_sensitive(False)
    badblocks_row = Gtk.Box(spacing=6)
    badblocks_row.pack_start(badblocks_check, True, True, 0)
    badblocks_row.pack_start(badblocks_passes, False, False, 0)
    adv_fmt_box.pack_start(badblocks_row, False, False, 0)
    expected_hash = Gtk.Entry()
    expected_hash.set_placeholder_text(_("Optional publisher SHA-256"))
    expected_hash.set_tooltip_text(_("Checks a private copy of the image before opening the USB. Requires temporary space equal to the image size."))
    load_hash = Gtk.Button(label=_("Load checksum…"))
    hash_row = Gtk.Box(spacing=6)
    hash_row.pack_start(expected_hash, True, True, 0)
    hash_row.pack_start(load_hash, False, False, 0)
    hash_row.set_sensitive(False)
    adv_fmt_box.pack_start(field_label(_("Expected source SHA-256"), expected_hash), False, False, 0)
    adv_fmt_box.pack_start(hash_row, False, False, 0)
    adv_fmt.add(adv_fmt_box)
    root.pack_start(adv_fmt, False, False, 0)

    # --- Status & Actions ---
    root.pack_start(section_heading(_("Status")), False, False, 0)
    preview = Gtk.Label(xalign=0, selectable=True, wrap=True)
    preview.set_max_width_chars(58)
    root.pack_start(preview, False, False, 0)

    progress_bar = Gtk.ProgressBar(show_text=True)
    progress_bar.set_text(_("Ready"))
    root.pack_start(progress_bar, False, False, 0)

    result = Gtk.Label(xalign=0, selectable=True, wrap=True)
    result.set_max_width_chars(58)
    root.pack_start(result, False, False, 0)

    toolbar = Gtk.Box(spacing=6)
    toolbar.set_margin_top(6)
    about_btn = Gtk.Button(label=_("About"))
    settings_btn = Gtk.Button(label=_("Settings"))
    log_btn = Gtk.Button(label=_("Log"))
    start = Gtk.Button(label=_("START"))
    start.set_sensitive(False)
    start.get_style_context().add_class("suggested-action")
    close_btn = Gtk.Button(label=_("CLOSE"))
    toolbar.pack_start(about_btn, False, False, 0)
    toolbar.pack_start(settings_btn, False, False, 0)
    toolbar.pack_start(log_btn, False, False, 0)
    toolbar.pack_end(close_btn, False, False, 0)
    toolbar.pack_end(start, False, False, 0)
    root.pack_start(toolbar, False, False, 0)

    # --- Application state ---
    cancel = None
    dirty_write = False
    records = {}
    first_scan = True
    image = None
    custom_label = False
    updating_controls = False
    staging_dir_override = None
    log_lines = []
    log_buffer = Gtk.TextBuffer()
    log_window = None

    def append_log(message):
        stamp = datetime.now().strftime("%H:%M:%S")
        line = f"[{stamp}] {message}"
        log_lines.append(line)

        def _ui_append():
            end = log_buffer.get_end_iter()
            log_buffer.insert(end, line + "\n")
            return False

        GLib.idle_add(_ui_append)

    append_log(f"{__app_name__} {__version__} started")

    def open_log_window(*_args):
        nonlocal log_window
        if log_window is not None:
            log_window.present()
            return
        win = Gtk.Window(title=_("Log"), transient_for=window)
        win.set_default_size(560, 380)
        box = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=8, border_width=10)
        scroll = Gtk.ScrolledWindow()
        view = Gtk.TextView(buffer=log_buffer, editable=False, monospace=True, wrap_mode=Gtk.WrapMode.WORD_CHAR)
        scroll.add(view)
        box.pack_start(scroll, True, True, 0)
        btns = Gtk.Box(spacing=6)
        clear_b = Gtk.Button(label=_("Clear"))
        save_b = Gtk.Button(label=_("Save"))
        close_b = Gtk.Button(label=_("Close"))
        btns.pack_end(close_b, False, False, 0)
        btns.pack_end(save_b, False, False, 0)
        btns.pack_end(clear_b, False, False, 0)
        box.pack_start(btns, False, False, 0)
        win.add(box)

        def on_clear(*_args):
            log_lines.clear()
            log_buffer.set_text("")

        def on_save(*_args):
            dlg = Gtk.FileChooserDialog(
                title=_("Save Log"),
                transient_for=win,
                action=Gtk.FileChooserAction.SAVE,
            )
            dlg.add_buttons(_("Cancel"), Gtk.ResponseType.CANCEL, _("Save"), Gtk.ResponseType.ACCEPT)
            dlg.set_current_name("oxiflash.log")
            if dlg.run() == Gtk.ResponseType.ACCEPT:
                Path(dlg.get_filename()).write_text(
                    log_buffer.get_text(log_buffer.get_start_iter(), log_buffer.get_end_iter(), True),
                    encoding="utf-8",
                )
            dlg.destroy()

        def on_close(*_args):
            nonlocal log_window
            log_window = None
            win.destroy()

        clear_b.connect("clicked", on_clear)
        save_b.connect("clicked", on_save)
        close_b.connect("clicked", on_close)
        win.connect("delete-event", lambda *_args: (on_close(), True)[1])
        log_window = win
        win.show_all()

    def open_about_dialog(*_args):
        dlg = Gtk.Dialog(title=_("About OxiFlash"), transient_for=window, modal=True)
        dlg.add_button(_("License"), Gtk.ResponseType.HELP)
        dlg.add_button(_("OK"), Gtk.ResponseType.OK)
        dlg.set_default_response(Gtk.ResponseType.OK)
        box = dlg.get_content_area()
        box.set_border_width(14)
        box.set_spacing(8)
        blurb = Gtk.Label(xalign=0, wrap=True, selectable=True)
        blurb.set_markup(
            f"<b>{__app_name__} {__version__}</b>\n"
            + _("Create verified bootable Windows and Linux USB drives on Linux.")
            + "\n\n"
            + _("Independent Linux port inspired by Rufus by Pete Batard.\n"
                "Distributed under the GNU General Public License v3 or later.\n"
                "Third-party tools: UEFI:NTFS, wimlib, ntfs-3g, 7-Zip, dosfstools, mtools, util-linux.")
        )
        box.pack_start(blurb, False, False, 0)
        dlg.show_all()
        while True:
            resp = dlg.run()
            if resp == Gtk.ResponseType.HELP:
                lic = Gtk.Dialog(title=_("License"), transient_for=dlg, modal=True)
                lic.set_default_size(540, 380)
                lic.add_button(_("Close"), Gtk.ResponseType.CLOSE)
                sw = Gtk.ScrolledWindow()
                tv = Gtk.TextView(editable=False, monospace=True, wrap_mode=Gtk.WrapMode.WORD)
                tv.get_buffer().set_text(_load_license_text())
                sw.add(tv)
                lic.get_content_area().pack_start(sw, True, True, 0)
                lic.show_all()
                lic.run()
                lic.destroy()
            else:
                break
        dlg.destroy()

    def open_settings_dialog(*_args):
        nonlocal staging_dir_override
        dlg = Gtk.Dialog(title=_("Settings"), transient_for=window, modal=True)
        dlg.add_buttons(_("Cancel"), Gtk.ResponseType.CANCEL, _("OK"), Gtk.ResponseType.OK)
        box = dlg.get_content_area()
        box.set_border_width(14)
        box.set_spacing(8)
        tmp_lbl = Gtk.Label(xalign=0)
        tmp_root = Path(staging_dir_override or tempfile.gettempdir())
        free_gib = shutil.disk_usage(tmp_root).free / (1024**3)
        tmp_lbl.set_text(_("Temporary staging folder ({:.1f} GiB free):").format(free_gib))
        chooser = Gtk.FileChooserButton(title=_("Select temporary directory"), action=Gtk.FileChooserAction.SELECT_FOLDER)
        chooser.set_filename(str(tmp_root))
        reset_btn = Gtk.Button(label=_("Use system default"))
        row = Gtk.Box(spacing=6)
        row.pack_start(chooser, True, True, 0)
        row.pack_start(reset_btn, False, False, 0)
        box.pack_start(tmp_lbl, False, False, 0)
        box.pack_start(row, False, False, 0)

        def on_reset(*_args):
            chooser.set_filename(tempfile.gettempdir())

        lang_lbl = Gtk.Label(label=_("Interface language (full window updates on restart):"), xalign=0)
        lang_combo = Gtk.ComboBoxText()
        for code, name in SUPPORTED_LANGUAGES:
            lang_combo.append(code, name)
        current_lang = load_saved_language()
        lang_combo.set_active_id(current_lang)
        box.pack_start(lang_lbl, False, False, 0)
        box.pack_start(lang_combo, False, False, 0)

        reset_btn.connect("clicked", on_reset)
        dlg.show_all()
        if dlg.run() == Gtk.ResponseType.OK:
            chosen = chooser.get_filename()
            staging_dir_override = None if chosen == tempfile.gettempdir() else chosen
            append_log(f"Temporary directory set to {staging_dir_override or tempfile.gettempdir()}")
            new_lang = lang_combo.get_active_id() or "system"
            if new_lang != current_lang:
                save_language(new_lang)
                set_language(new_lang)
                append_log(f"Language preference saved: {new_lang}")
        dlg.destroy()

    def open_checksum_dialog(*_args):
        if not image:
            return
        dlg = Gtk.Dialog(title=_("Checksums"), transient_for=window, modal=True)
        dlg.set_default_size(520, -1)
        cancel_hash = Event()
        close_b = dlg.add_button(_("Close"), Gtk.ResponseType.CLOSE)
        box = dlg.get_content_area()
        box.set_border_width(14)
        box.set_spacing(6)
        grid = Gtk.Grid(column_spacing=8, row_spacing=6)
        entries = {}
        for row_idx, name in enumerate(("MD5", "SHA-1", "SHA-256", "SHA-512")):
            lbl = Gtk.Label(label=f"{name}:", xalign=1)
            ent = Gtk.Entry(editable=False)
            ent.set_hexpand(True)
            grid.attach(lbl, 0, row_idx, 1, 1)
            grid.attach(ent, 1, row_idx, 1, 1)
            entries[name.lower().replace("-", "")] = ent
        pbar = Gtk.ProgressBar(show_text=True)
        pbar.set_text(_("Computing checksums…"))
        box.pack_start(grid, False, False, 0)
        box.pack_start(pbar, False, False, 0)

        def worker():
            try:
                res = compute_checksums(image.path, cancel_hash, lambda f: GLib.idle_add(pbar.set_fraction, f))
            except Cancelled:
                return
            except OSError as exc:
                GLib.idle_add(pbar.set_text, str(exc))
                return

            def fill():
                entries["md5"].set_text(res.md5)
                entries["sha1"].set_text(res.sha1)
                entries["sha256"].set_text(res.sha256)
                entries["sha512"].set_text(res.sha512)
                pbar.set_fraction(1.0)
                pbar.set_text(_("Done"))
                append_log(f"Image SHA-256 ({image.path.name}): {res.sha256}")
                return False

            GLib.idle_add(fill)

        Thread(target=worker, daemon=True).start()
        dlg.show_all()
        dlg.run()
        cancel_hash.set()
        dlg.destroy()

    def choose_checksum(*_args):
        if image is None:
            return
        dlg = Gtk.FileChooserDialog(title=_("Load checksum file"), transient_for=window,
                                    action=Gtk.FileChooserAction.OPEN)
        dlg.add_buttons(_("Cancel"), Gtk.ResponseType.CANCEL, _("Open"), Gtk.ResponseType.ACCEPT)
        if dlg.run() == Gtk.ResponseType.ACCEPT:
            try:
                value = load_sha256(dlg.get_filename(), image.path.name)
            except (ValueError, OSError) as exc:
                error = Gtk.MessageDialog(transient_for=dlg, modal=True, message_type=Gtk.MessageType.ERROR,
                                          buttons=Gtk.ButtonsType.CLOSE, text=str(exc))
                error.run()
                error.destroy()
            else:
                expected_hash.set_text(value)
        dlg.destroy()

    def selected_cluster_bytes():
        cid = clusters.get_active_id()
        if not cid or cid == "default":
            return None
        return int(cid)

    def update_preview(*_args):
        selected = records.get(combo.get_active_id())
        mode = modes.get_active_id()
        scheme = schemes.get_active_id()
        filesystem = filesystems.get_active_id()
        raw = bool(image and image.raw and mode == "DD image")
        can_write = bool(image and mode and image.can_write(mode, filesystem, scheme or "GPT"))
        persist_mib = int(persist_scale.get_value()) if persist_scale.get_sensitive() else 0

        sector_sz = selected.sector_size if selected else 512
        fits = False
        if selected and image:
            margin = 3 if filesystem == "NTFS" else 2
            min_vol = (
                148 * MIB
                if mode == "Windows To Go"
                else (260 * MIB if (sector_sz == 4096 and filesystem == "FAT32" and not raw) else 64 * MIB)
            )
            needed = max(image.bytes, min_vol) + persist_mib * MIB
            fits = (
                image.bytes <= selected.size
                if raw
                else (selected.size // MIB - margin) * MIB >= needed
            )
        sector_ok = bool(selected and selected.sector_size in (512, 4096))
        if selected and selected.sector_size == 4096:
            if raw and image and image.bytes % 4096 != 0:
                sector_ok = False
            if image and scheme == "MBR" and (image.boot_kind == "freedos" or (not raw and image.boot_kind == "" and mode == "ISO extraction")):
                sector_ok = False
        eligible = selected and sector_ok and fits and can_write
        checksum_error = None
        if expected_hash.get_text().strip():
            try:
                normalize_sha256(expected_hash.get_text())
            except ValueError as exc:
                checksum_error = str(exc)
        start.set_sensitive(bool(eligible and cancel is None and checksum_error is None))

        parts = []
        if selected:
            parts.append(
                _("Mounted at {}").format(", ".join(selected.mounts))
                if selected.mounts
                else _("Unmounted")
            )
        elif records:
            parts.append(_("Select a USB drive."))
        else:
            parts.append(_("No eligible USB drives found."))

        if image is not None:
            parts.append(image.preview(mode, filesystem, scheme))
            if selected and not fits:
                parts.append(_("Image exceeds the available device capacity."))
            if raw and selected and image.bytes % (selected.sector_size or 512):
                parts.append(_("Direct writing requires a whole number of logical sectors."))
            if mode and not can_write:
                parts.append(_("Preview only. This mode/filesystem combination is not yet writable."))
            if selected and selected.sector_size not in (512, 4096):
                parts.append(_("Unsupported logical sector size (requires 512 or 4096 bytes)."))
            elif selected and not sector_ok:
                parts.append(_("Legacy BIOS MBR or unaligned DD images are unsupported on 4Kn drives; choose GPT."))
        if checksum_error:
            parts.append(checksum_error)
        preview.set_text("\n".join(parts))

    def _format_persist_label(mib_val):
        if mib_val <= 0:
            return _("0 MB")
        if mib_val >= 1024:
            return f"{mib_val / 1024:.1f} GB"
        return f"{int(mib_val)} MB"

    def update_persistence_bounds():
        selected = records.get(combo.get_active_id())
        mode = modes.get_active_id()
        enabled = bool(image and image.persistence and mode == "ISO extraction" and selected)
        if not enabled:
            persist_scale.set_range(0, 1)
            persist_scale.set_value(0)
            persist_scale.set_sensitive(False)
            persist_val.set_text(_("0 MB"))
            return
        max_mib = max(0, (selected.size // MIB) - max(64, (image.bytes + MIB - 1) // MIB) - 16)
        cur = min(int(persist_scale.get_value()), max_mib)
        persist_scale.set_range(0, max(1, max_mib))
        persist_scale.set_increments(64, 512)
        persist_scale.set_value(cur)
        persist_scale.set_sensitive(cancel is None and max_mib >= 64)
        persist_val.set_text(_format_persist_label(cur))

    def on_persistence_changed(*_args):
        persist_val.set_text(_format_persist_label(int(persist_scale.get_value())))
        if not updating_controls:
            update_preview()

    def update_clusters(*_args):
        nonlocal updating_controls
        updating_controls = True
        try:
            clusters.remove_all()
            selected = records.get(combo.get_active_id())
            fs = filesystems.get_active_id()
            mode = modes.get_active_id()
            if not image or mode == "DD image" or not fs:
                clusters.set_sensitive(False)
                return
            disk_bytes = selected.size if selected else 64 * 1024**3
            default_sz, allowed = cluster_sizes(fs, disk_bytes, selected.sector_size if selected else 512)
            clusters.append("default", format_cluster_label(default_sz, is_default=True))
            for sz in allowed:
                if sz != default_sz:
                    clusters.append(str(sz), format_cluster_label(sz))
            clusters.set_active_id("default")
            clusters.set_sensitive(cancel is None and len(allowed) > 1)
        finally:
            update_persistence_bounds()
            updating_controls = False
            update_preview()

    def update_label_default():
        nonlocal updating_controls
        if not image or custom_label:
            return
        updating_controls = True
        try:
            fs = filesystems.get_active_id() or "FAT32"
            vol_entry.set_text(image.suggested_label(fs))
        finally:
            updating_controls = False

    def update_filesystems(*_args):
        nonlocal updating_controls
        updating_controls = True
        try:
            filesystems.remove_all()
            mode = modes.get_active_id()
            choices = image.filesystems(mode) if image and mode else []
            for choice in choices:
                filesystems.append(choice, choice)
            if choices:
                preferred = "FAT32" if (image.windows and "FAT32" in choices) else choices[0]
                filesystems.set_active_id(preferred)
            filesystems.set_sensitive(cancel is None and len(choices) > 1)
            vol_entry.set_sensitive(cancel is None and bool(choices))
            update_label_default()
        finally:
            updating_controls = False
        update_clusters()

    def update_targets(*_args):
        nonlocal updating_controls
        updating_controls = True
        try:
            targets.remove_all()
            mode = modes.get_active_id()
            scheme = schemes.get_active_id()
            choices = image.target_systems(mode, scheme) if image and mode and scheme else []
            for t in choices:
                targets.append(t, t)
            if choices:
                targets.set_active(0)
            targets.set_sensitive(cancel is None and len(choices) > 1)
        finally:
            updating_controls = False
        update_filesystems()

    def update_schemes(*_args):
        nonlocal updating_controls
        updating_controls = True
        try:
            schemes.remove_all()
            mode = modes.get_active_id()
            choices = image.partition_schemes(mode) if image and mode else []
            for s in choices:
                schemes.append(s, s)
            if choices:
                schemes.set_active(0)
            schemes.set_sensitive(cancel is None and len(choices) > 1)
        finally:
            updating_controls = False
        update_targets()

    def populate_boot_display(active_id="none", img_name=None):
        nonlocal updating_controls
        prev_upd = updating_controls
        updating_controls = True
        try:
            boot_display.remove_all()
            boot_display.append("nonboot", _("Non bootable"))
            if find_freedos_dir() is not None:
                boot_display.append("freedos", _("FreeDOS"))
            boot_display.append("none", _("Disk or ISO image (Please select)"))
            if img_name:
                boot_display.append("img", img_name)
            boot_display.set_active_id(active_id)
            boot_display.set_sensitive(cancel is None)
        finally:
            updating_controls = prev_upd

    def clear_image_controls():
        nonlocal image, custom_label, updating_controls
        image = None
        custom_label = False
        expected_hash.set_text("")
        hash_row.set_sensitive(False)
        hash_btn.set_sensitive(False)
        updating_controls = True
        try:
            for box in (modes, schemes, targets, filesystems, clusters):
                box.remove_all()
                box.set_sensitive(False)
            vol_entry.set_text("")
            vol_entry.set_sensitive(False)
            persist_scale.set_value(0)
            persist_scale.set_sensitive(False)
            persist_val.set_text(_("0 MB"))
        finally:
            updating_controls = False

    def apply_report(report, active_boot_id, img_name=None):
        nonlocal image, custom_label, updating_controls
        image = report
        is_file_image = getattr(report, "boot_kind", "") == ""
        hash_row.set_sensitive(is_file_image)
        hash_btn.set_sensitive(is_file_image)
        custom_label = False
        populate_boot_display(active_boot_id, img_name=img_name)
        updating_controls = True
        try:
            modes.remove_all()
            for mode in report.modes:
                label = _("Direct disk image (DD)") if mode == "DD image" else mode
                modes.append(mode, label)
            prefer_raw = report.raw and not (report.windows and report.efi and "FAT32" in report.filesystems("ISO extraction"))
            modes.set_active(report.modes.index("DD image") if prefer_raw else 0)
            modes.set_sensitive(len(report.modes) > 1)
        finally:
            updating_controls = False
        update_schemes()

    def on_boot_selection_changed(*_args):
        if updating_controls:
            return
        bid = boot_display.get_active_id()
        if bid == "nonboot":
            expected_hash.set_text("")
            apply_report(nonbootable_image(), "nonboot")
            append_log("Boot selection: Non bootable (empty format)")
        elif bid == "freedos":
            expected_hash.set_text("")
            apply_report(freedos_image(), "freedos")
            append_log("Boot selection: FreeDOS 1.4")
        elif bid == "none":
            clear_image_controls()
            update_preview()

    def finished_inspect(report, error):
        select_btn.set_sensitive(True)
        if error:
            clear_image_controls()
            populate_boot_display("none")
            preview.set_text(error)
            append_log(f"Image inspection failed: {error}")
            return False

        apply_report(report, "img", img_name=report.path.name)
        append_log(f"Selected image: {report.path} ({report.bytes / MIB:.1f} MiB, type={report.archive_type or 'raw'})")
        return False

    def load_image(filename):
        if not filename:
            return
        clear_image_controls()
        boot_display.set_sensitive(False)
        select_btn.set_sensitive(False)
        start.set_sensitive(False)
        preview.set_text(_("Scanning boot image…"))
        progress_bar.set_text(_("Scanning image…"))

        def inspect():
            try:
                report = inspect_image(filename)
            except (OSError, ValueError, subprocess.SubprocessError) as exc:
                GLib.idle_add(finished_inspect, None, str(exc))
            else:
                GLib.idle_add(finished_inspect, report, None)
            GLib.idle_add(progress_bar.set_text, _("Ready"))

        Thread(target=inspect, daemon=True).start()

    def choose_image(*_args):
        dlg = Gtk.FileChooserDialog(
            title=_("Select a boot image"),
            transient_for=window,
            action=Gtk.FileChooserAction.OPEN,
        )
        dlg.add_buttons(_("Cancel"), Gtk.ResponseType.CANCEL, _("Open"), Gtk.ResponseType.ACCEPT)
        flt = Gtk.FileFilter()
        flt.set_name(_("Boot images (*.iso, *.img, *.dd, *.vhd, *.vhdx, *.qcow2, *.gz, *.xz, *.zst, *.zip)"))
        flt.add_custom(
            Gtk.FileFilterFlags.FILENAME,
            lambda info, _: Path(info.filename).suffix.lower() in (".iso", ".img", ".dd", ".vhd", ".vhdx", ".qcow2", ".vdi", ".vmdk", ".gz", ".xz", ".zst", ".zip"),
            None,
        )
        dlg.add_filter(flt)
        if dlg.run() == Gtk.ResponseType.ACCEPT:
            load_image(dlg.get_filename())
        dlg.destroy()

    def reload(*_args):
        nonlocal first_scan
        previous = combo.get_active_id()
        combo.remove_all()
        records.clear()
        try:
            devices = scan(fixed.get_active())
        except (OSError, RuntimeError, ValueError, subprocess.TimeoutExpired) as exc:
            combo.set_sensitive(False)
            preview.set_text(f"Could not read devices. {exc}")
            return
        for device in devices:
            records[device.identity] = device
            combo.append(device.identity, device.label)
        combo.set_sensitive(bool(devices))
        if previous in records:
            combo.set_active_id(previous)
        elif first_scan and devices:
            combo.set_active(0)
        if devices:
            first_scan = False
        update_clusters()

    def display_progress(message, fraction):
        progress_bar.set_text(message)
        if fraction is None:
            progress_bar.pulse()
        else:
            progress_bar.set_fraction(fraction)
        return False

    def complete(message, outcome):
        nonlocal cancel, dirty_write
        cancel = None
        dirty_write = False
        for widget in (select_btn, boot_display, fixed, refresh, verify_combo, badblocks_check, settings_btn):
            widget.set_sensitive(True)
        badblocks_passes.set_sensitive(badblocks_check.get_active())
        if image:
            is_file_image = getattr(image, "boot_kind", "") == ""
            hash_row.set_sensitive(is_file_image)
            hash_btn.set_sensitive(is_file_image)
            modes.set_sensitive(len(image.modes) > 1)
            schemes.set_sensitive(len(image.partition_schemes(modes.get_active_id())) > 1)
            targets.set_sensitive(len(image.target_systems(modes.get_active_id(), schemes.get_active_id())) > 1)
            filesystems.set_sensitive(len(image.filesystems(modes.get_active_id())) > 1)
            vol_entry.set_sensitive(modes.get_active_id() != "DD image")
        update_persistence_bounds()
        close_btn.set_label(_("CLOSE"))
        close_btn.set_sensitive(True)
        reload()
        display_progress(outcome, 0.0 if outcome == _("Stopped") else 1.0)
        result.set_text(message)
        append_log(message)
        return False

    def begin(*_args):
        nonlocal cancel, dirty_write
        device = records.get(combo.get_active_id())
        if not device or not image or cancel is not None or not start.get_sensitive():
            return
        report = image
        expected = expected_hash.get_text().strip().lower()
        allow_fixed = fixed.get_active()
        mode = modes.get_active_id()
        raw = mode == "DD image"
        wtg = mode == "Windows To Go"
        scheme = schemes.get_active_id() or "GPT"
        filesystem = filesystems.get_active_id() or "FAT32"
        vol_label = sanitize_label(vol_entry.get_text(), filesystem)
        cluster_bytes = selected_cluster_bytes()
        verify_mode = verify_combo.get_active_id() or "full"
        check_bad_blocks = badblocks_check.get_active()
        bb_passes = int(badblocks_passes.get_active_id() or "1")
        persistence_mib = int(persist_scale.get_value()) if persist_scale.get_sensitive() else 0

        wim_index = 1
        if wtg:
            try:
                editions = inspect_wim_editions(report.path)
            except (ValueError, OSError, subprocess.SubprocessError) as exc:
                err = Gtk.MessageDialog(transient_for=window, modal=True, message_type=Gtk.MessageType.ERROR,
                                        buttons=Gtk.ButtonsType.OK, text=str(exc))
                err.run()
                err.destroy()
                return
            if len(editions) > 1:
                ed_dlg = Gtk.Dialog(title=_("Windows To Go Edition"), transient_for=window, modal=True)
                ed_dlg.add_buttons(_("Cancel"), Gtk.ResponseType.CANCEL, _("OK"), Gtk.ResponseType.OK)
                ed_dlg.set_default_response(Gtk.ResponseType.OK)
                ed_box = ed_dlg.get_content_area()
                ed_box.set_border_width(14)
                ed_box.set_spacing(8)
                ed_box.pack_start(Gtk.Label(label=_("Select Windows edition to install:"), xalign=0), False, False, 0)
                ed_combo = Gtk.ComboBoxText()
                for idx, sz_bytes, name in editions:
                    gib = sz_bytes / (1024**3)
                    ed_combo.append(str(idx), f"{idx}: {name} ({gib:.1f} GiB)" if sz_bytes else f"{idx}: {name}")
                ed_combo.set_active(0)
                ed_box.pack_start(ed_combo, False, False, 0)
                ed_dlg.show_all()
                ed_resp = ed_dlg.run()
                chosen_idx = int(ed_combo.get_active_id() or str(editions[0][0]))
                ed_dlg.destroy()
                if ed_resp != Gtk.ResponseType.OK:
                    return
                wim_index = chosen_idx
            elif editions:
                wim_index = editions[0][0]

        win_options = None
        if report.windows and not raw:
            wue_dlg = Gtk.Dialog(title=_("Windows User Experience"), transient_for=window, modal=True)
            wue_dlg.add_buttons(_("Cancel"), Gtk.ResponseType.CANCEL, _("OK"), Gtk.ResponseType.OK)
            wue_dlg.set_default_response(Gtk.ResponseType.OK)
            wue_box = wue_dlg.get_content_area()
            wue_box.set_border_width(14)
            wue_box.set_spacing(6)
            wue_heading = Gtk.Label(label=_("Customize Windows installation:"), xalign=0)
            cb_req = Gtk.CheckButton(label=_("Remove requirement for 4GB+ RAM, Secure Boot and TPM 2.0"))
            cb_req.set_active(True)
            cb_nro = Gtk.CheckButton(label=_("Remove requirement for an online Microsoft account"))
            cb_user = Gtk.CheckButton(label=_("Create a local account with username:"))
            user_entry = Gtk.Entry()
            user_entry.set_placeholder_text("user")
            user_entry.set_sensitive(False)
            user_entry.set_margin_start(22)
            cb_user.connect("toggled", lambda btn: user_entry.set_sensitive(btn.get_active()))
            cb_priv = Gtk.CheckButton(label=_("Disable data collection (Skip privacy questions)"))
            cb_bitl = Gtk.CheckButton(label=_("Disable BitLocker automatic device encryption"))
            for w in (wue_heading, cb_req, cb_nro, cb_user, user_entry, cb_priv, cb_bitl):
                wue_box.pack_start(w, False, False, 0)
            wue_dlg.show_all()
            while True:
                wue_resp = wue_dlg.run()
                if wue_resp != Gtk.ResponseType.OK:
                    wue_dlg.destroy()
                    return
                try:
                    uname = sanitize_username(user_entry.get_text()) if cb_user.get_active() else ""
                except ValueError as exc:
                    err = Gtk.MessageDialog(transient_for=wue_dlg, modal=True, message_type=Gtk.MessageType.ERROR,
                                            buttons=Gtk.ButtonsType.OK, text=str(exc))
                    err.run()
                    err.destroy()
                    continue
                win_options = WindowsOptions(
                    bypass_requirements=cb_req.get_active(),
                    bypass_nro=cb_nro.get_active(),
                    disable_data_collection=cb_priv.get_active(),
                    disable_bitlocker=cb_bitl.get_active(),
                    local_username=uname,
                )
                break
            wue_dlg.destroy()

        dialog = Gtk.MessageDialog(
            transient_for=window,
            modal=True,
            message_type=Gtk.MessageType.WARNING,
            text=_("WARNING: ALL DATA ON DEVICE '{}' WILL BE DESTROYED.").format(device.label),
        )
        serial = f"\nSerial: {device.serial}" if device.serial else ""
        target_desc = (
            _("Direct disk image (DD)")
            if raw
            else f"{scheme} / {filesystem} (Label: {vol_label}"
            + (f", Persistence: {persistence_mib} MiB)" if persistence_mib > 0 else ")")
        )
        check_desc = f"Expected source SHA-256: {expected}\n" if expected else ""
        bb_desc = (
            f"Bad-block check: {bb_passes} pass{'es' if bb_passes != 1 else ''}\n"
            if check_bad_blocks
            else ""
        )
        dialog.format_secondary_text(
            f"{device.path} ({device.identity}){serial}\n"
            f"Image: {report.path.name}\n"
            f"Target: {target_desc}\n{check_desc}{bb_desc}\n"
            "To continue with this operation, click Erase and write. To abort, click Cancel."
        )
        dialog.add_button(_("Cancel"), Gtk.ResponseType.CANCEL)
        dialog.add_button(_("Erase and write"), Gtk.ResponseType.ACCEPT)
        dialog.set_default_response(Gtk.ResponseType.CANCEL)
        response = dialog.run()
        dialog.destroy()
        if response != Gtk.ResponseType.ACCEPT:
            return

        cancel = Event()
        dirty_write = False
        token = cancel
        for widget in (combo, boot_display, fixed, refresh, select_btn, hash_btn, hash_row, modes, schemes, targets,
                       filesystems, clusters, vol_entry, persist_scale, verify_combo, badblocks_check,
                       badblocks_passes, settings_btn, start):
            widget.set_sensitive(False)
        close_btn.set_label(_("CANCEL"))
        result.set_text("")
        display_progress(_("Preparing installer"), 0.0)
        append_log(f"Starting write to {device.path} ({device.model}, serial={device.serial or 'n/a'}): {target_desc}, verify={verify_mode}")

        def worker():
            nonlocal dirty_write
            dirty = False

            def first_write():
                nonlocal dirty, dirty_write
                checkpoint(token)
                dirty = True
                dirty_write = True

            def progress(message, fraction):
                GLib.idle_add(display_progress, message, fraction)

            try:
                with tempfile.TemporaryDirectory(prefix="oxiflash-", dir=staging_dir_override) as directory:
                    work = Path(directory)

                    def confirm_current():
                        checkpoint(token)
                        return current_target(device, report.path, work, allow_fixed)

                    confirm_current()
                    source = report
                    if expected:
                        phase = _("Checking source SHA-256")
                        progress(phase, 0)
                        source = checked_source(report, expected, work, token, lambda f: progress(phase, f))
                        append_log(f"Source SHA-256 matched: {expected}")
                    use_rust = supports_rust_write(
                        raw,
                        scheme=scheme,
                        filesystem=filesystem,
                        boot_kind=getattr(report, "boot_kind", ""),
                        mode=mode or "",
                    )
                    staged = None
                    if not raw and not use_rust:
                        staged = stage(
                            source,
                            device.size,
                            work,
                            token,
                            progress,
                            filesystem=filesystem,
                            volume_label=vol_label,
                            cluster_size=cluster_bytes,
                            win_options=win_options,
                            log=append_log,
                        )
                    progress(_("Opening the selected drive"), None)
                    staged_wim = work / "install.wim"
                    with open_target(device, confirm_current) as fd:
                        if check_bad_blocks:
                            bb_res = run_bad_blocks(
                                fd,
                                device,
                                token,
                                progress,
                                first_write,
                                passes=bb_passes,
                                log=append_log,
                            )
                            if bb_res.bad_sectors > 0:
                                raise OSError(
                                    f"Bad-block check found {bb_res.bad_sectors} damaged sector(s); write aborted."
                                )
                        if use_rust:
                            res = run_rust_write(
                                fd,
                                source,
                                device,
                                work,
                                token,
                                progress,
                                first_write,
                                raw=raw,
                                filesystem=filesystem,
                                scheme=scheme,
                                volume_label=vol_label,
                                cluster_size=cluster_bytes,
                                verify_mode=verify_mode,
                                win_options=win_options,
                                log=append_log,
                                persistence_mib=persistence_mib,
                                mode=mode or "",
                                wim_index=wim_index,
                                wtg_layout_only=wtg,
                                staged_wim_path=staged_wim if wtg else None,
                            )
                        elif raw:
                            res = write_raw(
                                fd, source, device.size, token, progress, first_write,
                                verify_mode=verify_mode, log=append_log,
                            )
                        else:
                            res = write_and_verify(
                                fd, staged, token, progress, first_write,
                                verify_mode=verify_mode, log=append_log,
                            )
                    if wtg:
                        progress(_("Opening NTFS OS partition on target drive"), None)
                        with open_partition(device, 3, confirm_current) as (p3_fd, p3_off, p3_sz):
                            res = apply_rust_wtg_partition(
                                p3_fd,
                                staged_wim,
                                p3_off,
                                p3_sz,
                                device,
                                work,
                                token,
                                progress,
                                first_write,
                                wim_index=wim_index,
                                volume_label=vol_label,
                                verify_mode=verify_mode,
                                win_options=win_options,
                                log=append_log,
                            )
            except Exception as exc:
                reason = "Cancelled." if isinstance(exc, Cancelled) else str(exc)
                state = (
                    "The USB may contain incomplete media. Start again to recreate it."
                    if dirty
                    else "No installer bytes were written to the USB."
                )
                GLib.idle_add(complete, f"{reason} {state}", _("Stopped"))
            else:
                outcome = _("Written") if res.verify_mode == "off" else _("Verified")
                summary = (
                    f"{outcome} on {device.path} ({res.verify_mode}). "
                    f"Write: {res.write_mbps:.1f} MB/s. SHA-256: {res.digest}"
                )
                GLib.idle_add(complete, summary, outcome)

        Thread(target=worker, daemon=True).start()

    def on_close_or_cancel(*_args):
        if cancel is None:
            window.destroy()
            return False
        if dirty_write:
            confirm = Gtk.MessageDialog(
                transient_for=window,
                modal=True,
                message_type=Gtk.MessageType.WARNING,
                text=_("Cancel active write?"),
            )
            confirm.format_secondary_text(
                _("Cancelling while writing will leave incomplete media on the USB drive.")
            )
            confirm.add_buttons(_("Continue writing"), Gtk.ResponseType.NO, _("Cancel write"), Gtk.ResponseType.YES)
            confirm.set_default_response(Gtk.ResponseType.NO)
            resp = confirm.run()
            confirm.destroy()
            if resp != Gtk.ResponseType.YES:
                return True
        cancel.set()
        close_btn.set_sensitive(False)
        result.set_text(_("Cancelling - Please wait…"))
        return True

    def on_label_changed(*_args):
        nonlocal custom_label
        if not updating_controls:
            custom_label = True

    refresh_timer = 0

    def refresh_after_device_change(*_args):
        nonlocal refresh_timer
        if refresh_timer:
            GLib.source_remove(refresh_timer)

        def refresh_if_idle():
            nonlocal refresh_timer
            refresh_timer = 0
            if cancel is None:
                reload()
            return False

        refresh_timer = GLib.timeout_add(350, refresh_if_idle)

    monitor = Gio.VolumeMonitor.get()
    for signal in ("drive-connected", "drive-disconnected", "volume-added", "volume-removed"):
        monitor.connect(signal, refresh_after_device_change)

    about_btn.connect("clicked", open_about_dialog)
    settings_btn.connect("clicked", open_settings_dialog)
    log_btn.connect("clicked", open_log_window)
    badblocks_check.connect(
        "toggled",
        lambda btn: badblocks_passes.set_sensitive(cancel is None and btn.get_active()),
    )
    hash_btn.connect("clicked", open_checksum_dialog)
    expected_hash.connect("changed", update_preview)
    load_hash.connect("clicked", choose_checksum)
    boot_display.connect("changed", on_boot_selection_changed)
    select_btn.connect("clicked", choose_image)
    start.connect("clicked", begin)
    close_btn.connect("clicked", on_close_or_cancel)
    window.connect("delete-event", lambda *_args: on_close_or_cancel() if cancel is not None else False)
    combo.connect("changed", update_clusters)
    fixed.connect("toggled", reload)
    refresh.connect("clicked", reload)
    modes.connect("changed", lambda *_args: None if updating_controls else update_schemes())
    schemes.connect("changed", lambda *_args: None if updating_controls else update_targets())
    targets.connect("changed", lambda *_args: None if updating_controls else update_filesystems())
    filesystems.connect("changed", lambda *_args: None if updating_controls else (update_label_default(), update_clusters()))
    vol_entry.connect("changed", on_label_changed)
    persist_scale.connect("value-changed", on_persistence_changed)
    window.connect("destroy", Gtk.main_quit)

    populate_boot_display("none")
    reload()
    window.show_all()
    if initial_image:
        load_image(str(Path(initial_image).resolve()))
    Gtk.main()
