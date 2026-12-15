"""Build the static site: python3 .github/build_pages.py /tmp/oxiflash-site

Requires markdown-it-py. Render from the checkout that triggered Pages, so reading
a test never depends on a second site or on a mutable raw GitHub URL.
"""
import gettext
import html
import json
import posixpath
import shutil
import sys
from pathlib import Path
from urllib.parse import urlsplit

from markdown_it import MarkdownIt

REPO = "https://github.com/loftyabhi/oxiflash"
DOCS = {
    "benchmarks": ("Benchmarks", "docs/BENCHMARKS.md"),
    "architecture": ("Architecture", "docs/ARCHITECTURE.md"),
    "roadmap": ("Roadmap", "ROADMAP.md"),
    "changelog": ("Changelog", "CHANGELOG.md"),
    "security": ("Security", "SECURITY.md"),
    "contributing": ("Contributing", "CONTRIBUTING.md"),
}
LOGS = {
    "boot-log": ("Secure Boot log", "docs/evidence/win11-secure-boot.log"),
    "control": ("Unsigned control", "docs/evidence/unsigned-control.log"),
    "smoke": ("UEFI test script", "docs/evidence/uefi-ntfs-smoke.sh"),
}
SOURCES = {
    "readme": "README.md",
    "cargo": "rust/oxiflash-core/Cargo.toml",
    "core": "rust/oxiflash-core/src/lib.rs",
    "pipeline": "rust/oxiflash-core/src/pipeline.rs",
    "app": "oxiflash/__init__.py",
    "ui": "oxiflash/ui.py",
    "desktop": "oxiflash/paths.py",
    "deb": "packaging/build-deb.sh",
    "rpm": "packaging/rpm/oxiflash.spec",
    "appimage": "packaging/appimage/build-appimage.sh",
    "arch": "packaging/aur/PKGBUILD",
    "flatpak": "packaging/flatpak/io.github.loftyabhi.OxiFlash.yml",
    "license": "LICENSE",
}
GROUPS = {"Documentation": DOCS, "Test logs and script": LOGS,
          "Source files": {key: (path, path) for key, path in SOURCES.items()}}
FILES = {path: key for group in GROUPS.values() for key, (_, path) in group.items()}

# One entry per distinct capture. Several test paths in the repository share bytes.
CAPTURES = [
    ("hp-usb-win11-setup", "windows", "Windows 11 Setup", "HP USB · Language selection"),
    ("mint-mbr-syslinux", "linux", "Linux Mint 22.3", "QEMU · Legacy BIOS boot menu"),
    ("hp-usb-split-wim", "windows secure", "Split Windows image", "HP USB · FAT32 installer files"),
    ("mint-22.3-verified", "desktop", "Full write verified", "Mint VM · OxiFlash v0.2.0"),
    ("hp-usb-secure-boot", "windows secure", "Secure Boot check", "HP USB · Windows setup console"),
    ("hp-usb-mint-grub", "linux", "GRUB boot menu", "HP USB · Linux Mint 22.3"),
    ("hp-usb-win11-ntfs-setup", "windows secure", "NTFS installer", "HP USB · Windows driver prompt"),
    ("mint-22.3-ready", "desktop", "Ready to write", "Mint VM · OxiFlash v0.2.0"),
    ("hp-usb-mint-boot", "linux", "Mint kernel startup", "HP USB · Boot splash"),
    ("win11-client-26300-setup", "windows secure", "Windows 11 build 26300", "QEMU · Setup loading"),
    ("linux-start-secure-boot", "windows secure", "UEFI boot check", "Windows setup console"),
    ("linux-start-split-wim", "windows secure", "Split WIM file list", "Windows setup console"),
    ("win11-install-wim", "windows", "Windows image files", "Windows setup console"),
    ("rufus-4.16-winpe", "desktop", "WinPE reference", "Comparison only · Third-party UI"),
]


def gallery(out):
    cards, seen = [], {}
    for name, tags, title, detail in CAPTURES:
        file = Path("docs/evidence") / (name + ".png")
        content = file.read_bytes()
        if content in seen:
            raise ValueError(f"Duplicate gallery image: {name}")
        seen[content] = name
        shutil.copyfile(file, out / "assets" / file.name)
        cards.append(f'''<a class="capture" data-tags="{tags}" href="assets/{file.name}">
          <img loading="lazy" decoding="async" src="assets/{file.name}" alt="" />
          <strong>{title}</strong><small>{detail}</small>
          <svg class="icon" aria-hidden="true"><use href="assets/icons.svg#expand"/></svg>
        </a>''')
    return "\n".join(cards), seen


def render_doc(path, text, images):
    md = MarkdownIt("commonmark", {"html": False}).enable("table")
    tokens = md.parse(text)
    for token in tokens:
        for link in token.children or []:
            if link.type != "link_open":
                continue
            url = urlsplit(link.attrGet("href"))
            if url.scheme or url.netloc or not url.path:
                continue
            target = posixpath.normpath(posixpath.join(posixpath.dirname(path), url.path))
            kind = "tree" if Path(target).is_dir() else "blob"
            href = f"{REPO}/{kind}/main/{target}"
            if target in FILES:
                link.attrSet("data-read", FILES[target])
            elif target.startswith("docs/evidence/") and target.endswith(".png"):
                image = images[Path(target).read_bytes()]
                href = f"assets/{image}.png"
                link.attrSet("data-preview", "")
            link.attrSet("href", href + ("#" + url.fragment if url.fragment else ""))
    return md.renderer.render(tokens, md.options, {})


def library(out, images):
    (out / "library").mkdir(exist_ok=True)
    groups = []
    for group, files in GROUPS.items():
        groups.append(f'<optgroup label="{group}">')
        for key, (title, path) in files.items():
            raw = Path(path).read_text(encoding="utf-8")
            data = {"path": path, "raw": raw}
            if key in DOCS:
                data["html"] = render_doc(path, raw, images)
            (out / "library" / f"{key}.json").write_text(json.dumps(data), encoding="utf-8")
            groups.append(f'<option value="{key}" data-url="{REPO}/blob/main/{path}">{html.escape(title)}</option>')
        groups.append("</optgroup>")
    return "\n".join(groups)


def translations():
    strings = ["_Device", "_Boot selection", "_Partition scheme", "_Target system",
               "_File system", "Ready", "START", "Preparing installer", "Written", "Verified"]
    result = {}
    for lang in ("en", "de", "es", "fr", "hi"):
        catalog = gettext.translation("oxiflash", "locale", [lang], fallback=lang == "en")
        result[lang] = {s.strip("_"): catalog.gettext(s).replace("_", "") for s in strings}
    return json.dumps(result).replace("<", r"\u003c")


def build(out):
    shutil.copytree("site", out, dirs_exist_ok=True)
    index = out / "index.html"
    page = index.read_text(encoding="utf-8")
    cards, images = gallery(out)
    for marker, value in [("<!-- captures -->", cards), ("<!-- files -->", library(out, images)),
                          ('"DEMO_TRANSLATIONS"', translations())]:
        if page.count(marker) != 1:
            raise ValueError(f"Missing or duplicated template marker: {marker}")
        page = page.replace(marker, value)
    index.write_text(page, encoding="utf-8")


if __name__ == "__main__":
    build(Path(sys.argv[1]))
