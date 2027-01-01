<div align="center">

<img src="public/app-icon.png" width="96" alt="TruongPhoto app icon">

# TruongPhoto

A private photo and video library for your own disks, with offline AI search, people, a map and access from your phone.

[![Download for macOS](https://img.shields.io/badge/Download_for_macOS-0A84FF?style=for-the-badge&logo=apple&logoColor=white)](https://github.com/iant4093/TruongPhoto/releases/latest/download/TruongPhoto-macOS.dmg)
[![Download for Windows](https://img.shields.io/badge/Download_for_Windows-0A84FF?style=for-the-badge&logo=windows&logoColor=white)](https://github.com/iant4093/TruongPhoto/releases/latest/download/TruongPhoto-Windows-Setup.exe)

[![CI](https://github.com/iant4093/TruongPhoto/actions/workflows/ci.yml/badge.svg)](https://github.com/iant4093/TruongPhoto/actions/workflows/ci.yml)
![Platforms](https://img.shields.io/badge/macOS_(Apple_Silicon)_%7C_Windows_x64-555555)

</div>

TruongPhoto indexes the folders you already have, leaves the files where they are, and serves the library to the desktop app and to phones on your Wi-Fi or Tailscale. Search, faces, text in photos and Ask AI run on your computer. They require no cloud account. Each family member sees only the folders they are given.

[Managing local AI and People](docs/ai-resources.md) covers the memory controls, game detection, reviewing duplicate groups, undoing merges, emptying Trash and backing up analysis data.

## Screenshots

<table>
  <tr>
    <td width="50%"><img src="docs/screenshots/timeline.webp" alt="Photos timeline"><p align="center"><sub><b>Timeline</b></sub></p></td>
    <td width="50%"><img src="docs/screenshots/lightbox.webp" alt="Photo viewer with EXIF and histogram"><p align="center"><sub><b>Photo Viewer</b></sub></p></td>
  </tr>
  <tr>
    <td width="50%"><img src="docs/screenshots/ask-ai.webp" alt="Ask AI results with filter chips"><p align="center"><sub><b>Ask AI</b></sub></p></td>
    <td width="50%"><img src="docs/screenshots/search.webp" alt="Search with camera and lens filters"><p align="center"><sub><b>Search</b></sub></p></td>
  </tr>
  <tr>
    <td width="50%"><img src="docs/screenshots/status-drawer.webp" alt="Library status and AI progress"><p align="center"><sub><b>Status</b></sub></p></td>
    <td width="50%"><img src="docs/screenshots/settings-ai.webp" alt="Local AI model settings"><p align="center"><sub><b>AI Models</b></sub></p></td>
  </tr>
</table>

## Features

- **Library:** watches your folders (`notify`), stacks RAW+JPEG, bursts and Live Photos, checks incoming files with BLAKE3 and finds lookalikes with dHash and optional AI comparisons, and draws the visible portion of the timeline as you scroll.
- **RAW and video:** embedded previews, ImageIO / WIC and `LibRaw` for camera RAW, JPEG XL, color management, and HLS video with hardware encoding (`ffmpeg`).
- **Offline AI:** search by what's in a photo (`SigLIP2`), people (`YuNet` + `AuraFace`), text in photos (`PP-OCRv6`), all through ONNX Runtime on CoreML or DirectML. Models download only when you turn them on.
- **Ask AI:** ask in your own words and refine the results, with a local `Gemma 4` / `Qwen` model through `llama.cpp`, or a built-in rule parser with no download.
- **Map and places:** offline map (`MapLibre`, Natural Earth, optional PMTiles) and offline place names (GeoNames).
- **Family and phones:** profiles with folder-level access, PIN sign-in (`Argon2id`), shared and smart albums, a phone web app over LAN or one-click Tailscale HTTPS with a QR code.
- **Background care:** menu bar / tray mini view, pauses AI on battery or high CPU, rolling database backups, signed in-place updates.

## Install

- **macOS** (Apple Silicon, macOS 14+): open the `.dmg` and drag TruongPhoto to Applications. The first time, open it from **System Settings › Privacy & Security › Open Anyway** (builds are ad-hoc signed, not notarized).
- **Windows** (x64, Windows 10 1809+ or 11): run the setup `.exe`. If SmartScreen appears, choose **More info › Run anyway**. ffmpeg is included.

## Tech

| Area | Stack |
|---|---|
| App | Tauri 2 (Rust), React 19, TypeScript, Vite, Zustand, `@tanstack/react-virtual` |
| Server | `axum` on `127.0.0.1:38420`, WebSocket progress, `mdns-sd`, also runs headless (`truongphoto-server`) |
| Data and search | SQLite (WAL, FTS5), `USearch` HNSW with exact SIMD scans for small folder sets, reciprocal rank fusion |
| AI | `ort` (ONNX Runtime, CoreML / DirectML), `llama-server` sidecar or `llama-cpp-2` |
| Delivery | GitHub Actions, `.dmg` and NSIS installers, signed updater (`latest.json`), `SHA256SUMS` |

## Build and test

Needs Node 22.12+, Rust 1.90+ and the [Tauri prerequisites](https://v2.tauri.app/start/prerequisites/). On Apple silicon, a fresh release build also needs the Xcode command line tools and `brew install autoconf automake libtool pkgconf` to build the bundled HDR filters.

```bash
npm install
npm run app:dev                  # desktop app with the server, hot reload
cargo run -p truongphoto-server  # headless server on http://127.0.0.1:38420
npm test                         # Vitest
cargo clippy --workspace --all-targets -- -D warnings && cargo test --workspace
```

See the [desktop release checklist](docs/desktop-release.md) for a local Windows candidate, upgrade and rollback checks, and AI memory tests.

CI runs the same checks and builds both installers on every push. Releases are published by running **CI** on `main` with **publish** on; installed apps update from that release.

TruongPhoto is licensed under the [MIT License](LICENSE). Optional AI models are Apache-2.0 or MIT, place names use GeoNames data (CC-BY-4.0), and `ffmpeg` and `LibRaw` are used unmodified under the LGPL (the Windows installer ships the [FFmpeg-Builds](https://github.com/BtbN/FFmpeg-Builds) LGPL shared build, license included). The macOS package builds FFmpeg with [zimg 3.0.6](https://github.com/sekrit-twc/zimg/releases/tag/release-3.0.6) for HDR previews and video. Its source pins, build options and licenses are included alongside FFmpeg.
