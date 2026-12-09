# OxiFlash - Rufus-inspired bootable USB creator for Linux
# Copyright (C) 2026 OxiFlash contributors
# SPDX-License-Identifier: GPL-3.0-or-later

"""Windows User Experience (unattend.xml / boot.wim) customization helpers."""

from dataclasses import dataclass
from pathlib import Path
import re
import subprocess
import tempfile
from xml.sax.saxutils import escape

DISALLOWED_USERNAMES = frozenset({
    "administrator",
    "guest",
    "defaultaccount",
    "wdagutilityaccount",
    "system",
    "localservice",
    "networkservice",
    "defaultuser0",
})
INVALID_USERNAME_RE = re.compile(r'["/\\\[\]:|<>+=;,?*@%\x00-\x1f]')
LABCONFIG_BYPASSES = (
    "BypassTPMCheck",
    "BypassSecureBootCheck",
    "BypassRAMCheck",
    "BypassCPUCheck",
    "BypassStorageCheck",
)


@dataclass(frozen=True)
class WindowsOptions:
    """Rufus-style Windows User Experience customization options."""

    bypass_requirements: bool = False
    bypass_nro: bool = False
    disable_data_collection: bool = False
    disable_bitlocker: bool = False
    local_username: str = ""

    @property
    def any_enabled(self):
        return bool(
            self.bypass_requirements
            or self.bypass_nro
            or self.disable_data_collection
            or self.disable_bitlocker
            or self.local_username.strip()
        )

    @property
    def needs_winpe(self):
        return bool(self.bypass_requirements)


def sanitize_username(username):
    """Sanitize a local account name per Windows and Rufus 4.16 rules."""
    clean = INVALID_USERNAME_RE.sub("_", (username or "").strip()).rstrip(". ")[:20]
    if not clean:
        return ""
    if clean.casefold() in DISALLOWED_USERNAMES:
        raise ValueError(f"'{clean}' is reserved by Windows and cannot be used as a local account name.")
    return clean


def detect_boot_wim_info(boot_wim_path):
    """Return (setup_index, xml_arch) from a Windows boot.wim using wimlib-imagex info."""
    res = subprocess.run(
        ["wimlib-imagex", "info", str(boot_wim_path)],
        capture_output=True,
        text=True,
        check=True,
        timeout=30,
    )
    boot_index = None
    image_count = 1
    current_index = None
    arches = {}
    setup_index = None
    for raw_line in res.stdout.splitlines():
        line = raw_line.strip()
        if line.startswith("Boot Index:"):
            val = line.split(":", 1)[1].strip()
            if val.isdigit():
                boot_index = int(val)
        elif line.startswith("Image Count:"):
            val = line.split(":", 1)[1].strip()
            if val.isdigit():
                image_count = int(val)
        elif line.startswith("Index:"):
            val = line.split(":", 1)[1].strip()
            if val.isdigit():
                current_index = int(val)
        elif line.startswith("Name:") and current_index is not None:
            if "setup" in line.split(":", 1)[1].casefold():
                setup_index = current_index
        elif line.startswith("Architecture:") and current_index is not None:
            arch_raw = line.split(":", 1)[1].strip().casefold()
            if arch_raw in ("x86_64", "amd64"):
                arches[current_index] = "amd64"
            elif arch_raw in ("x86", "i386"):
                arches[current_index] = "x86"
            elif arch_raw in ("arm64", "aarch64"):
                arches[current_index] = "arm64"

    if setup_index is None:
        setup_index = boot_index if boot_index is not None else (2 if image_count >= 2 else 1)
    if setup_index > image_count:
        setup_index = 1
    return setup_index, arches.get(setup_index, "amd64")


def build_unattend_xml(options, arch="amd64"):
    """Generate a Rufus-compatible unattend.xml document for selected Windows options."""
    if not options.any_enabled:
        return ""
    ns = (
        'xmlns:wcm="http://schemas.microsoft.com/WMIConfig/2002/State" '
        'xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance" '
        'publicKeyToken="31bf3856ad364e35" versionScope="nonSxS"'
    )
    lines = [
        '<?xml version="1.0" encoding="utf-8"?>',
        '<unattend xmlns="urn:schemas-microsoft-com:unattend">',
    ]

    if options.needs_winpe:
        lines.extend([
            '  <settings pass="windowsPE">',
            f'    <component name="Microsoft-Windows-Setup" processorArchitecture="{arch}" language="neutral" {ns}>',
            "      <UserData>",
            "        <AcceptEula>true</AcceptEula>",
            "        <ProductKey>",
            "          <Key />",
            "        </ProductKey>",
            "      </UserData>",
            "      <RunSynchronous>",
        ])
        for order, key_name in enumerate(LABCONFIG_BYPASSES, start=1):
            lines.extend([
                '        <RunSynchronousCommand wcm:action="add">',
                f"          <Order>{order}</Order>",
                f"          <Path>reg add HKLM\\SYSTEM\\Setup\\LabConfig /v {key_name} /t REG_DWORD /d 1 /f</Path>",
                "        </RunSynchronousCommand>",
            ])
        lines.extend([
            "      </RunSynchronous>",
            "    </component>",
            "  </settings>",
        ])

    if options.bypass_nro:
        lines.extend([
            '  <settings pass="specialize">',
            f'    <component name="Microsoft-Windows-Deployment" processorArchitecture="{arch}" language="neutral" {ns}>',
            "      <RunSynchronous>",
            '        <RunSynchronousCommand wcm:action="add">',
            "          <Order>1</Order>",
            '          <Path>reg add "HKLM\\Software\\Microsoft\\Windows\\CurrentVersion\\OOBE" /v BypassNRO /t REG_DWORD /d 1 /f</Path>',
            "        </RunSynchronousCommand>",
            "      </RunSynchronous>",
            "    </component>",
            "  </settings>",
        ])

    username = sanitize_username(options.local_username)
    if options.disable_data_collection or options.disable_bitlocker or username:
        lines.append('  <settings pass="oobeSystem">')
        if options.disable_data_collection or username:
            lines.append(
                f'    <component name="Microsoft-Windows-Shell-Setup" processorArchitecture="{arch}" language="neutral" {ns}>'
            )
            if options.disable_data_collection:
                lines.extend([
                    "      <OOBE>",
                    "        <HideEULAPage>true</HideEULAPage>",
                    "        <ProtectYourPC>3</ProtectYourPC>",
                    "      </OOBE>",
                ])
            if username:
                safe_user = escape(username)
                lines.extend([
                    "      <UserAccounts>",
                    "        <LocalAccounts>",
                    '          <LocalAccount wcm:action="add">',
                    f"            <Name>{safe_user}</Name>",
                    f"            <DisplayName>{safe_user}</DisplayName>",
                    "            <Group>Administrators;Power Users</Group>",
                    "            <Password>",
                    "              <Value>UABhAHMAcwB3AG8AcgBkAA==</Value>",
                    "              <PlainText>false</PlainText>",
                    "            </Password>",
                    "          </LocalAccount>",
                    "        </LocalAccounts>",
                    "      </UserAccounts>",
                    "      <FirstLogonCommands>",
                    '        <SynchronousCommand wcm:action="add">',
                    "          <Order>1</Order>",
                    f'          <CommandLine>net user "{safe_user}" /logonpasswordchg:yes</CommandLine>',
                    "        </SynchronousCommand>",
                    '        <SynchronousCommand wcm:action="add">',
                    "          <Order>2</Order>",
                    "          <CommandLine>net accounts /maxpwage:unlimited</CommandLine>",
                    "        </SynchronousCommand>",
                    "      </FirstLogonCommands>",
                ])
            lines.append("    </component>")

        if options.disable_bitlocker:
            lines.extend([
                f'    <component name="Microsoft-Windows-SecureStartup-FilterDriver" processorArchitecture="{arch}" language="neutral" {ns}>',
                "      <PreventDeviceEncryption>true</PreventDeviceEncryption>",
                "    </component>",
                f'    <component name="Microsoft-Windows-EnhancedStorage-Adm" processorArchitecture="{arch}" language="neutral" {ns}>',
                "      <TCGSecurityActivationDisabled>1</TCGSecurityActivationDisabled>",
                "    </component>",
            ])
        lines.append("  </settings>")

    lines.append("</unattend>")
    return "\n".join(lines) + "\n"


def apply_windows_customization(root_dir, options, run_tool_fn, cancel, *, log=None):
    """Apply Rufus-compatible Windows customization to a staged or extracted installer tree."""
    if not options or not options.any_enabled:
        return
    root = Path(root_dir)
    sources = root / "sources"
    if not sources.is_dir():
        sources = next((p for p in root.iterdir() if p.is_dir() and p.name.casefold() == "sources"), sources)

    if options.needs_winpe:
        appraiser = next((p for p in sources.iterdir() if p.is_file() and p.name.casefold() == "appraiserres.dll"), None)
        if appraiser is not None:
            backup = appraiser.with_name(appraiser.name + ".bak")
            appraiser.replace(backup)
            appraiser.write_bytes(b"")
            if log:
                log("Created empty sources/appraiserres.dll placeholder for bypass")

        boot_wim = next((p for p in sources.iterdir() if p.is_file() and p.name.casefold() == "boot.wim"), None)
        if boot_wim is None:
            raise ValueError("Missing sources/boot.wim for Windows requirement bypass.")
        setup_index, arch = detect_boot_wim_info(boot_wim)
        xml_text = build_unattend_xml(options, arch=arch)
        with tempfile.NamedTemporaryFile("w", encoding="utf-8", suffix=".xml", delete=False) as tf:
            tf.write(xml_text)
            xml_path = Path(tf.name)
        try:
            run_tool_fn(
                [
                    "wimlib-imagex",
                    "update",
                    str(boot_wim),
                    str(setup_index),
                    f"--command=add {xml_path} /Autounattend.xml",
                ],
                cancel,
            )
        finally:
            xml_path.unlink(missing_ok=True)
        if log:
            log(f"Applied Autounattend.xml to {boot_wim.name} (index {setup_index}, {arch})")
    else:
        xml_text = build_unattend_xml(options, arch="amd64")
        panther = sources / "$OEM$" / "$$" / "Panther"
        panther.mkdir(parents=True, exist_ok=True)
        (panther / "unattend.xml").write_text(xml_text, encoding="utf-8")
        if log:
            log("Added sources/$OEM$/$$/Panther/unattend.xml")
