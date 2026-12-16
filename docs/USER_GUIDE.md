# User guide

## Installation

Get the current macOS universal DMG or Windows x64 NSIS installer from [GitHub Releases](https://github.com/weiyuzzz/MacWinSync/releases/latest).

- macOS: macOS 11 or later; Apple Silicon and Intel. Drag the app into Applications. Current releases are unsigned. Verify the SHA-256 checksum against the published `SHA256SUMS.txt` and review the [release notes](RELEASE.md) before opening. If macOS blocks the launch, review the alert and use the system's Privacy & Security approval for this specific app if available and only if you trust the download. Grant local-network access when prompted.
- Windows: run the x64 installer. The per-machine installer requires administrator privileges and creates an inbound Windows Firewall rule for MacWinSync. Current installers are unsigned; verify the checksum before deciding whether to run.

## Pairing

1. Open both apps on the same local network. On one computer choose **Show a pairing code**. The tray also offers **Allow pairing for 60s**.
2. On the other computer choose **Connect** next to the computer showing the code. If it is missing, use **Enter IP manually** with the address shown on the first computer.
3. Enter the six digits before the code expires and compare the displayed fingerprints.
4. After the first pairing, choose **Copy sample** on one computer and paste into a text editor on the other. Copying replaces your clipboard. Verify the text yourself. Repeat in reverse.

The guided flow is in the v0.7.0 development build. For v0.6.0 and additional devices use **Devices → Add device**.

Approve the pairing request on the receiving device if prompted. Pair only with a trusted peer on a trusted network.

## Daily use

- Copy text or PNG images (up to 2 MiB) on one device, then paste on the other. Both peers must support image sync.
- Put files into the sync folder on either device. Changes and deletions are propagated. Conflicting edits are preserved as separate files; keep independent backups.
- Use the tray menu to pause/resume sync and the status window or tray to manage startup at login.
- Use clipboard history to restore recent local entries (up to 100). History is not shared as a database; restoring a value to the active clipboard can sync it while sync is enabled.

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

## Session controls in v0.7.0

In **Settings → Sync**, switch clipboard and file sync separately. The tray pause overrides both until resumed. These choices reset on app restart. Clipboard pause stops automatic capture and incoming changes. Copies already queued before pause can still arrive after resume. Wait for resume before copying again. Folder changes including deletions reconcile after resume.

If a PNG exceeds 2 MiB, the app shows a warning in the window. Use the sync folder for the original. Text included with the same copy can still sync.
