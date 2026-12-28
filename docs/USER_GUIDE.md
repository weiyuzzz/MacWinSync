# User guide

## Installation

Get the current macOS universal DMG or Windows x64 NSIS installer from [GitHub Releases](https://github.com/weiyuzzz/MacWinSync/releases/latest).

- macOS: macOS 11 or later; Apple Silicon and Intel. Drag the app into Applications. The first switch from an older build to the fixed MacWinSync signing certificate may require renewed consent. Subsequent updates use the same certificate. The app lacks Apple Developer ID signing and notarization. Verify the SHA-256 checksum against the published `SHA256SUMS.txt` and review the [release notes](RELEASE.md) before opening. If macOS blocks the launch, review the alert and use the system's Privacy & Security approval for this specific app if available and only if you trust the download. Grant local-network access when prompted.
- Windows: run the x64 installer. The per-machine installer requires administrator privileges and creates an inbound Windows Firewall rule for MacWinSync. Current installers are unsigned; verify the checksum before deciding whether to run.

## Pairing

1. Connect both computers to the same trusted network and open **Add device** on both.
2. On one computer, select **Show a pairing code**.
3. On the other, check the selected device, enter the six-digit code within 60 seconds and press Enter. Choose the device if several are nearby. Enter its IP manually if needed.
4. Check the certificate fingerprint on both screens. Use **Set up input** to configure mouse and keyboard access separately.

## Daily use

- Copy text or PNG images (up to 2 MiB) on one device, then paste on the other. Both peers must support image sync.
- Put files into the sync folder on either device. Changes and deletions are propagated. Conflicting edits are preserved as separate files; keep independent backups.
- Use the tray menu to pause/resume sync and the status window or tray to manage startup at login.
- Use clipboard history to restore recent local entries (up to 100). History is not shared as a database; restoring a value to the active clipboard can sync it while sync is enabled.

## Mouse and keyboard

On either computer, choose **Devices → Share input → Control other computer**. Select the other screen’s position and start control. Approve the request on the other computer if prompted. An established session can reconnect for up to 12 hours after a disconnect while both apps remain running. See [input sharing](INPUT-SHARING.md) for startup permissions, shortcuts and file handoff.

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
