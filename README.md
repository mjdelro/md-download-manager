<p align="center">
  <img src="assets/logo.png" alt="MD Download Manager" width="128" />
</p>

<h1 align="center">MD Download Manager</h1>

<p align="center">
  <strong>v0.4.4</strong> — A fast, lightweight native desktop download manager written in Rust and Slint.
</p>

<p align="center">
  <a href="https://github.com/mjdelro/md-download-manager/releases/tag/v0.4.4">
    <img src="https://img.shields.io/badge/release-v0.4.4-6bb38a?style=for-the-badge" alt="Release v0.4.4" />
  </a>
  <a href="https://github.com/mjdelro/md-download-manager/actions/workflows/release.yml">
    <img src="https://img.shields.io/github/actions/workflow/status/mjdelro/md-download-manager/release.yml?style=for-the-badge&label=build" alt="Build Status" />
  </a>
  <a href="https://github.com/mjdelro/md-download-manager/releases">
    <img src="https://img.shields.io/github/downloads/mjdelro/md-download-manager/total?style=for-the-badge&color=34c38f" alt="Total Downloads" />
  </a>
  <a href="https://github.com/mjdelro/md-download-manager/stargazers">
    <img src="https://img.shields.io/github/stars/mjdelro/md-download-manager?style=for-the-badge&color=e5a93c" alt="GitHub Stars" />
  </a>
  <a href="LICENSE">
    <img src="https://img.shields.io/badge/license-MIT-8b93a6?style=for-the-badge" alt="MIT License" />
  </a>
</p>

<p align="center">
  <img src="https://img.shields.io/badge/Linux-AppImage-145a2b?style=flat-square&logo=linux&logoColor=white" alt="Linux AppImage" />
  <img src="https://img.shields.io/badge/Windows-MSI-0078d4?style=flat-square&logo=windows&logoColor=white" alt="Windows MSI" />
  <img src="https://img.shields.io/badge/macOS-DMG%20(arm64)-333333?style=flat-square&logo=apple&logoColor=white" alt="macOS DMG" />
  <img src="https://img.shields.io/badge/Firefox-Signed%20XPI-ff7139?style=flat-square&logo=firefox&logoColor=white" alt="Firefox Extension" />
  <img src="https://img.shields.io/badge/Chrome-MV3%20Extension-4285f4?style=flat-square&logo=googlechrome&logoColor=white" alt="Chrome Extension" />
  <img src="https://img.shields.io/badge/Rust-Slint-dea584?style=flat-square&logo=rust&logoColor=white" alt="Built with Rust and Slint" />
</p>

---

## Downloads

| Platform | Package | Link |
|---|---|---|
| **Linux (x86_64)** | AppImage | [MDDownloadManager-0.4.4-x86_64.AppImage](https://github.com/mjdelro/md-download-manager/releases/download/v0.4.4/MDDownloadManager-0.4.4-x86_64.AppImage) |
| **Windows (x64)** | MSI Installer | [MDDownloadManager-0.4.4-x64.msi](https://github.com/mjdelro/md-download-manager/releases/download/v0.4.4/MDDownloadManager-0.4.4-x64.msi) |
| **macOS (Apple Silicon)** | DMG | [MDDownloadManager-0.4.4-arm64.dmg](https://github.com/mjdelro/md-download-manager/releases/download/v0.4.4/MDDownloadManager-0.4.4-arm64.dmg) |
| **Firefox (Signed)** | Signed XPI | [md-download-manager-0.2.9-signed.xpi](https://github.com/mjdelro/md-download-manager/releases/latest/download/md-download-manager-0.2.9-signed.xpi) |

Browse all versions on the [Releases page](https://github.com/mjdelro/md-download-manager/releases).

> **Linux AppImage quick start:**
> ```bash
> chmod +x MDDownloadManager-0.4.4-x86_64.AppImage
> ./MDDownloadManager-0.4.4-x86_64.AppImage
> ```

### Code Signing & Verification

Windows installers are currently **unsigned** while the project builds public adoption (a prerequisite for free OSS code signing programs).

- **Windows SmartScreen / Defender:** On first launch, click **More info → Run anyway** if SmartScreen prompts for an unknown publisher. Each release is also eligible for free false-positive submission to Microsoft Security Intelligence.
- **Checksums:** Every release includes a `SHA256SUMS.txt` file generated in CI so you can verify downloaded installers match the GitHub Actions build output.
- **Maintainer:** [mjdelro](https://github.com/mjdelro)
- **Build System:** All release artifacts are built reproducibly from this repository via GitHub Actions ([`.github/workflows/release.yml`](.github/workflows/release.yml)).
- **Privacy Policy:** See [PRIVACY.md](PRIVACY.md).

---

## Features

- **Adaptive multi-connection HTTP/HTTPS engine (`md-core`)**
  - Probes servers with `HEAD` (falling back to `GET Range: bytes=0-0`, then plain `GET` with zero-copy response handoff), captures `ETag`/`Last-Modified`, and enforces `If-Range` integrity checks.
  - **Marginal-gain ramp-up** and **dynamic work-stealing** bisect the slowest/largest active segment to eliminate tail stalls.
  - **Dedicated async disk writer** (`md-disk-writer`) performs positional single-file writes with 256 KiB–1 MiB write coalescing off Tokio worker threads (no post-download merge step).
  - **Stall detector & timeouts:** 15s connect timeout, 20s per-chunk read timeout, jittered retries, and automatic work-stealing below 15% of median active speed.
  - **Per-host `429`/`503`/`403` backoff** persisted in SQLite (15m TTL) with a **Host Settings** modal to inspect/reset caps and configure per-host `max_connections_per_file`.
  - **Auto-retry failed downloads** (`Never`, `30s`, `1min`, `5min`, `30mins`, `1hr`) evaluated by the scheduler while respecting queue concurrency limits.
  - **HTTP/2 adaptive windowing** (2 MB initial stream window, 8 MB connection window).
- **Pipelined multi-format verification**
  - Double-buffered reader thread overlaps file I/O with streaming checksum hashing (`SHA-256` with `sha2-asm`, plus optional `BLAKE3`, `SHA-1`, `MD5`, and table-driven `CRC32`).
  - Automatic size & segment contiguity check on completion, with one-click **Copy Hash**.
- **Resumable HLS (`.m3u8`) & DASH (`.mpd`) downloading**
  - Resolves master/MPD manifests (highest bandwidth), supports HLS `#EXT-X-BYTERANGE` playlists, and downloads up to 12 non-DRM segments concurrently with an out-of-order reorder buffer.
  - Atomic, URL-guarded `.resume` sidecars enable lossless pause/resume; losslessly remuxes to `.mp4` with `ffmpeg` when available.
- **Auto-categorization & queue workflow**
  - Organizes files into `Compressed`, `Documents`, `Music`, `Programs`, `Video`, and `General` folders.
  - Search, column sorting (`Name`, `Type`, `Date Added`), **Clear Done** (keeps files on disk), **Batch** import (`file[01-10].zip`), **Refresh URL**, and **Redownload** with Overwrite/Rename protection.
- **Native GPU-accelerated UI (`md-gui`, Slint)**
  - Dark theme, live proportional segment map, hover-only row actions, double-click to open file, right-click context menu, persisted global speed limiter & save folder, clipboard URL auto-fill, OS notifications, and cross-platform system tray (`ksni` on Linux, `tray-icon` on Windows & macOS) with keep-in-tray on close and **Bring to front**.
- **Built-in Music player (`rodio` + `symphonia`)**
  - Pure-Rust audio playback for completed `Music` downloads with zero external player dependencies (MP3, FLAC, WAV, OGG/Vorbis, AAC/M4A, ALAC).
  - **Play All** button in the `Music` category, hover checkmark → play button on completed tracks, and a slide-up bottom media bar with Prev / Play-Pause / Stop / Next, track title & count, interactive seekbar, and volume wedge.
- **Shared Chrome & Firefox extension (`extension/` v0.2.9)**
  - Intercepts attachment links, direct media navigations, and downloadable clicks **before** the browser download manager sees them (`webRequestBlocking` in Firefox) with an in-page confirmation banner and duplicate prompt.
  - Floating **`↓ Download`** overlay button on `<video>` and `<audio>` elements.

---

## Keyboard Shortcuts

| Shortcut | Action |
|---|---|
| `Ctrl+N` | Open **Add URL** dialog (auto-fills clipboard URL if present) |
| `Space` | Pause / Resume selected download |
| `Delete` | Remove selected download from list (keeps file on disk) |
| `Esc` | Close active modal or context menu |

---

## Browser Extension Setup

The desktop app exposes a loopback API on `http://127.0.0.1:15151`.

### Firefox (140+)
Install permanently using the Mozilla-signed add-on from [Releases](https://github.com/mjdelro/md-download-manager/releases/latest/download/md-download-manager-0.2.9-signed.xpi) (open the downloaded `.xpi` in Firefox or drag it into `about:addons`).

For development, you can also open `about:debugging#/runtime/this-firefox` → **Load Temporary Add-on…** and select `extension/manifest.json`.

### Chrome / Edge / Brave
1. Open `chrome://extensions` and enable **Developer mode**.
2. Click **Load unpacked** and select the `extension/` folder.

---

## Build from Source

Requires Rust 1.92+ (edition 2024).

```bash
git clone https://github.com/mjdelro/md-download-manager.git
cd md-download-manager

# Run tests
cargo test --workspace

# Run desktop app
cargo run -p md-gui

# Build optimized release binary
cargo build --release -p md-gui
```

### Packaging

- **Linux AppImage:** `./packaging/linux/build-appimage.sh`
- **macOS DMG (on macOS):** `./packaging/macos/build-dmg.sh`
- **Windows MSI (on Windows with WiX v4):** `.\packaging\windows\build-msi.ps1 -Version 0.4.4`

Pushing a `v*` tag triggers [`.github/workflows/release.yml`](.github/workflows/release.yml), which builds and publishes the Linux AppImage, macOS DMG, Windows MSI, and browser extension `.xpi` to GitHub Releases.

---

## Project Layout

```text
crates/
  md-core/    Adaptive HTTP engine, HLS/DASH downloaders, SQLite store, verifier, loopback API
  md-gui/     Native Slint desktop app, tray icon, OS notifications, file manager integration
extension/    Shared Chrome & Firefox Manifest V3 extension
packaging/    Linux AppImage, macOS DMG, and Windows WiX v4 MSI scripts
assets/       Application logos and icons (PNG, SVG, ICO)
```

---

## License

Licensed under the [MIT License](LICENSE).
