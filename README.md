<p align="center">
  <img src="apps/desktop/src/logo.png" width="96" alt="MacWinSync logo">
</p>

<h1 align="center">MacWinSync</h1>

<p align="center"><strong>Your Mac and Windows, in sync.</strong></p>
<p align="center">Clipboard and folder sync across macOS and Windows. No cloud, no dedicated server, no account.</p>

<p align="center">
  <a href="https://github.com/weiyuzzz/MacWinSync/releases/latest"><img src="https://img.shields.io/github/v/release/weiyuzzz/MacWinSync?style=flat-square" alt="Release"></a>
  <a href="https://github.com/weiyuzzz/MacWinSync/actions/workflows/ci.yml"><img src="https://img.shields.io/github/actions/workflow/status/weiyuzzz/MacWinSync/ci.yml?branch=main&amp;style=flat-square&amp;label=CI" alt="CI"></a>
  <a href="LICENSE"><img src="https://img.shields.io/github/license/weiyuzzz/MacWinSync?style=flat-square" alt="License"></a>
  <img src="https://img.shields.io/badge/macOS-11%2B-333333?style=flat-square&amp;logo=apple&amp;logoColor=white" alt="macOS 11+">
  <img src="https://img.shields.io/badge/Windows-x64-0078D4?style=flat-square" alt="Windows x64">
</p>

<p align="center">
  <strong>English</strong> · <a href="README.zh-CN.md">简体中文</a>
</p>
<p align="center">
  <a href="https://github.com/weiyuzzz/MacWinSync/releases/latest"><strong>Download</strong></a> ·
  <a href="docs/USER_GUIDE.md">User guide</a> ·
  <a href="CHANGELOG.md">Changelog</a> ·
  <a href="https://github.com/weiyuzzz/MacWinSync/issues">Feedback</a>
</p>

<p align="center">
  <img src="docs/assets/overview.webp" width="820" alt="MacWinSync overview with a connected Mac">
</p>
<p align="center"><sub>MacWinSync running on Windows, connected to a Mac (Chinese UI; private details redacted).</sub></p>

## Download (v1.0.1)

- **v1.0.1 (latest release):** Install [v1.0.1](https://github.com/weiyuzzz/MacWinSync/releases/tag/v1.0.1) manually on each computer running 1.0.0 or earlier. For subsequent stable versions, choose **Settings → Check for updates**. Startup checks are optional. Downloads and restarts require confirmation.
- **v1.0.0:** Bidirectional input, automatic reconnection, screen placement and file handoff. [Setup and verification guide](docs/INPUT-SHARING.md). Physical two-device and long-duration validation are pending.

Download the [latest stable installer](https://github.com/weiyuzzz/MacWinSync/releases/latest) for your computer below.

| Platform | Installer |
| --- | --- |
| macOS 11+ (Apple Silicon & Intel) | Universal `.dmg` |
| Windows (x64) | `-setup.exe` |

In-app updates verify a dedicated update signature. New Mac builds use a fixed self-signed certificate for permission continuity. Neither installer has a verified publisher identity. Check the release's `SHA256SUMS.txt` before manual installation. See [installation and security notes](docs/USER_GUIDE.md#installation). No GitHub account is needed.

## Quick start

1. Install MacWinSync on both computers and connect them to the same local network.
2. On one computer, select **Add device → Show a pairing code** or choose **Allow pairing for 60s** in the tray.
3. On the other, select **Add device**, verify the nearby device, and enter the six-digit code. If discovery fails, enter the IP manually. Check that the fingerprints match.
4. Copy on one computer and paste on the other, or place a file in the sync folder.

Default folders: `~/MacWinSync` on macOS and `~/Documents/MacWinSync` on Windows.

## Input sharing

Pair both devices. Enable Accessibility on macOS and Input Monitoring if requested. In Devices, choose the remote computer and its position. Confirm the first request on the receiving computer. Move to the edge to switch, or press F12 during control to stop.

In Layout and permissions, choose one trusted controller on the receiver and connect at launch on the sender. Enable Start at login on both computers. File sharing is a separate opt-in. Drop files onto the window or the edge target. Confirm the outgoing selection and look in Downloads/MacWinSync on the receiving device.

## Features

- **Clipboard sync** — copy text and images (PNG, up to 2 MiB) across paired devices.
- **Folder sync** — synchronize changes and deletions in both directions; conflicting edits are preserved.
- **Local clipboard history** — restore recent entries without sharing the history database.
- **Direct connections** — LAN discovery, remembered peer addresses and Tailscale support.
- **Private by design** — six-digit pairing, pinned device certificates and TLS 1.3.
- **Background operation** — tray controls, pause/resume and optional start at login.

Clipboard contents, including secrets, can be sent to paired devices while sync is enabled. Pause sync when copying sensitive information. File deletions propagate; the sync folder is not a backup.

## Screenshots

| Devices | Folder sync |
| --- | --- |
| <img src="docs/assets/devices.webp" alt="Device management screen"> | <img src="docs/assets/file-sync.webp" alt="Folder synchronization screen"> |

See the [user guide](docs/USER_GUIDE.md#screenshots) for more screenshots.

## Documentation

| | |
| --- | --- |
| [User guide](docs/USER_GUIDE.md) | Install, pair and use |
| [Troubleshooting](docs/TROUBLESHOOTING.md) | Discovery, connections and logs |
| [Architecture](DESIGN.md) | Protocol and sync engine |
| [Development](docs/DEVELOPMENT.md) | Build and test from source |
| [Acceptance records](docs/ACCEPTANCE.md) | Real-device validation status |
| [Security policy](SECURITY.md) | Report vulnerabilities |
| [Contributing](CONTRIBUTING.md) | Help improve MacWinSync |

## License

[MIT](LICENSE). Inspired by [LocalSend](https://github.com/localsend/localsend) and [KDE Connect](https://kdeconnect.kde.org/). No code or UI is copied from either project.
