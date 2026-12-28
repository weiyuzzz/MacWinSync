# User guide

## Installation

Get the current macOS universal DMG or Windows x64 NSIS installer from [GitHub Releases](https://github.com/weiyuzzz/MacWinSync/releases/latest).

- macOS: macOS 11 or later; Apple Silicon and Intel. Drag the app into Applications. The first switch from an older build to the fixed MacWinSync signing certificate may require renewed consent. Subsequent updates use the same certificate. The app lacks Apple Developer ID signing and notarization. Verify the SHA-256 checksum against the published `SHA256SUMS.txt` and review the [release notes](RELEASE.md) before opening. If macOS blocks the launch, review the alert and use the system's Privacy & Security approval for this specific app if available and only if you trust the download. Grant local-network access when prompted.
- Windows: run the x64 installer. The per-machine installer requires administrator privileges and creates an inbound Windows Firewall rule for MacWinSync. Current installers are unsigned; verify the checksum before deciding whether to run.

## Pairing



1. Install MacWinSync on both machines and connect both to the same Wi-Fi.
2. On machine B, tray menu → **Allow pairing for 60s** (this opens the
   status window and shows a fresh 6-digit code — the code changes every
   time you open the window).
3. On machine A, open the status window (tray → Show status), enter B's
   IP and B's 6-digit code, click **Pair**.
4. Done. Copy text on A, paste on B — and vice versa. No further clicks.

Approve the pairing request on the receiving device if prompted. Pair only with a trusted peer on a trusted network.

## Daily use

- Copy text or PNG images (up to 2 MiB) on one device, then paste on the other. Both peers must support image sync.
- Put files into the sync folder on either device. Changes and deletions are propagated. Conflicting edits are preserved as separate files; keep independent backups.
- Use the tray menu to pause/resume sync and the status window or tray to manage startup at login.
- Use clipboard history to restore recent local entries (up to 100). History is not shared as a database; restoring a value to the active clipboard can sync it while sync is enabled.

## Beta builds only

See [input sharing and extended clipboard](INPUT-SHARING.md) for the v0.7.0-beta.3 Windows-to-Mac controls, large PNG and synced-file clipboard workflow. The daily-use limits above describe v0.6.0.

## Local paths

| | macOS | Windows |
| --- | --- | --- |
| Sync folder | `~/MacWinSync` | `~/Documents/MacWinSync` |
| App data | `~/Library/Application Support/MacWinSync` | `%APPDATA%\MacWinSync` |

The macOS sync folder was moved out of the TCC-protected Documents directory in v0.4.1; the old default is migrated on startup.

## Privacy

Use Pause sync before copying passwords or other sensitive information. Direct connections are encrypted with TLS 1.3 and use pinned device identities after pairing. See [security policy](../SECURITY.md) and [architecture](../DESIGN.md).

For connection issues, see [Troubleshooting](TROUBLESHOOTING.md).

## Screenshots

Windows screenshots (Chinese UI; private details redacted).

### Settings

![Settings](assets/settings.webp)

### Clipboard history

This capture shows an empty local history with recording paused.

![Clipboard history](assets/clipboard.webp)
