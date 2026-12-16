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

## Download (v0.7.0-beta.3)

- **v0.7.0-beta.3 (pre-release):** [Test mouse and keyboard sharing](https://github.com/weiyuzzz/MacWinSync/releases/tag/v0.7.0-beta.3). Install the beta on both computers.

- **v0.6.0 (latest release):** [MacWinSync 0.6.0](https://github.com/weiyuzzz/MacWinSync/releases/tag/v0.6.0). Update both devices for the new desktop UI and automatic reconnection after sleep.

Download the [latest stable installer](https://github.com/weiyuzzz/MacWinSync/releases/latest) for your computer below.

| Platform | Installer |
| --- | --- |
| macOS 11+ (Apple Silicon & Intel) | Universal `.dmg` |
| Windows (x64) | `-setup.exe` |

The current installers are unsigned. Check the release's `SHA256SUMS.txt` before installing; see [installation and security notes](docs/USER_GUIDE.md#installation). No GitHub account is needed.

## Quick start

1. Install MacWinSync on both computers and connect them to the same local network.
2. On one computer, open the tray menu and choose **Allow pairing for 60s** to get a six-digit code.
3. On the other computer, open the status window, enter the first computer's IP and code, then select **Pair**. Approve pairing if prompted.
4. Copy on one computer and paste on the other, or place a file in the sync folder.

Default folders: `~/MacWinSync` on macOS and `~/Documents/MacWinSync` on Windows.

## Input sharing preview (v0.7.0-beta.3)

Both devices need a build containing these changes. The v0.6.0 installers do not include this preview.

- In **Devices → Mouse and keyboard**, allow one paired Windows PC on the Mac. Start control on Windows within 60 seconds and choose the Mac’s side. The Mac needs Accessibility permission for MacWinSync.
- Tap either Shift key within 400 ms to send Control + Space to the Mac. Enable this shortcut for the previous input source in macOS. Shift shortcuts still work. If Windows denies focus at the shared edge, click the temporary prompt to retry.
- Left Ctrl maps to Command by default. Right Ctrl stays Control. While controlling the Mac, the Windows pointer is hidden and confined. Crossing the shared edge or losing focus returns control to Windows and keeps the session open. Press F12 during control or stop sharing from Devices to end the session.
- Online peers can exchange PNGs up to 20 MiB and lists of up to 32 files already synced on both machines. Large images and file lists skip history and offline recovery. Files outside the sync folder remain local.

The preview supports a Windows mouse and keyboard controlling the primary Mac display. [Testing notes and limitations](docs/INPUT-SHARING.md).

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
