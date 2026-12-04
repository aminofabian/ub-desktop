#!/usr/bin/env python3
"""Pack the Windows build of Kiosk Desktop as an MSIX for the Microsoft Store.

Runs on macOS/Linux with the Python standard library only (no makeappx).
The package is left unsigned: the Store re-signs MSIX packages with a
Microsoft certificate, so no code-signing certificate is needed for this route.

Layout inside the package:
    kiosk-desktop.exe          the Tauri shell (cross-compiled by release.sh)
    resources/                 staged JRE, MariaDB, jar, config, print helpers
    Assets/                    StoreLogo + tile logos from src-tauri/icons
    AppxManifest.xml           from desktop/msix/AppxManifest.xml.in

Format notes (per Microsoft's APPX/MSIX package format):
  * ZIP with every part STORED (no compression, like `makeappx /nc`), no data
    descriptors, payload first, then AppxManifest.xml, AppxBlockMap.xml and
    [Content_Types].xml.
  * AppxBlockMap.xml lists every part except itself, [Content_Types].xml and
    the signature, with the local-file-header size and a SHA-256 hash for each
    64 KiB block of the uncompressed data.

Kiosk Print Bridge: add `--app print-bridge` (exe from print-bridge-app, the
PowerShell print engine from frontend/scripts in print/, no JRE/MariaDB).

Usage (identity values come from Partner Center → Product identity):
    python3 desktop/scripts/package-msix.py \
        --identity-name 12345Publisher.KioskPOS \
        --publisher "CN=XXXXXXXX-XXXX-XXXX-XXXX-XXXXXXXXXXXX" \
        --publisher-display-name "Zelisline" \
        [--display-name "Kiosk POS"] [--version 1.0.26.0] [--out path.msix]
"""
from __future__ import annotations

import argparse
import base64
import hashlib
import json
import re
import sys
import zipfile
from pathlib import Path
from urllib.parse import quote
from xml.sax.saxutils import escape

BLOCK = 64 * 1024
DESKTOP = Path(__file__).resolve().parent.parent
SRC = DESKTOP / "src-tauri"
BRIDGE = DESKTOP / "print-bridge-app"
PRINT_SCRIPTS = DESKTOP.parent / "frontend" / "scripts"
WIN_RELEASE = "target/x86_64-pc-windows-msvc/release"

# What each app puts in its package. `desktop` is Kiosk POS (the default, so the
# existing command line is unchanged); `print-bridge` is the Store app Kiosk
# Print Bridge (docs/plans/PRINT_BRIDGE_MICROSOFT_STORE_PLAN.md, phase 4).
APPS = {
    "desktop": {
        "manifest": DESKTOP / "msix/AppxManifest.xml.in",
        "tauri_conf": SRC / "tauri.conf.json",
        "display_name": "Kiosk POS",
        "exe_name": "kiosk-desktop.exe",
        "exe": SRC / WIN_RELEASE / "kiosk-desktop.exe",
        "out_dir": SRC / WIN_RELEASE / "bundle/msix",
        "out_stem": "kiosk-desktop",
    },
    "print-bridge": {
        "manifest": DESKTOP / "msix/PrintBridge.AppxManifest.xml.in",
        "tauri_conf": BRIDGE / "tauri.conf.json",
        "display_name": "Kiosk Print Bridge",
        "exe_name": "kiosk-print-bridge.exe",
        "exe": BRIDGE / WIN_RELEASE / "kiosk-print-bridge.exe",
        "out_dir": BRIDGE / WIN_RELEASE / "bundle/msix",
        "out_stem": "kiosk-print-bridge",
    },
}
# The Windows print engine the bridge runs (the same files the desktop bundles).
PRINT_ENGINE = ("till-print-bridge-windows.ps1", "windows-raw-print.ps1")

CONTENT_TYPES = {
    "exe": "application/x-msdownload",
    "dll": "application/x-msdownload",
    "png": "image/png",
    "xml": "application/xml",
    "json": "application/json",
    "jar": "application/java-archive",
    "txt": "text/plain",
    "ps1": "text/plain",
}


def msix_version(app_version: str) -> str:
    parts = [int(p) for p in app_version.split(".")]
    if len(parts) != 3:
        raise SystemExit(f"unexpected app version {app_version!r}")
    major, minor, patch = parts
    # The Store forbids 0 as the first part and reserves the fourth.
    if major == 0:
        return f"1.{minor}.{patch}.0"
    return f"{major}.{minor}.{patch}.0"


def part_name(rel: str) -> str:
    """ZIP entry name: forward slashes, OPC-safe percent-encoding."""
    return "/".join(quote(seg, safe="!$&'()*+,;=@-._~") for seg in rel.split("/"))


def collect(layout: dict[str, Path]) -> list[tuple[str, Path]]:
    """(relative path with '/', source file) for every file, sorted."""
    files: list[tuple[str, Path]] = []
    for dest, src in layout.items():
        if src.is_file():
            files.append((dest, src))
            continue
        for p in sorted(src.rglob("*")):
            if p.is_file() and p.name != ".DS_Store":
                files.append((f"{dest}/{p.relative_to(src).as_posix()}", p))
    seen = set()
    for rel, _ in files:
        low = rel.lower()
        if low in seen:
            raise SystemExit(f"duplicate path (case-insensitive) in package: {rel}")
        seen.add(low)
    return files


def block_hashes(data_iter) -> list[str]:
    out = []
    for chunk in data_iter:
        out.append(base64.b64encode(hashlib.sha256(chunk).digest()).decode())
    return out


def iter_blocks(path: Path | None, data: bytes | None):
    if data is not None:
        for i in range(0, len(data), BLOCK):
            yield data[i : i + BLOCK]
        return
    with open(path, "rb") as f:
        while True:
            chunk = f.read(BLOCK)
            if not chunk:
                break
            yield chunk


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--app", choices=sorted(APPS), default="desktop", help="which app to package (default: desktop = Kiosk POS)")
    ap.add_argument("--identity-name", required=True)
    ap.add_argument("--publisher", required=True, help='e.g. "CN=…" exactly as in Partner Center')
    ap.add_argument("--publisher-display-name", required=True)
    ap.add_argument("--display-name", help="default: Kiosk POS / Kiosk Print Bridge")
    ap.add_argument("--version", help="MSIX version a.b.c.0 (default: from tauri.conf.json)")
    ap.add_argument("--exe", help="default: the app's x86_64-pc-windows-msvc release exe")
    ap.add_argument("--resources", default=str(SRC / "Resources-windows"), help="desktop only")
    ap.add_argument("--print-scripts", default=str(PRINT_SCRIPTS), help="print-bridge only: folder with the PowerShell print engine")
    ap.add_argument("--icons", default=str(SRC / "icons"))
    ap.add_argument("--out")
    args = ap.parse_args()
    app = APPS[args.app]
    display_name = args.display_name or app["display_name"]

    app_version = json.loads(app["tauri_conf"].read_text())["version"]
    version = args.version or msix_version(app_version)
    if not re.fullmatch(r"[1-9]\d{0,4}\.\d{1,5}\.\d{1,5}\.0", version):
        raise SystemExit(f"invalid MSIX version {version!r} (need a.b.c.0, a ≥ 1)")

    exe, res, icons = Path(args.exe or app["exe"]), Path(args.resources), Path(args.icons)
    if args.app == "desktop":
        for p in (exe, res / "jre", res / "mariadb", res / "jar"):
            if not p.exists():
                raise SystemExit(f"missing build output: {p} — run release.sh first")
    else:
        if not exe.exists():
            raise SystemExit(
                f"missing build output: {exe} — run `cargo tauri build --runner cargo-xwin "
                "--target x86_64-pc-windows-msvc` in print-bridge-app first"
            )
        for name in PRINT_ENGINE:
            if not (Path(args.print_scripts) / name).is_file():
                raise SystemExit(f"missing print engine {Path(args.print_scripts) / name}")
    for name in ("StoreLogo.png", "Square150x150Logo.png", "Square44x44Logo.png"):
        if not (icons / name).exists():
            raise SystemExit(f"missing icon {icons / name}")

    manifest = app["manifest"].read_text(encoding="utf-8")
    for key, val in {
        "IDENTITY_NAME": args.identity_name,
        "PUBLISHER": args.publisher,
        "PUBLISHER_DISPLAY_NAME": args.publisher_display_name,
        "DISPLAY_NAME": display_name,
        "VERSION": version,
    }.items():
        manifest = manifest.replace(f"@{key}@", escape(val, {'"': "&quot;"}))
    if "@" in re.sub(r"<!--.*?-->", "", manifest, flags=re.S):
        raise SystemExit("unfilled placeholder left in AppxManifest.xml")
    manifest_bytes = manifest.encode("utf-8")

    layout: dict[str, Path] = {app["exe_name"]: exe}
    if args.app == "desktop":
        layout["resources"] = res
    else:
        # print/ next to the exe: the first place the app looks (print-bridge-app/src/main.rs).
        for name in PRINT_ENGINE:
            layout[f"print/{name}"] = Path(args.print_scripts) / name
    layout["Assets/StoreLogo.png"] = icons / "StoreLogo.png"
    layout["Assets/Square150x150Logo.png"] = icons / "Square150x150Logo.png"
    layout["Assets/Square44x44Logo.png"] = icons / "Square44x44Logo.png"
    files = collect(layout)

    out = Path(args.out) if args.out else app["out_dir"] / f"{app['out_stem']}-{version}-x64.msix"
    out.parent.mkdir(parents=True, exist_ok=True)
    if out.exists():
        out.unlink()

    blockmap_entries: list[str] = []
    extensions: set[str] = set()
    no_ext_parts: list[str] = []

    def record(zf: zipfile.ZipFile, rel: str, size: int, hashes: list[str]) -> None:
        info = zf.getinfo(part_name(rel))
        lfh = 30 + len(info.filename.encode("utf-8")) + len(info.extra)
        win = escape(rel.replace("/", "\\"), {'"': "&quot;"})
        blocks = "".join(f'<Block Hash="{h}"/>' for h in hashes)
        blockmap_entries.append(f'<File Name="{win}" Size="{size}" LfhSize="{lfh}">{blocks}</File>')
        ext = rel.rsplit(".", 1)[-1].lower() if "." in rel.rsplit("/", 1)[-1] else ""
        if ext:
            extensions.add(ext)
        else:
            no_ext_parts.append(rel)

    total = 0
    with zipfile.ZipFile(out, "w", compression=zipfile.ZIP_STORED, allowZip64=True) as zf:
        for rel, src in files:
            zf.write(src, part_name(rel))
            size = src.stat().st_size
            total += size
            record(zf, rel, size, block_hashes(iter_blocks(src, None)))
        zf.writestr(zipfile.ZipInfo("AppxManifest.xml", date_time=(2026, 1, 1, 0, 0, 0)), manifest_bytes)
        record(zf, "AppxManifest.xml", len(manifest_bytes), block_hashes(iter_blocks(None, manifest_bytes)))

        blockmap = (
            '<?xml version="1.0" encoding="UTF-8" standalone="no"?>\n'
            '<BlockMap xmlns="http://schemas.microsoft.com/appx/2010/blockmap" '
            'HashMethod="http://www.w3.org/2001/04/xmlenc#sha256">'
            + "".join(blockmap_entries)
            + "</BlockMap>"
        )
        zf.writestr(zipfile.ZipInfo("AppxBlockMap.xml", date_time=(2026, 1, 1, 0, 0, 0)), blockmap.encode("utf-8"))

        defaults = "".join(
            f'<Default Extension="{escape(e)}" ContentType="{CONTENT_TYPES.get(e, "application/octet-stream")}"/>'
            for e in sorted(extensions)
        )
        overrides = '<Override PartName="/AppxManifest.xml" ContentType="application/vnd.ms-appx.manifest+xml"/>'
        overrides += '<Override PartName="/AppxBlockMap.xml" ContentType="application/vnd.ms-appx.blockmap+xml"/>'
        overrides += "".join(
            f'<Override PartName="/{escape(part_name(p))}" ContentType="application/octet-stream"/>'
            for p in no_ext_parts
        )
        content_types = (
            '<?xml version="1.0" encoding="UTF-8"?>\n'
            '<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">'
            + defaults + overrides + "</Types>"
        )
        zf.writestr(zipfile.ZipInfo("[Content_Types].xml", date_time=(2026, 1, 1, 0, 0, 0)), content_types.encode("utf-8"))

    print(f"MSIX {version} ({len(files) + 1} parts, {total / 1e6:.0f} MB payload) → {out}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
