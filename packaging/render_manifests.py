#!/usr/bin/env python3
"""Render and validate Linux (AUR, Flatpak) and Windows (Winget, Scoop)
packaging manifests for The Dam Browser (TDB) from a single source of truth.

Pure Python standard library (optional PyYAML for extra YAML parsing checks).
"""

from __future__ import annotations

import argparse
import json
import re
import shutil
import subprocess
import sys
import xml.etree.ElementTree as ET
from pathlib import Path

REPO_OWNER = "eastonhill"
REPO_NAME = "the-dam-browser"
REPO_URL = f"https://github.com/{REPO_OWNER}/{REPO_NAME}"
APP_ID = "io.github.eastonhill.TheDamBrowser"
WINGET_ID = "EastonHill.TheDamBrowser"
WINGET_SCHEMA_VERSION = "1.9.0"
SUMMARY = "An independent web browser written from scratch in Rust"
HEX64_RE = re.compile(r"^[0-9a-fA-F]{64}$")
DATE_RE = re.compile(r"^\d{4}-\d{2}-\d{2}$")


def normalize_tag(tag: str) -> tuple[str, str]:
    tag = tag.strip()
    if not tag:
        raise ValueError("release tag must not be empty")
    if not tag.startswith(("v", "V")):
        tag = f"v{tag}"
    version = tag[1:]
    if not re.match(r"^\d+\.\d+\.\d+(?:-[0-9A-Za-z.]+)?$", version):
        raise ValueError(f"unsupported release version format: {version!r}")
    return tag, version


def arch_pkgver(version: str) -> str:
    """Convert semver like 0.1.3-preview -> 0.1.3preview so libalpm vercmp
    sorts pre-releases strictly before the final 0.1.3 release without epoch."""
    if "-" not in version:
        return version
    base, pre = version.split("-", 1)
    pre_clean = re.sub(r"[^0-9A-Za-z.]", "", pre)
    return f"{base}{pre_clean}"


def require_sha256(value: str, label: str, allow_skip: bool = False) -> str:
    v = value.strip()
    if allow_skip and v == "SKIP":
        return "SKIP"
    if not HEX64_RE.match(v):
        raise ValueError(f"{label} must be a 64-character hex SHA-256 (got {value!r})")
    return v.lower()


def render_aur_bin_pkgbuild(tag: str, version: str, linux_sha256: str) -> str:
    pkgver = arch_pkgver(version)
    return f"""# Maintainer: eastonhill <https://github.com/eastonhill/the-dam-browser>
pkgname=the-dam-browser-bin
_tag={tag}
pkgver={pkgver}
pkgrel=1
pkgdesc="{SUMMARY} (prebuilt binary)"
arch=('x86_64')
url="{REPO_URL}"
license=('MIT')
depends=('glibc' 'gcc-libs')
optdepends=(
  'wayland: native Wayland windowing support'
  'libx11: X11 windowing support'
  'libglvnd: OpenGL/EGL GPU compositing and WebGL'
  'libpulse: audio playback via PulseAudio or PipeWire'
  'ffmpeg: system H.264 and AAC video/audio decoding'
)
provides=('the-dam-browser' 'slopbrowse')
conflicts=('the-dam-browser' 'the-dam-browser-git')
options=('!strip' '!debug')
source=("${{pkgname}}-${{_tag}}.tar.gz::${{url}}/releases/download/${{_tag}}/the-dam-browser-${{_tag}}-linux-x86_64.tar.gz")
sha256sums=('{linux_sha256}')

package() {{
  local stage="the-dam-browser-${{_tag}}-linux-x86_64"
  cd "${{srcdir}}/${{stage}}"

  install -Dm755 slopbrowse "${{pkgdir}}/usr/bin/slopbrowse"
  ln -sf slopbrowse "${{pkgdir}}/usr/bin/the-dam-browser"

  install -Dm644 icon.svg "${{pkgdir}}/usr/share/icons/hicolor/scalable/apps/{APP_ID}.svg"
  ln -sf "{APP_ID}.svg" "${{pkgdir}}/usr/share/icons/hicolor/scalable/apps/slopbrowse.svg"

  if [[ -f "{APP_ID}.desktop" ]]; then
    install -Dm644 "{APP_ID}.desktop" "${{pkgdir}}/usr/share/applications/{APP_ID}.desktop"
  else
    install -dm755 "${{pkgdir}}/usr/share/applications"
    cat > "${{pkgdir}}/usr/share/applications/{APP_ID}.desktop" <<'EOF'
[Desktop Entry]
Version=1.5
Type=Application
Name=The Dam Browser
GenericName=Web Browser
Comment={SUMMARY}
Keywords=web;browser;internet;slopbrowse;tdb;
Exec=slopbrowse %u
Icon={APP_ID}
Terminal=false
Categories=Network;WebBrowser;
MimeType=text/html;text/xml;application/xhtml+xml;x-scheme-handler/http;x-scheme-handler/https;
StartupNotify=true
StartupWMClass=slopbrowse
EOF
  fi

  if [[ -f "{APP_ID}.metainfo.xml" ]]; then
    install -Dm644 "{APP_ID}.metainfo.xml" "${{pkgdir}}/usr/share/metainfo/{APP_ID}.metainfo.xml"
  fi

  install -Dm644 LICENSE "${{pkgdir}}/usr/share/licenses/${{pkgname}}/LICENSE"
  install -Dm644 THIRD_PARTY_NOTICES.md "${{pkgdir}}/usr/share/licenses/${{pkgname}}/THIRD_PARTY_NOTICES.md"
  install -Dm644 README.md "${{pkgdir}}/usr/share/doc/${{pkgname}}/README.md"
}}
"""


def render_aur_bin_srcinfo(tag: str, version: str, linux_sha256: str) -> str:
    pkgver = arch_pkgver(version)
    return f"""pkgbase = the-dam-browser-bin
\tpkgdesc = {SUMMARY} (prebuilt binary)
\tpkgver = {pkgver}
\tpkgrel = 1
\turl = {REPO_URL}
\tarch = x86_64
\tlicense = MIT
\tdepends = glibc
\tdepends = gcc-libs
\toptdepends = wayland: native Wayland windowing support
\toptdepends = libx11: X11 windowing support
\toptdepends = libglvnd: OpenGL/EGL GPU compositing and WebGL
\toptdepends = libpulse: audio playback via PulseAudio or PipeWire
\toptdepends = ffmpeg: system H.264 and AAC video/audio decoding
\tprovides = the-dam-browser
\tprovides = slopbrowse
\tconflicts = the-dam-browser
\tconflicts = the-dam-browser-git
\toptions = !strip
\toptions = !debug
\tsource = the-dam-browser-bin-{tag}.tar.gz::{REPO_URL}/releases/download/{tag}/the-dam-browser-{tag}-linux-x86_64.tar.gz
\tsha256sums = {linux_sha256}

pkgname = the-dam-browser-bin
"""


def render_aur_src_pkgbuild(tag: str, version: str, source_sha256: str) -> str:
    pkgver = arch_pkgver(version)
    return f"""# Maintainer: eastonhill <https://github.com/eastonhill/the-dam-browser>
pkgname=the-dam-browser
_tag={tag}
pkgver={pkgver}
pkgrel=1
pkgdesc="{SUMMARY}"
arch=('x86_64')
url="{REPO_URL}"
license=('MIT')
depends=('glibc' 'gcc-libs')
makedepends=('cargo')
optdepends=(
  'wayland: native Wayland windowing support'
  'libx11: X11 windowing support'
  'libglvnd: OpenGL/EGL GPU compositing and WebGL'
  'libpulse: audio playback via PulseAudio or PipeWire'
  'ffmpeg: system H.264 and AAC video/audio decoding'
)
provides=('slopbrowse')
conflicts=('the-dam-browser-bin' 'the-dam-browser-git')
options=('!lto')
source=("${{pkgname}}-${{_tag}}.tar.gz::${{url}}/archive/refs/tags/${{_tag}}.tar.gz")
sha256sums=('{source_sha256}')

prepare() {{
  cd "the-dam-browser-${{_tag#v}}"
  export RUSTUP_TOOLCHAIN=stable
  cargo fetch --locked --target "$(rustc -vV | sed -n 's/host: //p')"
}}

build() {{
  cd "the-dam-browser-${{_tag#v}}"
  export RUSTUP_TOOLCHAIN=stable
  export CARGO_TARGET_DIR=target
  export CARGO_PROFILE_RELEASE_DEBUG=0
  export CARGO_PROFILE_RELEASE_STRIP=symbols
  export SLOP_RELEASE_TAG="${{_tag}}"
  export SLOP_RELEASE_VERSION="${{_tag#v}}"
  cargo build --frozen --release -p slopbrowse --bin slopbrowse
}}

package() {{
  cd "the-dam-browser-${{_tag#v}}"

  install -Dm755 target/release/slopbrowse "${{pkgdir}}/usr/bin/slopbrowse"
  ln -sf slopbrowse "${{pkgdir}}/usr/bin/the-dam-browser"

  install -Dm644 icon.svg "${{pkgdir}}/usr/share/icons/hicolor/scalable/apps/{APP_ID}.svg"
  ln -sf "{APP_ID}.svg" "${{pkgdir}}/usr/share/icons/hicolor/scalable/apps/slopbrowse.svg"

  if [[ -f "packaging/linux/{APP_ID}.desktop" ]]; then
    install -Dm644 "packaging/linux/{APP_ID}.desktop" "${{pkgdir}}/usr/share/applications/{APP_ID}.desktop"
  else
    install -dm755 "${{pkgdir}}/usr/share/applications"
    cat > "${{pkgdir}}/usr/share/applications/{APP_ID}.desktop" <<'EOF'
[Desktop Entry]
Version=1.5
Type=Application
Name=The Dam Browser
GenericName=Web Browser
Comment={SUMMARY}
Keywords=web;browser;internet;slopbrowse;tdb;
Exec=slopbrowse %u
Icon={APP_ID}
Terminal=false
Categories=Network;WebBrowser;
MimeType=text/html;text/xml;application/xhtml+xml;x-scheme-handler/http;x-scheme-handler/https;
StartupNotify=true
StartupWMClass=slopbrowse
EOF
  fi

  if [[ -f "packaging/linux/{APP_ID}.metainfo.xml" ]]; then
    install -Dm644 "packaging/linux/{APP_ID}.metainfo.xml" "${{pkgdir}}/usr/share/metainfo/{APP_ID}.metainfo.xml"
  fi

  install -Dm644 LICENSE "${{pkgdir}}/usr/share/licenses/${{pkgname}}/LICENSE"
  install -Dm644 THIRD_PARTY_NOTICES.md "${{pkgdir}}/usr/share/licenses/${{pkgname}}/THIRD_PARTY_NOTICES.md"
  install -Dm644 README.md "${{pkgdir}}/usr/share/doc/${{pkgname}}/README.md"
}}
"""


def render_aur_src_srcinfo(tag: str, version: str, source_sha256: str) -> str:
    pkgver = arch_pkgver(version)
    return f"""pkgbase = the-dam-browser
\tpkgdesc = {SUMMARY}
\tpkgver = {pkgver}
\tpkgrel = 1
\turl = {REPO_URL}
\tarch = x86_64
\tlicense = MIT
\tmakedepends = cargo
\tdepends = glibc
\tdepends = gcc-libs
\toptdepends = wayland: native Wayland windowing support
\toptdepends = libx11: X11 windowing support
\toptdepends = libglvnd: OpenGL/EGL GPU compositing and WebGL
\toptdepends = libpulse: audio playback via PulseAudio or PipeWire
\toptdepends = ffmpeg: system H.264 and AAC video/audio decoding
\tprovides = slopbrowse
\tconflicts = the-dam-browser-bin
\tconflicts = the-dam-browser-git
\toptions = !lto
\tsource = the-dam-browser-{tag}.tar.gz::{REPO_URL}/archive/refs/tags/{tag}.tar.gz
\tsha256sums = {source_sha256}

pkgname = the-dam-browser
"""


def render_flatpak_bin_manifest(tag: str, linux_sha256: str) -> str:
    return f"""# Prebuilt-binary Flatpak manifest for fast local builds & testing.
# For Flathub submission (source build), use `{APP_ID}.yml`.
id: {APP_ID}
runtime: org.freedesktop.Platform
runtime-version: '24.08'
sdk: org.freedesktop.Sdk
command: slopbrowse
finish-args:
  - --share=ipc
  - --share=network
  - --socket=wayland
  - --socket=fallback-x11
  - --socket=pulseaudio
  - --device=dri
  - --filesystem=xdg-download
  - --talk-name=org.freedesktop.Notifications
  - --talk-name=org.freedesktop.portal.Desktop
  - --own-name={APP_ID}.*

modules:
  - name: the-dam-browser
    buildsystem: simple
    build-commands:
      - install -Dm755 slopbrowse /app/bin/slopbrowse
      - ln -sf slopbrowse /app/bin/the-dam-browser
      - install -Dm644 icon.svg /app/share/icons/hicolor/scalable/apps/{APP_ID}.svg
      - sed 's/^StartupWMClass=slopbrowse$/StartupWMClass={APP_ID}/' {APP_ID}.desktop > /tmp/tdb.desktop
      - install -Dm644 /tmp/tdb.desktop /app/share/applications/{APP_ID}.desktop
      - install -Dm644 {APP_ID}.metainfo.xml /app/share/metainfo/{APP_ID}.metainfo.xml
      - install -Dm644 LICENSE /app/share/licenses/{APP_ID}/LICENSE
      - install -Dm644 THIRD_PARTY_NOTICES.md /app/share/licenses/{APP_ID}/THIRD_PARTY_NOTICES.md
    sources:
      - type: archive
        url: {REPO_URL}/releases/download/{tag}/the-dam-browser-{tag}-linux-x86_64.tar.gz
        sha256: {linux_sha256}
        only-arches:
          - x86_64
      - type: file
        path: ../linux/{APP_ID}.desktop
      - type: file
        path: ../linux/{APP_ID}.metainfo.xml
"""


def render_winget_version(version: str) -> str:
    return f"""# Created with packaging/render_manifests.py
# yaml-language-server: $schema=https://aka.ms/winget-manifest.version.{WINGET_SCHEMA_VERSION}.schema.json

PackageIdentifier: {WINGET_ID}
PackageVersion: {version}
DefaultLocale: en-US
ManifestType: version
ManifestVersion: {WINGET_SCHEMA_VERSION}
"""


def render_winget_installer(tag: str, version: str, release_date: str, windows_sha256: str) -> str:
    return f"""# Created with packaging/render_manifests.py
# yaml-language-server: $schema=https://aka.ms/winget-manifest.installer.{WINGET_SCHEMA_VERSION}.schema.json

PackageIdentifier: {WINGET_ID}
PackageVersion: {version}
InstallerType: zip
NestedInstallerType: portable
NestedInstallerFiles:
  - RelativeFilePath: the-dam-browser-{tag}-windows-x86_64\\slopbrowse.exe
    PortableCommandAlias: slopbrowse
ReleaseDate: {release_date}
Installers:
  - Architecture: x64
    InstallerUrl: {REPO_URL}/releases/download/{tag}/the-dam-browser-{tag}-windows-x86_64.zip
    InstallerSha256: {windows_sha256.upper()}
ManifestType: installer
ManifestVersion: {WINGET_SCHEMA_VERSION}
"""


def render_winget_locale(tag: str, version: str) -> str:
    return f"""# Created with packaging/render_manifests.py
# yaml-language-server: $schema=https://aka.ms/winget-manifest.defaultLocale.{WINGET_SCHEMA_VERSION}.schema.json

PackageIdentifier: {WINGET_ID}
PackageVersion: {version}
PackageLocale: en-US
Publisher: eastonhill
PublisherUrl: {REPO_URL}
PublisherSupportUrl: {REPO_URL}/issues
PackageName: The Dam Browser
PackageUrl: {REPO_URL}
License: MIT
LicenseUrl: {REPO_URL}/blob/main/LICENSE
Copyright: Copyright (c) eastonhill
ShortDescription: {SUMMARY}
Description: >-
  The Dam Browser (TDB) is an experimental, independent web browser powered by
  the SlopBrowse Rust engine with zero Chromium, WebKit, Gecko, Servo, or
  Ladybird code. Includes HTTP/1.1-HTTP/3 (QUIC), HTML5, CSS, layout, two-tier
  x86-64 JS JIT, WebAssembly, GPU compositing, built-in ad and tracker blocking,
  and per-site OS-sandboxed renderers.
Moniker: the-dam-browser
Tags:
  - browser
  - web-browser
  - rust
  - slopbrowse
  - open-source
ReleaseNotesUrl: {REPO_URL}/releases/tag/{tag}
ManifestType: defaultLocale
ManifestVersion: {WINGET_SCHEMA_VERSION}
"""


def render_scoop_manifest(tag: str, version: str, windows_portable_sha256: str) -> str:
    manifest = {
        "version": version,
        "description": SUMMARY,
        "homepage": REPO_URL,
        "license": "MIT",
        "architecture": {
            "64bit": {
                "url": f"{REPO_URL}/releases/download/{tag}/the-dam-browser-{tag}-windows-x86_64-portable.zip",
                "hash": windows_portable_sha256.lower(),
                "extract_dir": f"the-dam-browser-{tag}-windows-x86_64-portable",
            }
        },
        "bin": [
            ["slopbrowse.exe", "slopbrowse"],
            ["slopbrowse.exe", "the-dam-browser"],
        ],
        "shortcuts": [
            ["slopbrowse.exe", "The Dam Browser"],
        ],
        "persist": ["profile"],
        "checkver": {
            "github": REPO_URL,
            "regex": r"/releases/tag/v([\d.]+(?:-[\w.]+)?)",
        },
        "autoupdate": {
            "architecture": {
                "64bit": {
                    "url": f"{REPO_URL}/releases/download/v$version/the-dam-browser-v$version-windows-x86_64-portable.zip",
                    "extract_dir": "the-dam-browser-v$version-windows-x86_64-portable",
                    "hash": {
                        "url": "$url.sha256",
                    },
                }
            }
        },
    }
    return json.dumps(manifest, indent=4) + "\n"


def update_metainfo_release(metainfo_path: Path, tag: str, version: str, release_date: str) -> None:
    if not metainfo_path.is_file():
        return
    text = metainfo_path.read_text(encoding="utf-8")
    if f'version="{version}"' in text:
        return
    entry = (
        f'    <release version="{version}" date="{release_date}">\n'
        f'      <url type="details">{REPO_URL}/releases/tag/{tag}</url>\n'
        f"    </release>\n"
    )
    updated, count = re.subn(r"(<releases>\n)", r"\1" + entry, text, count=1)
    if count == 1:
        metainfo_path.write_text(updated, encoding="utf-8")


def write_text(path: Path, content: str) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(content, encoding="utf-8", newline="\n")


def cmd_render(args: argparse.Namespace) -> int:
    tag, version = normalize_tag(args.tag)
    if not DATE_RE.match(args.date):
        raise ValueError(f"--date must be YYYY-MM-DD (got {args.date!r})")
    linux_sha = require_sha256(args.linux_sha256, "--linux-sha256")
    win_sha = require_sha256(args.windows_sha256, "--windows-sha256")
    win_port_sha = require_sha256(args.windows_portable_sha256, "--windows-portable-sha256")
    src_sha = require_sha256(args.source_sha256, "--source-sha256", allow_skip=True)

    script_pkg_dir = Path(__file__).resolve().parent
    out_dir = Path(args.out_dir).resolve() if args.out_dir else script_pkg_dir

    # Copy canonical static Linux metadata & Flathub source manifest when rendering
    # into a separate staging directory (e.g., release workflow artifacts).
    if out_dir != script_pkg_dir:
        for rel in (
            f"linux/{APP_ID}.desktop",
            f"linux/{APP_ID}.metainfo.xml",
            f"flatpak/{APP_ID}.yml",
            "README.md",
        ):
            src = script_pkg_dir / rel
            if src.is_file():
                dst = out_dir / rel
                dst.parent.mkdir(parents=True, exist_ok=True)
                shutil.copy2(src, dst)

    update_metainfo_release(out_dir / "linux" / f"{APP_ID}.metainfo.xml", tag, version, args.date)

    write_text(out_dir / "aur/the-dam-browser-bin/PKGBUILD", render_aur_bin_pkgbuild(tag, version, linux_sha))
    write_text(out_dir / "aur/the-dam-browser-bin/.SRCINFO", render_aur_bin_srcinfo(tag, version, linux_sha))
    write_text(out_dir / "aur/the-dam-browser/PKGBUILD", render_aur_src_pkgbuild(tag, version, src_sha))
    write_text(out_dir / "aur/the-dam-browser/.SRCINFO", render_aur_src_srcinfo(tag, version, src_sha))
    write_text(out_dir / f"flatpak/{APP_ID}.bin.yml", render_flatpak_bin_manifest(tag, linux_sha))

    winget_parent = out_dir / "winget/manifests/e/EastonHill/TheDamBrowser"
    if args.clean_old_winget and winget_parent.is_dir():
        for child in winget_parent.iterdir():
            if child.is_dir() and child.name != version:
                shutil.rmtree(child)
    winget_dir = winget_parent / version
    write_text(winget_dir / f"{WINGET_ID}.yaml", render_winget_version(version))
    write_text(winget_dir / f"{WINGET_ID}.installer.yaml", render_winget_installer(tag, version, args.date, win_sha))
    write_text(winget_dir / f"{WINGET_ID}.locale.en-US.yaml", render_winget_locale(tag, version))

    write_text(out_dir / "scoop/bucket/the-dam-browser.json", render_scoop_manifest(tag, version, win_port_sha))
    print(f"Rendered packaging manifests for {tag} ({version}) into {out_dir}")
    return 0


def parse_yaml_if_available(path: Path) -> object | None:
    try:
        import yaml  # type: ignore
    except ImportError:
        return None
    return yaml.safe_load(path.read_text(encoding="utf-8"))


def parse_simple_pkgbuild(path: Path) -> dict[str, str]:
    fields: dict[str, str] = {}
    for line in path.read_text(encoding="utf-8").splitlines():
        m = re.match(r"^([A-Za-z_][A-Za-z0-9_]*)=(.+)$", line)
        if m:
            fields[m.group(1)] = m.group(2).strip().strip("'\"")
    return fields


def cmd_validate(args: argparse.Namespace) -> int:
    root = Path(args.root).resolve() if args.root else Path(__file__).resolve().parent
    errors: list[str] = []
    versions: dict[str, str] = {}

    # 1. Desktop Entry
    desktop = root / "linux" / f"{APP_ID}.desktop"
    if not desktop.is_file():
        errors.append(f"missing {desktop}")
    else:
        txt = desktop.read_text(encoding="utf-8")
        for key in ("[Desktop Entry]", "Type=Application", "Name=The Dam Browser", "Exec=slopbrowse %u", f"Icon={APP_ID}"):
            if key not in txt:
                errors.append(f"{desktop}: missing {key!r}")
        if shutil.which("desktop-file-validate"):
            r = subprocess.run(["desktop-file-validate", str(desktop)], capture_output=True, text=True)
            if r.returncode != 0:
                errors.append(f"desktop-file-validate failed: {r.stdout}{r.stderr}")

    # 2. AppStream MetaInfo
    metainfo = root / "linux" / f"{APP_ID}.metainfo.xml"
    if not metainfo.is_file():
        errors.append(f"missing {metainfo}")
    else:
        try:
            tree = ET.parse(metainfo)
            comp = tree.getroot()
            if comp.findtext("id") != APP_ID:
                errors.append(f"{metainfo}: unexpected <id>")
            if comp.findtext("launchable") != f"{APP_ID}.desktop":
                errors.append(f"{metainfo}: unexpected <launchable>")
            rel = comp.find("./releases/release")
            if rel is None or not rel.get("version") or not DATE_RE.match(rel.get("date", "")):
                errors.append(f"{metainfo}: missing valid <releases><release>")
            else:
                versions["metainfo"] = rel.attrib["version"]
        except ET.ParseError as e:
            errors.append(f"{metainfo}: XML parse error: {e}")
        if shutil.which("appstreamcli"):
            r = subprocess.run(["appstreamcli", "validate", "--no-net", str(metainfo)], capture_output=True, text=True)
            if r.returncode != 0:
                errors.append(f"appstreamcli validate failed: {r.stdout}{r.stderr}")

    # 3. AUR PKGBUILDs & .SRCINFO
    for pkg, allow_skip in (("the-dam-browser-bin", False), ("the-dam-browser", True)):
        pkgbuild = root / "aur" / pkg / "PKGBUILD"
        srcinfo = root / "aur" / pkg / ".SRCINFO"
        if not pkgbuild.is_file() or not srcinfo.is_file():
            errors.append(f"missing PKGBUILD or .SRCINFO in aur/{pkg}")
            continue
        r = subprocess.run(["bash", "-n", str(pkgbuild)], capture_output=True, text=True)
        if r.returncode != 0:
            errors.append(f"bash -n {pkgbuild} failed: {r.stderr}")
        fields = parse_simple_pkgbuild(pkgbuild)
        if fields.get("pkgname") != pkg:
            errors.append(f"{pkgbuild}: pkgname mismatch ({fields.get('pkgname')!r})")
        pkgver = fields.get("pkgver", "")
        if not pkgver or "-" in pkgver:
            errors.append(f"{pkgbuild}: invalid Arch pkgver {pkgver!r}")
        tag = fields.get("_tag", "")
        if not tag.startswith("v"):
            errors.append(f"{pkgbuild}: invalid _tag {tag!r}")
        else:
            versions[f"aur/{pkg}"] = tag[1:]
        m_sum = re.search(r"sha256sums=\('([^']+)'\)", pkgbuild.read_text(encoding="utf-8"))
        if not m_sum:
            errors.append(f"{pkgbuild}: missing sha256sums")
        else:
            csum = m_sum.group(1)
            if not (HEX64_RE.match(csum) or (allow_skip and csum == "SKIP")):
                errors.append(f"{pkgbuild}: invalid sha256sum {csum!r}")
            s_txt = srcinfo.read_text(encoding="utf-8")
            for expected in (f"pkgbase = {pkg}", f"pkgname = {pkg}", f"\tpkgver = {pkgver}", f"\tsha256sums = {csum}"):
                if expected not in s_txt:
                    errors.append(f"{srcinfo}: out of sync with PKGBUILD (missing {expected!r})")

    # 4. Flatpak manifests
    for fname, require_sha in ((f"{APP_ID}.yml", False), (f"{APP_ID}.bin.yml", True)):
        fp = root / "flatpak" / fname
        if not fp.is_file():
            errors.append(f"missing {fp}")
            continue
        txt = fp.read_text(encoding="utf-8")
        data = parse_yaml_if_available(fp)
        if isinstance(data, dict):
            if data.get("id") != APP_ID or data.get("command") != "slopbrowse":
                errors.append(f"{fp}: unexpected id/command")
            if not data.get("finish-args") or not data.get("modules"):
                errors.append(f"{fp}: missing finish-args or modules")
        else:
            for k in (f"id: {APP_ID}", "command: slopbrowse", "finish-args:", "modules:"):
                if k not in txt:
                    errors.append(f"{fp}: missing {k!r}")
        if require_sha:
            m_url = re.search(r"releases/download/(v[^/]+)/the-dam-browser-\1-linux-x86_64\.tar\.gz", txt)
            m_sha = re.search(r"sha256:\s*([0-9a-fA-F]{64})\b", txt)
            if not m_url or not m_sha:
                errors.append(f"{fp}: missing release archive url or 64-hex sha256")
            else:
                versions["flatpak-bin"] = m_url.group(1)[1:]

    # 5. Winget manifests
    winget_parent = root / "winget/manifests/e/EastonHill/TheDamBrowser"
    ver_dirs = sorted(p for p in winget_parent.iterdir() if p.is_dir()) if winget_parent.is_dir() else []
    if not ver_dirs:
        errors.append(f"no Winget version directory under {winget_parent}")
    else:
        wdir = ver_dirs[-1]
        wver = wdir.name
        versions["winget"] = wver
        for suffix, mtype in ((".yaml", "version"), (".installer.yaml", "installer"), (".locale.en-US.yaml", "defaultLocale")):
            wf = wdir / f"{WINGET_ID}{suffix}"
            if not wf.is_file():
                errors.append(f"missing Winget manifest {wf}")
                continue
            wdata = parse_yaml_if_available(wf)
            if isinstance(wdata, dict):
                if wdata.get("PackageIdentifier") != WINGET_ID:
                    errors.append(f"{wf}: PackageIdentifier mismatch")
                if str(wdata.get("PackageVersion")) != wver:
                    errors.append(f"{wf}: PackageVersion mismatch")
                if wdata.get("ManifestType") != mtype:
                    errors.append(f"{wf}: ManifestType mismatch")
                if str(wdata.get("ManifestVersion")) != WINGET_SCHEMA_VERSION:
                    errors.append(f"{wf}: ManifestVersion mismatch")
                if mtype == "installer":
                    if wdata.get("InstallerType") != "zip" or wdata.get("NestedInstallerType") != "portable":
                        errors.append(f"{wf}: expected zip/portable installer")
                    insts = wdata.get("Installers") or []
                    if not insts or not re.match(r"^[0-9A-F]{64}$", str(insts[0].get("InstallerSha256", ""))):
                        errors.append(f"{wf}: InstallerSha256 must be uppercase 64-hex")
                    nested = wdata.get("NestedInstallerFiles") or []
                    expected_rel = f"the-dam-browser-v{wver}-windows-x86_64\\slopbrowse.exe"
                    if not nested or nested[0].get("RelativeFilePath") != expected_rel:
                        errors.append(f"{wf}: RelativeFilePath mismatch (expected {expected_rel!r})")
            else:
                txt = wf.read_text(encoding="utf-8")
                if f"PackageIdentifier: {WINGET_ID}" not in txt or f"PackageVersion: {wver}" not in txt:
                    errors.append(f"{wf}: missing PackageIdentifier/PackageVersion")

    # 6. Scoop manifest
    scoop = root / "scoop/bucket/the-dam-browser.json"
    if not scoop.is_file():
        errors.append(f"missing {scoop}")
    else:
        try:
            sdata = json.loads(scoop.read_text(encoding="utf-8"))
            sver = sdata.get("version")
            if not isinstance(sver, str) or not sver:
                errors.append(f"{scoop}: missing version")
            else:
                versions["scoop"] = sver
            arch64 = (sdata.get("architecture") or {}).get("64bit") or {}
            if not HEX64_RE.match(str(arch64.get("hash", ""))):
                errors.append(f"{scoop}: invalid 64bit hash")
            if arch64.get("extract_dir") != f"the-dam-browser-v{sver}-windows-x86_64-portable":
                errors.append(f"{scoop}: extract_dir mismatch")
            if sdata.get("persist") != ["profile"]:
                errors.append(f"{scoop}: expected persist=['profile']")
            if not sdata.get("bin") or not sdata.get("shortcuts") or not sdata.get("autoupdate"):
                errors.append(f"{scoop}: missing bin/shortcuts/autoupdate")
        except json.JSONDecodeError as e:
            errors.append(f"{scoop}: JSON parse error: {e}")

    # 7. Cross-target version consistency
    unique_versions = set(versions.values())
    if len(unique_versions) > 1:
        errors.append(f"version mismatch across manifests: {versions}")

    if errors:
        for err in errors:
            print(f"ERROR: {err}", file=sys.stderr)
        return 1

    ver_str = next(iter(unique_versions)) if unique_versions else "unknown"
    print(f"OK: all packaging manifests valid and aligned at version {ver_str} ({len(versions)} targets checked)")
    return 0


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="cmd", required=True)

    p_render = sub.add_parser("render", help="Render packaging manifests for a release")
    p_render.add_argument("--tag", required=True, help="Release tag, e.g. v0.1.3-preview")
    p_render.add_argument("--date", required=True, help="Release date YYYY-MM-DD")
    p_render.add_argument("--linux-sha256", required=True)
    p_render.add_argument("--windows-sha256", required=True)
    p_render.add_argument("--windows-portable-sha256", required=True)
    p_render.add_argument("--source-sha256", default="SKIP")
    p_render.add_argument("--out-dir", default=None, help="Output directory (default: packaging/)")
    p_render.add_argument("--clean-old-winget", action="store_true")
    p_render.set_defaults(func=cmd_render)

    p_val = sub.add_parser("validate", help="Validate all packaging manifests")
    p_val.add_argument("--root", default=None, help="Packaging root directory (default: packaging/)")
    p_val.set_defaults(func=cmd_validate)

    args = parser.parse_args()
    return args.func(args)


if __name__ == "__main__":
    raise SystemExit(main())
