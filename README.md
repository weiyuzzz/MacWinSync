<p align="center">
  <img src="apps/desktop/src/logo.png" width="96" alt="MacWinSync logo">
</p>

<h1 align="center">MacWinSync</h1>

<p align="center"><strong>Two computers. One workflow.</strong></p>
<p align="center">Copy text or a screenshot on Mac and paste it on Windows. Or go the other way.<br>Keep a shared folder in sync over your local network. No cloud, server setup or account.</p>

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

## Download (v0.6.0)

- **v0.6.0 (latest release):** [MacWinSync 0.6.0](https://github.com/weiyuzzz/MacWinSync/releases/tag/v0.6.0). Update both devices for the new desktop UI and automatic reconnection after sleep.

Download the [latest stable installer](https://github.com/weiyuzzz/MacWinSync/releases/latest) for your computer below.

| Platform | Installer |
| --- | --- |
| macOS 11+ (Apple Silicon & Intel) | Universal `.dmg` |
| Windows (x64) | `-setup.exe` |

The current installers are unsigned. Check the release's `SHA256SUMS.txt` before installing; see [installation and security notes](docs/USER_GUIDE.md#installation). No GitHub account is needed.

## Quick start

1. Install MacWinSync on both computers and connect them to the same local network.
2. On one computer, choose **Show a pairing code** in the setup guide or **Allow pairing for 60s** in the tray.
3. On the other computer, select the nearby device and enter its six-digit code. If discovery is unavailable, enter its IP address manually. On v0.6.0, start from **Devices → Add device**.
4. Verify the fingerprint. Copy a short line of text and paste it into an editor on the other computer.

The [v0.7.0 preview](https://github.com/weiyuzzz/MacWinSync/issues/56) adds guided setup, a sample copy and separate session controls for clipboard and folder sync. The stable download above is v0.6.0.

Default folders: `~/MacWinSync` on macOS and `~/Documents/MacWinSync` on Windows.

## Developer preview · v0.9.0

Press **Cmd/Ctrl+K** in the app to find a device or recent handoff. Map project directories in Settings and use **Cmd/Ctrl+Shift+P** to preview a copied path. [Build mws and send a Git diff to one device](docs/DEVELOPER_WORKFLOW.md).

## File handoff preview · v0.8.0

On the [development branch](https://github.com/weiyuzzz/MacWinSync/issues/57), open **Files** on both computers and select each other. Copy files in Finder or Explorer and choose **Send clipboard**. Turn on automatic sending only if you want native copies to transfer immediately. Watch the batch and individual files progress, then paste on the other computer.

[Setup and limits](docs/USER_GUIDE.md#file-handoff-in-v080-development-builds) · [Progress preview](docs/ui/visual-tests/16-handoff-900.png)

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
