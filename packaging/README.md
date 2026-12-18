# Packaging & Distribution for The Dam Browser (TDB)

This directory contains ready-to-use manifests for Linux and Windows package managers, all kept in sync by `packaging/render_manifests.py` and attached to every GitHub Release as `the-dam-browser-<tag>-packaging-manifests.tar.gz`.

## Linux

### Arch Linux (AUR)

Two packages are provided under `packaging/aur/`:

* **`the-dam-browser-bin`** — installs the official prebuilt GitHub Release tarball (`slopbrowse`, `the-dam-browser` symlink, icon, `.desktop` launcher, AppStream metadata, and license files).
* **`the-dam-browser`** — builds from the tagged source tarball via `cargo build --frozen --release`.

Build and test locally on Arch Linux:

```sh
cd packaging/aur/the-dam-browser-bin
makepkg -si
```

### Flatpak / Flathub

Two manifests are provided under `packaging/flatpak/`:

* **`io.github.eastonhill.TheDamBrowser.yml`** — Flathub-ready offline source-build manifest (`org.freedesktop.Platform//24.08` + `org.freedesktop.Sdk.Extension.rust-stable`). Generate `cargo-sources.json` from `Cargo.lock` with `flatpak-cargo-generator.py`:
  ```sh
  python3 flatpak-cargo-generator.py Cargo.lock -o packaging/flatpak/cargo-sources.json
  flatpak-builder --user --install --force-clean build-dir packaging/flatpak/io.github.eastonhill.TheDamBrowser.yml
  flatpak run io.github.eastonhill.TheDamBrowser
  ```
* **`io.github.eastonhill.TheDamBrowser.bin.yml`** — fast local repackaging of the official release tarball without compiling Rust:
  ```sh
  flatpak-builder --user --install --force-clean build-dir packaging/flatpak/io.github.eastonhill.TheDamBrowser.bin.yml
  ```

Shared desktop integration files live in `packaging/linux/`:
* `io.github.eastonhill.TheDamBrowser.desktop` (validated with `desktop-file-validate`)
* `io.github.eastonhill.TheDamBrowser.metainfo.xml` (validated with `appstreamcli validate`)

When running inside Flatpak, `slopbrowse` automatically uses `$FLATPAK_ID` for its Wayland `app_id` / X11 `WM_CLASS`, stores profiles in `$XDG_DATA_HOME/slopbrowse`, and skips creating duplicate `~/.local/share/applications/slopbrowse.desktop` launchers.

## Windows

### Winget (`winget-pkgs`)

Multi-file Winget v1.9.0 manifests live under `packaging/winget/manifests/e/EastonHill/TheDamBrowser/<version>/`. They install the standard Windows x64 ZIP as a portable package with the `slopbrowse` command alias (keeping user profiles in `%LOCALAPPDATA%\SlopBrowse` across upgrades).

Validate locally on Windows:

```powershell
winget validate --manifest packaging\winget\manifests\e\EastonHill\TheDamBrowser\<version>
```

### Scoop

`packaging/scoop/bucket/the-dam-browser.json` installs the **portable** Windows x64 ZIP, creates `slopbrowse` / `the-dam-browser` shims and a Start Menu shortcut, persists the portable `./profile/` directory across upgrades, and supports `checkver` + `autoupdate`.

Install directly from GitHub:

```powershell
scoop install https://raw.githubusercontent.com/eastonhill/the-dam-browser/main/packaging/scoop/bucket/the-dam-browser.json
```

## Updating & Validating Manifests for a New Release

```sh
python3 packaging/render_manifests.py render \
  --tag v0.1.3-preview \
  --date 2026-12-18 \
  --linux-sha256 <linux-tar-gz-sha256> \
  --windows-sha256 <windows-zip-sha256> \
  --windows-portable-sha256 <windows-portable-zip-sha256> \
  --source-sha256 <github-tag-tarball-sha256> \
  --clean-old-winget

python3 packaging/render_manifests.py validate
```

The GitHub Actions `Release` workflow also runs `render_manifests.py` automatically on every tagged release and uploads the stamped `*-packaging-manifests.tar.gz` bundle alongside the Linux and Windows binaries.
