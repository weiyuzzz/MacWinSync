# Changelog

All notable changes to MacWinSync are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/).
Version numbers are the app version from `apps/desktop/src-tauri/tauri.conf.json`,
which is the single source of truth (see `.github/workflows/ci.yml`,
job `version-check`). The workspace `Cargo.toml` version (`0.1.0`) is the
Rust crates' own version and is intentionally not tied to the app version.

## [Unreleased]

## [1.0.1] - 2026-12-28

- Use the same mouse and keyboard controls on macOS and Windows. Honor the Mac shortcut mapping preference in both directions.
- Select nearby devices and enter a six-digit code directly. Open sharing preferences after pairing.
- Share wake detection between watchers and recognize sleep when the monotonic clock pauses.
- Improve Mac permission guidance and use a fixed self-signed identity for Mac releases.
- Check for stable releases in Settings, with optional startup checks.
- Confirm before downloading, verifying the signed package and restarting on Windows or macOS.
- Publish signed update packages and a GitHub Releases manifest from tagged builds.

## [1.0.0] - Hardware validation pending

- Request control from either paired desktop, optionally pin one controller, restore after wake and connect at app startup.
- Forward input only after crossing a configurable edge, without bringing up a Windows focus window. Use F12 or the tray to stop.
- Set position, delay, speed and permissions in Devices. Use virtual desktop bounds across monitors.
- Send confirmed selections over a dedicated TLS stream. Verify hashes, resume partial files on resend, and preserve name collisions.
- Native platform test plan and known limitations are in docs/INPUT-SHARING.md.

## [0.7.0-beta.3] - 2026-12-16

### Fixed

- Isolate the Windows capture window from local IME composition and recover original virtual keys when possible.
- Retry focus briefly at the shared edge and offer a three-second click prompt if Windows declines activation.

### Added

- Tap either Shift key within 400 ms to send Control + Space to macOS. Shift combinations and long presses do not trigger this shortcut.

## [0.7.0-beta.2] - 2026-12-14

### Fixed

- Confine and hide the Windows cursor during Mac control. Return control on focus loss without dropping the authenticated input connection.
- Coalesce rapid mouse movement before queueing, tolerate delayed heartbeat replies and keep input alive across ordinary sync reconnects. Log input session transitions and failure reasons without recording keystrokes.
- Revoke input sharing and cancel large clipboard transfers when sync is paused. Pausing clipboard history alone leaves the session running.

## [0.7.0-beta.1] - 2026-12-14

### Added

- Experimental Windows-to-Mac input sharing with per-session consent, optional left Ctrl to Command mapping, left/right screen placement and F12 to exit during control.
- Streamed online clipboard for PNGs over 2 MiB through 20 MiB and up to 32 validated references to files already synced at both ends. The v1 clipboard frame stays compatible with existing releases.

## [0.6.0] - 2026-12-12

### Added

- The redesigned desktop UI is now stable, with device management, searchable
  clipboard history, diagnostics, and light and dark themes.

### Fixed

- Check the paired device's TLS certificate and Hello reply before reporting
  a successful network probe.
- Restore modification times on Windows and defer remote deletions when
  a regular file blocks access to a parent directory.
- Reconnect paired devices after sleep even when both sync queues are empty.
- Keep marked reachability probes out of the sync connection pool. Update both
  devices so each side can identify probes from the other.

## [0.6.0-beta.1] - 2026-12-10

### Added

- Desktop navigation with Overview, Devices, Files, Clipboard and Settings.
- Device connection diagram, nearby device selection and a separate pairing dialog.
- Searchable clipboard history with image previews, grouped privacy settings,
  and searchable diagnostics that retain original event messages.
- System, light and dark appearance, with English and Simplified Chinese.

### Changed

- File sync shows sent files and peer save acknowledgements separately.
- Clipboard and file transfer protocols, identity and existing settings are preserved.

## [0.5.0] - 2026-12-07

### Fixed

- Sleep/wake and network-change recovery: the tray app now detects a
  monotonic-clock jump (sleep/wake) and re-picks mDNS advertised addresses
  when the network changes, instead of waiting on passive timeouts
  (Issues #1, #2).
- Heartbeat now expects an ACK (`Pong`): a peer that stops answering is
  shown offline instead of staying "Online" forever (Issue #6).
- TCP keepalive is enabled on sync connections, and reconnect uses
  exponential backoff with jitter instead of a fixed 5 s retry
  (Issues #7, #8).
- Simultaneous edits to the same file no longer silently lose data: the
  losing side is kept as a `*.conflict-*` file and the status window
  reports it (Issue #4).
- File transfers on slow links no longer loop forever (Issue #9).
  An interrupted transfer resumes from its retained offset, and the
  per-directory baseline — delete confirmations plus the resume
  index — is now persisted across restarts, so a restart resumes
  from a valid checkpoint instead of starting over (Issues #10, #38).
  (Correction: the earlier wording claimed cross-restart resume was
  already done in Phase 2 — it was in-memory only until #38.)
- File transfers are budgeted per task instead of per queued chunk: a
  large directory or a large file to a slow peer no longer drops
  chunks mid-stream, a manifest over the 4 MiB frame limit is sent in
  pages, sent files are distinguished from files the peer confirmed
  saved, and clipboard latency behind file traffic is measurable in
  the status window (Issues #36).
- A frame that arrives in segments, or is interrupted by a read
  timeout mid-frame, is restored instead of lost: the connection keeps
  an incremental receive buffer, and idle polling, incomplete receive,
  whole-frame timeout, and protocol errors are distinct outcomes
  (Issue #37).
- Switching sync folders no longer lets the old folder's deletes,
  tasks, or cached manifests affect the new folder: each folder keeps
  its own persisted baseline, and old tasks and caches are discarded
  on switch (Issue #38).
- A failed file commit no longer always reports as a hash problem:
  `DoneDecision` now distinguishes a checksum failure (`Mismatch`),
  a disk/commit failure (`CommitFailed`, with the reason — unreadable
  local file, refused name, failed rename), and a superseded transfer
  (`Stale`); the status log says which one it was (Issue #42).
- The NIC address-selection test no longer depends on the test host:
  `advertise_addresses_from` takes the interface list and the
  Tailscale address as inputs, so the LAN-first / tailnet-second /
  no-duplicates ordering is asserted on injected data, identical on
  every host (Issue #42).
- CI now runs a status-window smoke test (`scripts/status-smoke.mjs`)
  in addition to `node --check`: the page is loaded with a stubbed
  DOM and a fake Tauri backend, the real render path runs, and the
  test asserts on the rendered output — a renamed element id or a
  render branch that throws for one status shape now fails CI
  instead of failing silently at runtime (Issue #42).
- File scanning is event-driven instead of re-walking the whole
  folder every 2 s: a filesystem watcher (`notify` — inotify /
  FSEvents / ReadDirectoryChanges) reports changed paths and only
  those are re-scanned (`scan_changed`); a full scan still
  reconciles every 60 s, after a wake, and whenever the watcher is
  unavailable, and every 10 minutes it re-hashes everything to
  catch a same-size edit that kept its mtime (Issue #43). Reference
  numbers at 2000 files: incremental scan ~2–3 ms vs warm full scan
  ~8–11 ms (see `docs/PERF_BASELINE.md`).
- Simultaneous dials no longer race: dials use a deterministic tie-break,
  Tailscale addresses are detected, and dial candidates are ranked by
  interface (Issues #12, #13, #14).

### Security

- The identity private key and clipboard history are restricted to the
  current user via the Windows ACL, and token/secret-like clipboard
  content is no longer recorded in history (Issue #5).
- The sync channel negotiates TLS 1.3 only; TLS 1.2-only peers can no
  longer connect (Issue #17).
- The release workflow runs least-privilege (only the publish job can
  write, and only it holds the OIDC token), pins every Action to a
  commit SHA and the tools to fixed versions (Rust 1.100.1, Tauri
  CLI 2.13.0), never overwrites a published asset, and ships a
  SHA-256 digest plus a build-provenance attestation with every
  installer, so a download traces back to its tag and commit
  (Issue #41). The installers are still unsigned — see
  `docs/RELEASE.md` for exactly what code signing needs.

### Changed

- Core locks are poison-tolerant, a panic hook logs crashes instead of
  silently dying, and startup failures exit with a clear message
  (Issue #3).

## [0.4.2] - 2026-12-06

### Fixed

- Paired peers' addresses are remembered (`last_addrs`): when mDNS is
  blocked or the peer is not discoverable, the app dials the
  last-known address instead of leaving the pairing stranded.

### Changed

- Release workflow: build on `macos-latest`, keep the `.app` so the
  Info.plist gate can inspect it, and check the real Windows binary
  name (`macwinsync-desktop.exe`).

## [0.4.1] - 2026-12-06

### Fixed

- macOS declares `_macwinsync._tcp` in `NSBonjourServices`: macOS 14+
  no longer silently drops mDNS, so the Mac can be discovered and
  connected to.
- Default sync folder moved out of TCC-guarded `~/Documents` to
  `~/MacWinSync` on macOS — a missing or partial privacy grant made
  scans and renames stall. An existing `~/Documents/MacWinSync` is
  moved once on startup.

### Changed

- Releases are built from the tag by GitHub Actions and gated on the
  macOS (NSBonjourServices) and Windows (GUI subsystem) checks.
  Before v0.4.1 installers were built by hand, so a release could be
  cut from a working tree that did not contain the connectivity fixes.

## [0.4.0] - 2026-12-06

> No tag or GitHub release was ever cut for v0.4.0 — it was superseded
> by v0.4.1 the same day. The entries below describe the code state
> at `96861f3`.

### Added

- Clipboard images sync like text (screenshots, copied pictures —
  PNG, 2 MiB cap, only to peers that advertise the capability).
- Auto-start at login (macOS LaunchAgent, Windows Run key, Linux
  autostart file).
- Discovery advertises the LAN address and the Tailscale address,
  dialling LAN first.
- Local clipboard history (100 entries, click one to copy it back —
  history never leaves the machine).

## Earlier development history

The following entries were migrated from the original README. They describe historical development milestones, not a claim that every version was published as a release.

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
