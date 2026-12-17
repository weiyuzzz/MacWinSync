# Acceptance records (MacWinSync)

Checklists and results for the acceptance scenarios that cannot run
in CI. Round 2, Issue #42.

CI covers: core unit tests (including the deterministic NIC
address-selection tests — `advertise_addresses_from` with injected
interface lists, identical on every host), clippy, the dependency
audit, the status-window JS syntax check, the status-window JS smoke
test (`scripts/status-smoke.mjs`, which renders the page against a
fake Tauri backend and asserts on the output), and the macOS +
Windows builds.

The scenarios below need two real machines (a Mac and a Windows
PC), real networks, real sleep, and a real old build — so they are
checklists with a results table, not automated tests. Fill in one
row per run; a scenario is accepted only when a row says PASS.

## How to record a run

| Date | Versions (Mac / Windows) | Scenario | Result | Notes |
| ---- | ------------------------ | -------- | ------ | ----- |
| _e.g. 2026-12-__ | _v0.5.0 / v0.5.0_ | _dual-platform installer_ | _PASS_ | _…_ |

## 1. Dual-platform installer

Install, upgrade, and uninstall on both platforms, from the release
assets (never a dev build).

- [ ] macOS: fresh install of the `.dmg` (drag to Applications),
  launch, no Gatekeeper block beyond the expected unsigned-app
  warning (see `docs/RELEASE.md` — the installers are unsigned
  until code signing lands).
- [ ] macOS: upgrade from the previous release over the installed
  app — settings, pairings, and the sync folder survive.
- [ ] macOS: uninstall (quit, delete the app, delete
  `~/Library/Application Support/MacWinSync` if a clean slate is
  wanted) — no leftover background process.
- [ ] Windows: fresh install of the NSIS `.exe`, launch, no console
  window flashes on launch.
- [ ] Windows: upgrade from the previous release — settings,
  pairings, and the sync folder survive.
- [ ] Windows: uninstall via Settings → Apps — no leftover tray
  process, no leftover service.

| Date | Versions | Result | Notes |
| ---- | -------- | ------ | ----- |
|      |          |        |       |

## 2. Mac ↔ Windows online acceptance

Both machines on the same LAN, both running the release build.

- [ ] Pairing: the Mac shows a code, the Windows PC pairs with the
  Mac's LAN IP, and the fingerprint shown on each side matches the
  other side's displayed fingerprint.
- [ ] Clipboard Mac → Windows: copy text on the Mac, paste on
  Windows. Copy an image on the Mac, paste on Windows.
- [ ] Clipboard Windows → Mac: same, both directions.
- [ ] File Mac → Windows: create / edit / delete a file in the Mac
  sync folder; the Windows copy follows within one manifest cycle
  (≤ 60 s, normally ~2 s).
- [ ] File Windows → Mac: same, both directions.
- [ ] Simultaneous edit: edit the same file on both sides at once —
  one side wins the main path, the other side's version is preserved
  as a `name (conflict, …)` file, and the status window reports the
  conflict.
- [ ] Large file (≥ 100 MB): transfers completely, hash-verified,
  and the status window shows sent = saved.

| Date | Versions | Result | Notes |
| ---- | -------- | ------ | ----- |
|      |          |        |       |

## 3. Network switch

- [ ] Switch the Mac to a different Wi-Fi network (or unplug /
  replug Ethernet) while paired: the peer is re-discovered and sync
  resumes without restarting the app.
- [ ] Disable Wi-Fi on one machine so only Tailscale connects the
  two: sync continues over the tailnet address (slower is fine,
  dead is not).
- [ ] Bring the LAN back: the next sync goes over LAN again (the
  dial order is LAN first).

| Date | Versions | Result | Notes |
| ---- | -------- | ------ | ----- |
|      |          |        |       |

## 4. Sleep / wake

- [ ] Sleep the Mac (lid close / Sleep) for ≥ 1 minute with the peer
  online, then wake: the status window shows "Waking up…
  reconnecting" briefly, then Online, and clipboard + files sync
  without restarting the app.
- [ ] Same for Windows (Sleep / Hibernate), both directions.
- [ ] Copy text on machine A while machine B sleeps; wake B: the
  copy arrives (not re-sent as a fresh copy, and not lost).

| Date | Versions | Result | Notes |
| ---- | -------- | ------ | ----- |
|      |          |        |       |

## 5. Old-version interop

- [ ] One machine on the previous release (v0.4.2), the other on
  the new build: they pair and sync clipboard + files both ways.
  (The wire version is unchanged and TLS is 1.3-only on both sides,
  so this is expected to work — the row proves it instead of
  assuming it.)
- [ ] The old build's status window still shows the new peer, and
  vice versa.

| Date | Versions | Result | Notes |
| ---- | -------- | ------ | ----- |
|      |          |        |       |

## 6. File locks

- [ ] Open a synced file in an editor that locks it (e.g. Word on
  Windows, or `flock` on the file) and edit the same file on the
  peer: the locked side is NOT silently overwritten or deleted —
  the transfer is refused / deferred, the manifest is unchanged,
  and the file syncs once the lock is released.
- [ ] Delete a file on the peer while the local copy is locked: the
  local file is kept (or preserved as a conflict file), never
  silently deleted; the delete applies once the lock is released.
- [ ] Check the log for the refused commit: it says what failed
  (disk / lock), not "hash check failed" — the error split from
  #42 (`Mismatch` vs `CommitFailed` vs `Stale`).

| Date | Versions | Result | Notes |
| ---- | -------- | ------ | ----- |
|      |          |        |       |

## 7. v0.7.0 First Run — pending physical devices

Use a disposable folder and two clean profiles. Record OS, build SHA,
direction and actual elapsed times. Repeat with sender and receiver reversed.

- [ ] Discover the peer (target ≤5 s), pair (target ≤30 s) and paste the sample. Also check manual IP when discovery is unavailable.
- [ ] Pause clipboard only. Transfer a file, copy while paused, resume, verify no replay and then copy fresh text.
- [ ] Pause files only. Verify clipboard sync, change a file and verify it arrives after resume. Toggle global pause without losing channel choices.
- [ ] Copy a PNG over 2 MiB. Confirm the warning appears and can be dismissed. Check a smaller PNG and repeat after sleep.
- [ ] Modify one file twice, verify final content on the peer and check save counts against sent counts.

| Date | Mac / Windows builds | Direction | Discovery / pairing | Result | Notes |
| --- | --- | --- | --- | --- | --- |

## 8. v0.8.0 clipboard handoff and progress — real devices pending

Repeat in both directions on a Mac and Windows PC. Record OS, SHA and results.

- [ ] Pair with an older version. Existing sync works and the old peer cannot be selected for handoff.
- [ ] Select each other. Test manual send, page shortcut and optional automatic copy. Confirm the target device only receives the selected file batch.
- [ ] Copy multiple files, Unicode names and empty folders. Paste in Finder and Explorer. Compare hashes and repeat the same names. Delete the source and verify previous Inbox copies.
- [ ] Send a 3–10 MiB PNG. Paste in an editor. While another transfer is active, change the receiving clipboard and verify Inbox fallback.
- [ ] Watch both directions and per-file progress on a slow link. Verify 100% sent precedes confirmed save. Confirm progress for ordinary folder changes and resumed offsets.
- [ ] Cancel, disconnect, retry and pause each channel. Check for partial files, echoes, incorrect receipts and progress left on screen.
- [ ] Check >32 MiB, >256 entries and conflicting names. Verify local originals remain unchanged.

| Date | Builds | Direction | Result | Notes |
| --- | --- | --- | --- | --- |

## Developer workflow · v0.9.0

Pending native checks with the [CLI examples](DEVELOPER_WORKFLOW.md) on macOS and Windows

- [ ] Verify Chinese paths, spaces, nested mappings and no match. Check ordinary paste and dismiss preview.
- [ ] Select among multiple paired peers. Verify only the chosen device receives a diff and files. Check offline, mismatched ID and both pauses.
- [ ] Confirm sender and receiver progress and final save. Disable Local CLI and verify access fails after restart.
