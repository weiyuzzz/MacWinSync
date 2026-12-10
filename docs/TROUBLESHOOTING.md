# Troubleshooting

## Cannot discover or pair a device

- Confirm both machines are on the same trusted LAN, not an isolated guest Wi-Fi network.
- Allow local-network access on macOS and check VPN LAN access settings.
- Check firewalls: TCP 53318 (sync), TCP 53319 (pairing), UDP 5353 (mDNS). Do not expose these ports to the public Internet.
- If discovery fails, try the peer's known IP address. Paired devices remember last-known addresses.
- Open a fresh 60-second pairing window if the code has expired. Five incorrect guesses close the pairing window.

## Sync seems stuck

Check the status window, pause/resume state and peer reachability. If using Tailscale, verify the machines can reach each other over the tailnet. For file conflicts, preserve both versions until you decide which to keep.

## Logs

| OS | Log |
| --- | --- |
| macOS | `~/Library/Logs/MacWinSync/macwinsync.log` |
| Windows | `%LOCALAPPDATA%\MacWinSync\logs\macwinsync.log` |

Logs rotate at 1 MiB with two backups. Remove device identifiers, paths, clipboard content and other sensitive information before sharing any logs.

If the problem persists, [open an issue](https://github.com/weiyuzzz/MacWinSync/issues) with OS versions, app versions on both computers, steps to reproduce and sanitized logs. For security issues, follow [SECURITY.md](../SECURITY.md).
