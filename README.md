# MacWinSync

Seamless clipboard sync + folder sync between macOS and Windows, over your
own Wi-Fi. No server, no cloud, no account.

- **v0.1:** LAN device discovery (mDNS), pairing with a
  6-digit code, encrypted clipboard **text** sync (copy on one machine,
  paste on the other — no manual send), tray app, background, lightweight.
  The sync folder is created on first run: `~/MacWinSync` on macOS,
  `~/Documents/MacWinSync` on Windows.
- **v0.2:** everything in v0.1, plus **bidirectional
  folder sync** for the sync folder (put a file in on one machine,
  it appears on the other; edits and deletes propagate too, even
  when the other machine was offline — deletes are tombstoned).
- **v0.3.0:** works with older versions
  instead of breaking the connection — clipboard-only with v0.1,
  full file sync with v0.2; heartbeat + an honest "connected"
  status (activity within the last 10 s, not a flickering socket
  count); a second instance now exits with a message instead of
  running a useless window; logs are written to a file (see below);
  macOS asks for local-network permission on first launch. Details
  in [DESIGN.md](DESIGN.md).
- **v0.3.1:** the single-instance guard no longer mistakes a
  briefly-held port for a second copy (ports 53318/53319 sit inside
  macOS's ephemeral range) — bind retries 10x at 300 ms before
  showing the already-running dialog.
- **v0.3.2:** macOS now actually broadcasts its
  mDNS service — the device name is sanitized to a single DNS label
  (`MacBook-Air.local` → `MacBook-Air`), so Windows can discover
  and pair with the Mac; pairing success and probe failures are
  logged, and the TLS error no longer spams the log before pairing.
- **v0.3.3:** the status window shows the real version (it used to
  hardcode "v0.2" in the header no matter what was installed).
- **v0.3.4:** clipboard finally reliable — read
  timeouts are detected by OS error code (Windows WSAETIMEDOUT no
  longer kills the connection every 500 ms), the sender no longer
  starves behind the reader (clipboard arrived up to 14 s late),
  clipboard writes retry past transient collisions, App Nap no
  longer throttles the macOS clipboard poll, devices can be removed
  from the UI, and Windows builds never open a console window.
- **v0.4.0:** clipboard images sync like text
  (screenshots, copied pictures — PNG, 2 MiB cap, only to peers
  that support it); **auto-start** at login (macOS LaunchAgent,
  Windows Run key, Linux autostart file — toggle in the status
  window or tray menu); discovery advertises the LAN address
  **and** the Tailscale address, dialling LAN first; and a local
  **clipboard history** (100 entries, click one to copy it back —
  history never leaves the machine).
- **v0.4.1:** macOS declares `_macwinsync._tcp` in
  `NSBonjourServices`, so macOS 14+ no longer silently drops mDNS
  and the Mac can be discovered and connected to; the default sync
  folder moved out of TCC-guarded `~/Documents` to `~/MacWinSync`
  on macOS. Releases are now built from the tag by CI.
- **v0.4.2:** paired peers' addresses are
  remembered, so a blocked mDNS can no longer strand a pairing —
  the app dials the last-known address instead of relying on
  discovery alone. Details in [CHANGELOG.md](CHANGELOG.md).
- **v0.5.0:** audit round 2 — sleep/wake and
  network-change recovery, heartbeat ACKs, TLS 1.3 only, simultaneous
  edits kept as `*.conflict-*` files, transfers resume across restarts,
  event-driven incremental scan, and a hardened release flow (pinned
  actions, SHA-256 digests, provenance attestations). Details in
  [CHANGELOG.md](CHANGELOG.md).

- **v0.6.0-beta.1 (latest release):** desktop UI preview with device connections,
  dedicated pairing, searchable clipboard history and grouped settings.

Inspired by LocalSend (LAN discovery + direct transfer, no server) and
KDE Connect (pairing + automatic clipboard sync). No code or UI is copied
from either project.

## Download (v0.6.0-beta.1)

The [desktop UI preview](https://github.com/weiyuzzz/MacWinSync/releases/tag/v0.6.0-beta.1)
has a universal macOS DMG and a Windows x64 NSIS installer.
The [v0.5.0 stable release](https://github.com/weiyuzzz/MacWinSync/releases/tag/v0.5.0)
is also available.

macOS first launch: the app is unsigned, so Gatekeeper blocks the first
open — right-click the app → **Open** → **Open**, once; afterwards it
launches normally. If that still fails, run in Terminal:
`xattr -dr com.apple.quarantine /Applications/MacWinSync.app`.

## How it works

```
Mac ──mDNS──► Windows          (discovery, _macwinsync._tcp.local)
Mac ──pair──► Windows          (TOFU-TLS :53319, 6-digit code encrypted
                                 inside the TLS channel, explicit accept
                                 inside a 60 s window opened from the
                                 tray menu or status window)
Mac ══TLS════ Windows          (sync channel :53318, TLS 1.3, mutual TLS)
```

Each device generates a self-signed certificate at first run. Its SHA-256
fingerprint is its identity. Pairing pins both fingerprints; afterwards
only pinned peers can open a TLS connection. See [DESIGN.md](DESIGN.md).

Clipboard sync loop prevention: content hash + origin device id +
timestamp, 150 ms debounce, last-write-wins on simultaneous copies,
pause/resume from the tray.

## Repository layout

```
Cargo.toml                  workspace
crates/macwinsync-core/     pure-Rust sync engine (no GUI deps)
  src/
    device.rs               identity: self-signed cert + fingerprint
    crypto.rs               pairing codes
    protocol.rs             length-prefixed JSON framing
    sync.rs                 loop prevention / debounce / last-write-wins
    clipboard.rs            Clipboard trait + MockClipboard
    discovery.rs            mDNS discovery
    transport.rs            TLS 1.3 (mutual, pinned) + pairing handshake
    store.rs                device id + paired devices (atomic JSON)
    syncfolder.rs           create ~/MacWinSync (macOS) / ~/Documents/MacWinSync (Windows)
  tests/sync_two_engines.rs end-to-end: two engines over loopback TLS
apps/desktop/               Tauri v2 tray app (macOS + Windows)
  src/                      desktop navigation, status, history and settings
  src-tauri/src/main.rs     tray menu, watcher, discovery, TLS server
.github/workflows/ci.yml    core tests (Linux) + macOS/Windows builds
```

## Build

Prerequisites: Rust stable (rustup), Node.js 18+ (Tauri CLI via npx or
`cargo install tauri-cli`).

```sh
# Core only (compiles and tests on Linux, macOS and Windows)
cargo test -p macwinsync-core

# Desktop app (macOS / Windows only — see below)
cd apps/desktop
cargo tauri build
```

### Installers

- macOS: `.dmg` from the CI release job (or `cargo tauri build` locally).
- Windows: `.exe` (NSIS) from the CI release job. The installer
  runs as admin (`perMachine`) and adds a Windows Firewall inbound rule
  for MacWinSync at install time, so the first connection does not
  trigger the firewall prompt; the rule is removed on uninstall.
- macOS: the CI builds a **universal** (arm64 + x86_64) `.dmg`. The dmg
  is **unsigned** (no Apple Developer identity in v0.1), so Gatekeeper
  blocks the first launch: right-click the app → Open → Open, once;
  afterwards it launches normally.

On first run the app asks for nothing: it creates its data dir
(macOS `~/Library/Application Support/MacWinSync`, Windows
`%APPDATA%\MacWinSync`) and the sync folder — `~/MacWinSync` on macOS,
`~/Documents/MacWinSync` on Windows. macOS deliberately avoids
`~/Documents`: that tree is TCC-protected, and a missing or partial
privacy grant made scans and renames stall (v0.4.1). An existing
`~/Documents/MacWinSync` is moved to `~/MacWinSync` once on startup.

Logs are also written to a file: macOS
`~/Library/Logs/MacWinSync/macwinsync.log`, Windows
`%LOCALAPPDATA%\MacWinSync\logs\macwinsync.log` (rotated at 1 MiB,
2 backups). If something goes wrong, that file is the first place
to look.

## Pairing two machines

1. Install MacWinSync on both machines and connect both to the same Wi-Fi.
2. On machine B, tray menu → **Allow pairing for 60s** (this opens the
   status window and shows a fresh 6-digit code — the code changes every
   time you open the window).
3. On machine A, open **Devices → Add device → Connect to another
   device**. Choose B from nearby devices or enter B's IP address,
   then enter B's six-digit code and choose **Pair device**.
4. Compare the displayed certificate fingerprint with the one on B.
   Copy text on A and paste on B to check that sync works.

If pairing fails: check both machines are on the same Wi-Fi (not a guest
network), VPNs are off or set to allow LAN traffic, and the Windows/macOS
firewall allows MacWinSync (ports 53318/53319 TCP, mDNS UDP 5353). If it
still fails, check the log file (see above) — connection and parse
errors are logged there.

## Test on two machines

1. Pair the machines as above.
2. On the Mac, copy a sentence. On Windows, paste it into Notepad.
3. On Windows, copy a different sentence. On the Mac, paste it into Notes.
4. Copy on both at the same time: the later copy wins on both sides.
5. Tray → Pause sync: copies no longer cross over; Resume restores it.

## What was NOT built / tested here (honest status)

- macOS and Windows binaries were **not** built or tested on the Linux
  development VM: the Tauri app needs macOS/Windows SDKs and, on Linux,
  GTK/WebKit dev headers. Those headers cannot be installed on this VM:
  `apt-get install libgtk-3-dev` fails with held broken packages because
  the image pins `libzstd1` to a custom `1.5.5+dfsg2-2build1.1+hatch2`
  build, which conflicts with Ubuntu's `libzstd-dev`
  (`= 1.5.5+dfsg2-2build1.1`). Downgrading a system library to work
  around this was deliberately not attempted. `cargo check
  -p macwinsync-desktop` fails at the `gdk-sys` build script
  (`Package gdk-3.0 was not found`). `cargo test
  -p macwinsync-core` is the gate that runs here and in CI.
- The desktop app is built by GitHub Actions on `macos-latest` and
  `windows-latest` runners (see `.github/workflows/ci.yml`).
- Real clipboard behaviour on macOS/Windows (arboard) is exercised only
  through the `MockClipboard` in tests here; verify steps 2–5 above on
  real machines after the first CI build.

## Security notes (v0.1)

- LAN-only. The pairing code is shown on the receiving device's status
  window; the receiving user must open the 60 s pairing window. The code
  travels inside a TLS session (TOFU verifiers), never in plaintext, and
  is rotated every time the window is opened and after every successful
  pairing. After 5 wrong guesses the window closes. After pairing, trust
  is the pinned certificate fingerprint — a different device cannot
  impersonate a paired peer, and every envelope's `origin` is checked
  against the TLS-authenticated peer. Do not pair on untrusted public
  Wi-Fi: a 6-digit code is still only 1M possibilities.
- Clipboard contents cross the LAN encrypted (TLS 1.3), but anything you
  copy — including passwords — is synced while sync is on. Use Pause sync
  when copying secrets.
