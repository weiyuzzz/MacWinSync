# MacWinSync — DESIGN.md (v0.6.0)

## Goal
Seamless clipboard TEXT sync + LAN device pairing between macOS and Windows,
background tray app, lightweight. Folder sync is v0.2; v0.1 only creates the
folder.

## Non-goals (v0.1)
- Folder sync, clipboard images/files, remote (non-LAN) sync, cloud relay,
  multi-device mesh (each device syncs to all its paired peers, but there
  is no peer-to-peer relay between two peers that are not paired),
  mobile apps.

## Architecture

```
apps/desktop (Tauri v2 tray app, macOS + Windows)
  └─ crates/macwinsync-core (pure Rust, std threads, no GUI deps)
       ├─ device     — device id, identity (self-signed cert), fingerprint
       ├─ crypto     — pairing-code derivation, fingerprint pinning
       ├─ protocol   — length-prefixed JSON envelope framing
       ├─ sync       — loop prevention, debounce, last-write-wins
       ├─ clipboard  — Clipboard trait + MockClipboard (tests);
       │              real impl via arboard (macOS/Windows native)
       ├─ discovery  — mDNS `_macwinsync._tcp` (mdns-sd)
       ├─ transport  — TLS 1.3 server/client, mTLS, pinned fingerprints
       ├─ store      — device id + paired devices (JSON, atomic write)
       └─ syncfolder — ensure ~/MacWinSync exists (TCC-safe on macOS)
```

The core has no Tauri dependency, so it compiles and tests on Linux.
The desktop app is a thin shell: tray menu, status, pairing UI, and it
drives `SyncEngine` on background threads. Clipboard watching on each OS
uses the native clipboard (arboard); the core never touches the OS clipboard
directly in tests — it talks to the `Clipboard` trait.

## Transport & security (decision)

- **TLS 1.3 via rustls, mutual TLS.** Each device generates a self-signed
  X.509 certificate at first run (rcgen, **ECDSA P-256** — `KeyPair::generate()`
  defaults to P-256, not Ed25519 — CN = device id) and stores cert +
  private key in its local data dir.
- **TLS 1.3 only (Issue #17).** Every config is built with
  `builder_with_protocol_versions(&[&TLS13])` and the rustls `tls12`
  feature is off, so a peer that offers only TLS 1.2 cannot complete
  a handshake — the dialler logs the `ProtocolVersion` alert with a
  TLS 1.3 hint instead of failing silently. No released MacWinSync
  build speaks TLS 1.2 only (v0.4.2 already negotiates TLS 1.3), so
  this only breaks interop with a peer that was built TLS-1.2-only.
  Minimum version for interop is TLS 1.3.
- **Fingerprint pinning, not a CA.** Fingerprint = SHA-256 of the DER cert.
  The sync channel uses **standard rustls/webpki verification with the
  pinned self-signed certs as trust anchors** — there is no custom
  verifier. A self-signed cert that is byte-identical to a trust anchor
  validates under webpki, which is exactly how pairing pins it. (Note:
  rcgen's default params do NOT mark the cert as a CA cert; that is fine
  for this shape and must not be "fixed" by adding a CA constraint.)
  No expiry or hostname checks — the cert is an identity key, not a web
  cert.
- **Pairing with a 6-digit code, over TLS.** The pairing handshake runs on
  port 53319 inside a TLS session with trust-on-first-use verifiers on
  both sides (any parseable cert is accepted, but its handshake signature
  is verified with webpki, so the peer must hold the private key). The
  6-digit code therefore travels **encrypted**, never in plaintext — a
  passive LAN observer cannot steal it. To pair, the user opens the
  60-second pairing window on the *receiving* device (tray menu -> "Allow
  pairing for 60s", or the status window) and, on the initiating device,
  types the receiving device's code (shown in its status window). The
  receiver accepts only if the code matches its own displayed code AND
  the window is open; it then pins the initiator's fingerprint (taken
  from the TLS peer certificate, not from the JSON payload), and the
  initiator pins the receiver's fingerprint the same way. After pairing,
  both sides pin each other; later connections require an exact
  fingerprint match, otherwise the handshake is rejected.
- **Code rotation + rate limiting.** The code is regenerated every time
  the pairing window is opened and after every successful pairing, so a
  code seen once cannot be reused later. Failed attempts are counted;
  after 5 failures the window is force-closed. (A 6-digit code is still
  only 1M possibilities — do not pair on untrusted public Wi-Fi.)
- **Origin binding.** After the TLS handshake the server fingerprints
  the peer certificate, looks the peer up in the paired store, and
  requires every envelope's `origin` to equal that peer's id. A paired
  peer cannot spoof another peer's origin. A `hello` envelope with the
  peer's origin is required first on every sync connection.
- **Discovery via mDNS** (`_macwinsync._tcp.local`, TXT: `id`,
  `fp` = first 16 hex chars of fingerprint, `port`). Discovery only
  advertises; it never trusts — trust comes from the pairing code + pinning.
  The service is registered with no explicit IP and `enable_addr_auto`,
  so the mDNS daemon tracks interface addresses itself (the old UDP probe
  to 8.8.8.8 broke on offline LANs / VPN-as-default-route). Resolved
  addresses are tried IPv4-first; IPv6 link-local without a scope id is
  last. `ServiceRemoved` evicts stale peers, so a peer that renews its
  DHCP lease is re-discovered instead of staying stale.
- **No server, no cloud.** LAN-only. VPNs that break LAN multicast/broadcast
  will break discovery (documented in README).

## Protocol (framing)

Length-prefixed frames over the TLS stream:

```
[u32 BE length][UTF-8 JSON envelope, length bytes]
```

Envelope:

```json
{"v":1,"type":"clipboard_text","origin":"<device-id>","seq":42,
 "ts_ms":1796200000000,"text":"...","hash":"<sha256 hex of text>"}
```

Message types: `hello`, `ping`, `clipboard_text`, `bye`, plus the v0.2
file types (`file_manifest`, `file_request`, `file_meta`, `file_chunk`,
`file_done`, `file_delete`) and the v0.3.0 `unknown` fallback (see
"Protocol negotiation (v0.3.0)" below). `hello` is sent first on every
sync connection (it binds the connection to the peer's origin);
`ping` is the heartbeat (v0.3.0, every 5 s per live connection).
`bye` is reserved and currently unused.
Max frame: 4 MiB; a text clipboard over 1 MiB is dropped silently by
the sync engine, not synced.
Max frame: 4 MiB (v0.1 text only; a text clipboard over 1 MiB is rejected
by the sync engine with a warning, not synced).

## Clipboard sync — loop prevention & conflicts

- Every clipboard change is hashed (SHA-256 of UTF-8 text). A bounded
  seen-set (last 128 hashes, 10 min TTL) suppresses re-application.
- When the engine writes received text to the local clipboard it marks
  the resulting local change as "own echo" (same hash) and ignores it.
- Incoming text is ignored when `origin == self_id`.
- **Debounce:** local changes are coalesced for 150 ms before sending.
- **Last-write-wins:** each text carries `ts_ms` (sender wall clock).
  Apply an incoming text only if its hash is unseen AND
  `(ts_ms, origin)` is greater than the last applied `(ts_ms, origin)`
  in lexicographic order. Simultaneous copies resolve deterministically.
  A local send also records the watermark, so a stale remote copy (e.g.
  from a clock-skewed peer) cannot overwrite a newer local copy.
- **Hash is recomputed on receipt:** the hash in an incoming envelope is
  never trusted — a wrong hash would poison the seen-set and cause an
  echo re-send.
- **Sending:** a dedicated sender worker thread owns one persistent TLS
  connection per paired peer (3 s connect timeout, 10 s read/write
  timeouts on the client socket, so each stall against a peer that
  accepts TCP but never handshakes is bounded to ~10 s; a failed peer
  is then backed off 5 s measured from attempt end (the clock is
  re-read at each failure site — a stale loop-start timestamp would
  give a 10 s stall zero effective backoff), so it cannot monopolise
  the single worker thread and starve healthy peers), sends `hello`
  on a fresh
  connect, and retries failed envelopes from a **per-peer** outbox
  queue (bounded at 10 envelopes each) instead of silently dropping
  them. A stuck peer stalls only its own queue; delivery to healthy
  peers is never blocked behind it. Envelopes go to **all**
  paired-and-discovered peers, not just the first.
  Dialling runs on a per-peer thread (Issue #12), so one peer's
  3 s-per-address dial never blocks the worker or other peers'
  clipboard; only the larger device id dials (deterministic
  tie-break), the smaller only listens.
- **Pause:** a paused engine neither sends nor applies; local changes
  made while paused are not retroactively sent (documented behaviour).

## Persistence

Local data dir (per OS, via `dirs` semantics, implemented locally):
- macOS: `~/Library/Application Support/MacWinSync/`
- Windows: `%APPDATA%\MacWinSync\`
- Linux (dev only): `~/.local/share/macwinsync/`

Files: `device.json` (`{id, name}`), `identity.pem` + `identity_key.pem`,
`paired.json` (`[{id, name, fingerprint, last_seen_ms}]`),
`<peer-id>.pem` (each paired peer's certificate, needed for the TLS
trust store).
Writes are atomic (unique temp file — pid + ms + random + a process
counter — + file fsync + rename + directory fsync (Unix only; errors
ignored); the private key is written 0600 before the rename). Stale `.tmp` files from crashed
runs are cleaned up when the store is opened. The identity is validated on load
(cert parses, key parses, key matches cert); a corrupt/mismatched pair
is regenerated with a loud log line instead of silently breaking every
pairing. A paired peer whose cert is missing or unparseable is skipped
with a warning when building the trust store — one bad PEM cannot kill
sync for all peers. Device ids are validated as UUIDs at pairing time
(an unsanitised id was previously usable as a path component).

## Sync folder (v0.1)

On first run, create the sync folder if missing: `~/MacWinSync` on
macOS, `~/Documents/MacWinSync` on Windows. macOS moved out of
`~/Documents` in v0.4.1 because TCC guards that tree and a missing or
partial grant stalls scans and renames; an existing
`~/Documents/MacWinSync` is renamed to `~/MacWinSync` once at startup.
No watching, no transfer in v0.1. README states this explicitly.

## Tray app (desktop)

- A small status window (tray -> "Show status") hosts the pairing form
  and shows this device's pairing code, device name/id, paired devices
  and pause state. It is hidden at startup; there is no always-visible
  main window. (Earlier drafts had no window at all, which made pairing
  impossible — the pairing form and code were unreachable.)
- Tray menu: Show status, Pause sync / Resume sync (label flips),
  Show pairing code (opens the status window — `println!` is invisible
  in a GUI app), Allow pairing for 60s, Open sync folder, Quit.
- Auto-start (macOS LaunchAgent plist, Windows registry Run key) is
  **not implemented in v0.1**; earlier drafts claimed otherwise. Planned
  for v0.2.
- The sync server caps concurrent connections (16), sets a 60 s idle
  read timeout on accepted connections, and sleeps briefly on accept
  errors instead of spinning. The pairing listener has the same 16
  connection cap.
- **Handshake ordering (gotcha):** `peer_certificates()` is `None`
  until the TLS handshake runs, and the handshake only runs on first
  I/O. The sync server therefore reads the first envelope *before*
  fingerprinting the peer and enforcing the Hello-first/origin check;
  fingerprinting first dropped every connection.
- The status window's JavaScript lives in an external `src/main.js`
  (the CSP `default-src 'self'` blocks inline scripts). It invokes
  commands via `window.__TAURI_INTERNALS__.invoke` (falling back to
  `window.__TAURI__.core.invoke`; `app.withGlobalTauri` is true).
  `src-tauri/capabilities/default.json` grants `core:default` on
  window `main`. The five app commands need no explicit ACL entry:
  with no `AppManifest` configured, Tauri allows custom (non-plugin)
  commands from the local origin by default (only remote origins are
  blocked). There is no `core:invoke` permission in Tauri 2.13 — an
  earlier draft listed one, and it broke the build.
- `show_pairing_code` returns "" when no pairing window is open, so a
  dead code is never displayed as valid; the live code is never logged.

## Testing strategy

- Core unit tests: framing round-trip + oversize rejection, pairing-code
  derivation/verification, loop prevention, debounce/last-write-wins,
  store round-trip + atomicity, sync-folder creation.
- Integration test (core): two `SyncEngine`s over a loopback TLS channel
  with mock clipboards — A copies, B receives; B copies, A receives;
  no echo loop (bounded steps).
- Desktop app: NOT compiled on this Linux VM (no GTK/WebKit dev headers);
  built by GitHub Actions on macOS + Windows runners. See README § "What
  was NOT built/tested here".

## File sync (v0.2, implemented 2026-12-03)

Same TLS connection as clipboard, same envelopes, new message types
(`FileManifest`, `FileRequest`, `FileMeta`, `FileChunk`, `FileDone`,
`FileDelete`). Files are 64 KiB chunks, base64 in JSON (~87 KiB per
frame, far under the 4 MiB cap); max file 256 MiB.

- **Engine** (`crates/macwinsync-core/src/filesync.rs`, pure logic):
  manifest scan (hashes reused when size+mtime are unchanged),
  tombstones (path -> deletion ms,
  persisted in `tombstones.json`) so a delete survives the peer
  being offline, incoming transfers land in `.macwinsync-tmp/` and
  are only renamed into place after the full SHA-256 verifies.
  Paths are validated on receipt (no `..`, no absolute paths, no
  backslashes); symlinks, `.DS_Store`/`Thumbs.db`/`desktop.ini`,
  `~$*`, `*.tmp` and the temp dir are skipped.
- **Conflicts (Phase 2, #4, 2026-12-07):** mtime last-write-wins
  is gone — a remote version is taken when only the remote side
  changed since both sides last agreed on the file's content
  (agreement history: last 8 agreed versions per path), so a
  skewed clock cannot silently lose an edit. When both sides
  changed the same file since agreement (or both created it
  independently), the remote version is applied but the local
  version is first preserved next to the original as
  `name (conflict, <device>, <time>).ext` (local time, device name
  sanitized, ` (2)`/` (3)`… when a conflict file from the same
  second already exists); a remote delete of a locally-edited file
  preserves the local version the same way, then applies the
  delete. A delayed manifest listing an ancestor is ignored, never
  resurrected; a deliberate revert (rewritten file, new mtime)
  still propagates. Conflict files are ordinary synced files, so
  the loser's version reaches the other end and the exchange
  converges (same hash on both sides stops it) instead of looping.
  Each conflict is counted and the latest is kept for the status
  window (`conflict_count`, `latest_conflict`) plus a `warn` log
  line; a preserve copy that fails (disk full, permissions) fails
  closed — the remote version is not applied over an unpreserved
  local edit. No protocol change: no new envelope types, no caps,
  no version bump. Known limitation: a local delete that lands
  between FileMeta and FileDone, before the next 2 s scan
  tombstones it, is still resurrected by the incoming transfer
  (pre-existing race, same as before this change).
- **Scanner** (desktop, every 2 s): diffs the folder against the
  last manifest; a file whose mtime is under 1 s old is still being
  written, so its change is hidden from the engine until it settles.
  Re-sends the manifest + tombstone deletes every 60 s so missed
  transfers and deletes converge.
- **Sender worker**: two queues per peer — priority (clipboard)
  drains first and fully, bulk (file) drains up to 256 KiB per tick,
  so a big file can never starve a paste. File envelopes travel
  over the same shared bidirectional connection as clipboard.
- **Manifest on connect**: every new connection starts with a
  manifest exchange, so peers converge immediately.
- **Limits (honest)**: empty directories do not sync (files only);
  a delete made while the peer is offline propagates on reconnect
  via tombstones, but a file created and deleted while the peer is
  offline leaves no trace (correct — nothing to sync); v0.1 and
  v0.2 clients are not interoperable for file envelopes (v0.2 sends
  a manifest on connect, which kills a v0.1 reader — see the v0.3.0
  section). v0.3.0 degrades gracefully: it does clipboard-only with
  a v0.1 peer and full file sync with a v0.2 peer, so a mixed
  v0.2/v0.3.0 pair works; both machines should still run v0.3.0 to
  get the heartbeat, honest status, single-instance guard and file
  log.
- **Tests**: 18 filesync unit tests (path validation, ignore list,
  scan diff, manifest actions, transfer commit/abort, delete
  (plain + conflict-preserving), conflict naming, simultaneous
  edit + convergence, skewed-clock one-sided edit, stale ancestor,
  diverged meta with older remote mtime, mid-transfer local edit,
  repeated conflicts, 5 MiB conflict) +
  `sync_two_file_engines` integration test over loopback TLS with
  real temp dirs: create -> edit -> simultaneous create -> delete
  -> offline delete + reconnect (tombstone path).

## Open questions / v0.2
- Clipboard images (PNG) + file-clipboard (paths need the file first).
- Auto-start (macOS LaunchAgent, Windows Run key).
- Device name: uses the real hostname API (`hostname` crate), not env
  vars — launchd/GUI launches do not set `HOSTNAME`, so every Mac fell
  back to the same name.

## Windows fixes (v0.2.1, 2026-12-03)

Reported from the Windows machine running v0.2: the status window
stuck on "Loading" — the `get_status` command body ran, but the IPC
response never reached the page, while background threads (listeners
on 53318/53319, clipboard sync) worked fine. Code review found no
single blocking call and no lock inversion (`get_status` holds at
most one mutex at a time), so the fix targets the two most likely
causes and removes a third hazard:

- `get_status` / `get_logs` are now `async` commands. In Tauri v2 a
  synchronous command runs on the main thread; an async command runs
  on the runtime worker threads, so the WebView event loop can never
  be stalled by a poll.
- The status window is visible at startup (was `.visible(false)` +
  tray summon). A hidden-then-shown WebView2 on Windows did not
  reliably appear or wake its IPC channel. Tray "Show status" now
  does unminimize + show + focus.
- The frontend polls by self-scheduling `setTimeout` instead of
  `setInterval`, so a stalled poll can never pile overlapping invokes
  onto the main thread.

Other fixes in the same round:

- **Windows Firewall (install time):** the NSIS installer adds one
  program-scoped inbound rule (`netsh advfirewall firewall add rule
  name="MacWinSync" ... program="$INSTDIR\MacWinSync.exe"`) in
  `windows/hooks.nsh` (`NSIS_HOOK_POSTINSTALL`), removed on
  uninstall. This needs admin rights, so the installer is now
  `perMachine` instead of `currentUser`.
- **Discovery:** registration uses one explicit address — the
  default-route interface from `primary_local_ip()` — instead of
  `enable_addr_auto()`, which advertised Tailscale (100.64/10) and
  VM host-only (192.168.56.1) addresses. Falls back to addr-auto
  when no default route exists. Trade-off: the address is picked at
  startup; switching Wi-Fi networks needs a restart to re-advertise.
- **Connection count:** `sync_connections` now counts outbound dials
  as well as accepted ones (cap check before dialling, +1 on
  registration win, the reader thread owns the −1 on exit for both
  directions). `Status.connections` exposes it, and the status text
  is decided by it: the "Syncing" / "Syncing · N queued" lines only
  show with a live connection, "Idle · N device online" counts live
  connections, not peer-live guesses.

## v0.3.0 — graceful degradation, heartbeat, single-instance, file log (2026-12-05)

Root cause fixed: Windows ran v0.2, the Mac still ran v0.1.0. v0.2
sends a `FileManifest` on every new connection; v0.1's `MessageType`
had no file variants and no `#[serde(other)]` fallback, so its serde
parse failed, its reader did `Err(_) => break`, the connection died,
the sender redialled after a 5 s backoff, and the cycle repeated
forever. The probe only sends `Hello` (v0.1-compatible), so the peer
looked "reachable" while no sync ever happened, and no error was
logged anywhere useful.

### Protocol negotiation — wire `v` stays 1

The frame format is unchanged and `PROTOCOL_VERSION` is **not**
bumped: `recv` rejects any envelope with `v != 1`, and old builds
(v0.1, v0.2) strictly require `v == 1`, so a bumped Hello would be
dropped by an old peer before any negotiation could happen.
Negotiation happens at the `Hello` layer instead:

- `Envelope` gained an optional `caps: Option<u32>` field (serde
  default, skipped when absent). Old builds ignore unknown JSON
  fields, so a v0.3.0 Hello parses fine on v0.1/v0.2.
- `CAP_FILE_SYNC = 0x01`. A v0.3.0 Hello advertises it.
- A peer is file-capable if its Hello advertises the cap **or** it
  sends any file-type envelope first — that is how v0.2 peers are
  detected, since v0.2 sends a manifest on connect unconditionally.
- File envelopes are **never** sent to a peer that has not
  demonstrated file support. `PeerFileCaps` in core is a sticky-OR
  state machine (`on_hello` ORs the cap bit; `on_envelope` marks
  capable on any file-type envelope). Capability is re-derived on
  every new connection: `drop_conn` clears the peer's entry when
  its connection actually dies (clearing in `register_conn` would
  wipe caps just learned from the Hello that precedes it).
- Result: v0.3.0 does clipboard-only with a v0.1 peer, full file
  sync with a v0.2 peer and with itself. No file envelope can ever
  be sent to a v0.1 reader, so the incident's killer is gone even
  when the two machines run different versions.

### Unknown fallback + per-envelope containment

- `MessageType` gained an `#[serde(other)]` `Unknown` variant: an
  unknown type parses and is ignored/logged instead of killing the
  connection.
- `recv_envelope` skips malformed-JSON frames (up to 5 consecutive;
  the 6th bad frame ends the connection) and keeps reading.
  Hard decode errors — oversize frame, unsupported version — still
  fail the whole connection. The "a file failure cannot kill
  clipboard" claim is therefore scoped to *valid* frames; it is not
  a guarantee against a corrupt or oversized frame.
- **No two-connection split.** The incident's killer is fixed by
  the Unknown fallback + caps gating + per-envelope containment.
  The remaining connection killers are transport-level (TLS error,
  EOF, reset), which would kill a second connection on the same
  path anyway. A split would need a channel identifier in Hello,
  two connection maps / readers / sender paths and double TLS
  handshakes, for no additional fault isolation. Revisit only if a
  file-transfer failure is ever observed to kill clipboard on a
  v0.3.0 peer.

### Parse errors are logged

The reader's `Err` arm logs the error through `push_log` (which
writes to the file log, see below) instead of silently breaking,
and `clipboard.set_text` errors are logged too instead of being
discarded with `let _ =`.

### Heartbeat + recency-based "connected"

- Every live connection sends a `Ping` every 5 s (heartbeat
  interval must be shorter than the 10 s recency window, or a
  healthy idle peer would flicker). The reader updates
  last-activity on **any** envelope received (Ping, Hello,
  ClipboardText, file types); a successful send also counts.
- The UI-facing "connected/online" is now recency-based: a peer
  counts as connected if there was successful send/receive
  activity within the last 10 s. The raw live-socket count is kept
  as a separate diagnostic field (`Status.live_sockets`); the
  status window shows the recency-based value.
- Honest limitation: the heartbeat has **no ack**, so it proves the
  TCP path is up and our writes succeed — not that the peer app is
  alive. A zombie TCP peer could still show "Online". Driving
  "connected" from last-received only was rejected: idle v0.1/v0.2
  peers never send heartbeats, so they would show Idle/Offline
  despite a live connection.
- Outbound side learns caps only via the inbound Hello / the
  inbound side's manifest (Hello is dialer→listener only, so the
  reader can never see a Hello on an outbound connection). Worst
  case is the 60 s scanner re-send.
- **Pause:** outbound file traffic is fully suppressed while
  paused — `send_manifest_to` returns early when paused, and the
  sender worker's bulk-drain loop breaks on pause (envelopes
  enqueued just before pausing stay queued and drain after
  resume). Inbound file handling was already pause-guarded.
  Resume converges because `last_manifest_sent` stays stale while
  paused, so a manifest goes out on the first post-resume scan
  once the 60 s cadence is due.
- **Probe:** `probe_peer` sends a plain `Hello` (no caps), so the
  probed peer does not send a manifest into a socket that is about
  to close. Probing still only answers "is the peer reachable".

### Single-instance guard

`main()` binds ports 53318/53319 **before** starting Tauri, with
retries (v0.3.1): 53318/53319 sit inside macOS's ephemeral range
(49152–65535), so an unrelated outbound connection can hold one
briefly — a single failed bind does **not** prove another instance
is running. `bind_with_retry` tries 10x at 300 ms (~3 s window),
logging each retry to stderr and the file log, and only then shows
the OS dialog (\"MacWinSync is already running…\") and exits with
code 1. If either port stays held after retries, the new instance
shows the dialog and exits — no second window with no listeners.
The bound listeners are passed to the sync/pairing servers, so the
guard and the servers share the same sockets. Works on macOS and
Windows (Linux falls back to the same dialog path).

### Log to file

`FileLogger`, wired into `push_log` so every log line goes to the
file as well as the in-memory ring buffer (200 entries, still
shown in the status window; `clear_logs` clears only the ring):

- macOS: `~/Library/Logs/MacWinSync/macwinsync.log`
- Windows: `%LOCALAPPDATA%\MacWinSync\logs\macwinsync.log`
  (via `dirs::data_local_dir()`)
- Rotation at 1 MiB, keeps 2 backups (`macwinsync.log.1`,
  `macwinsync.log.2`); the handle is closed before rename, so
  rotation is safe on Windows. A failed open is retried on the
  next line instead of disabling the logger permanently.
- Startup `eprintln!` errors are captured where feasible; three
  remain on stderr (dialog Linux fallback, pre-state logger
  warning, `connect_to_peer` hot path — the last is on a hot path
  and the desktop never sees core's skipped-frame warnings, a
  known limitation).

### macOS local-network permission

`apps/desktop/src-tauri/Info.plist` (merged via
`bundle.macOS.infoPlist` in `tauri.conf.json`) sets
`NSLocalNetworkUsageDescription`: "MacWinSync needs access to your
local network to discover and sync with your other computer."

### Version

App version bumped to **0.3.0** in `tauri.conf.json` only; the
workspace `Cargo.toml` is untouched, so `Cargo.lock` does not
change and no browser upload was needed.

### Tests

`cargo test -p macwinsync-core`: **81 unit + 4 integration** pass
(caps gating, Unknown fallback, version acceptance, heartbeat /
recency, `recv_envelope` skip-boundary both sides, v0.3.2
name-sanitization + migration, v0.3.4 WSAETIMEDOUT timeout-detection
regression, v0.4.0 image envelope + caps + PNG round trip, engine
image/replay paths, Tailscale pick + address sort, history caps,
two-engine image sync without echo loop). Desktop crate
is not typechecked on the Linux VM (no GTK/WebKit headers) — CI
clippy is the gate for desktop code.

## v0.3.2 — mDNS instance name + pairing/probe observability (2026-12-05)

## v0.4.0 — clipboard images, auto-start, multi-address discovery, clipboard history (2026-12-06)

### Clipboard images

A screenshot or copied picture now syncs like text. `arboard`
hands out raw RGBA bytes, which are PNG-encoded for the wire
(`clipboard::encode_png` / `decode_png`, via the `image` crate —
already in Cargo.lock as an arboard transitive dep, so no new crate
versions). PNG encoding is deterministic for the same input, so the
PNG bytes double as the change-detection and loop-prevention hash.

- New `MessageType::ClipboardImage` (`"clipboard_image"`). Payload
  reuses the envelope fields: `data` = base64 PNG, `size` = PNG byte
  length, `hash` = SHA-256 of the PNG bytes. No new envelope fields.
- New cap bit `CAP_CLIPBOARD_IMAGE = 0x02` and a `PeerImageCaps`
  state machine mirroring `PeerFileCaps` (Hello caps, or an image
  envelope proving capability). Images are only sent to peers that
  advertise the bit; a v0.3.4 peer parses the type as `Unknown` and
  skips it, so the gate is about not wasting the queue, not about
  compatibility. The sender worker drops image envelopes for
  non-capable peers and warns once per peer; the warn-once flag
  lives in `AppState` and clears on disconnect and on a fresh Hello,
  so a peer that upgrades then downgrades warns again instead of
  dropping images silently (review S7).
- **Hello reply (review B1):** the inbound side answers with its own
  `hello_caps` right after registering an accepted connection, and
  the connection reader has a `Hello` arm that records the peer's
  caps. This is what makes caps symmetric: the dialling side never
  gets a Hello back otherwise, and its reader only learns caps from
  file or image envelopes — file sync survives that because the
  manifest is proactive, but images have no equivalent signal, so
  without the reply an outbound connection would never learn the
  peer's image capability and images in that direction would be
  dropped until the peer happened to send an image first. A v0.3.4
  peer ignores the reply (`_ => {}` in its reader) and masks only
  the 0x01 bit. Probe Hellos carry caps=0, a no-op.
- Cap: **2 MiB PNG** (`MAX_CLIPBOARD_IMAGE_BYTES`). The frame cap is
  4 MiB and base64 inflates by 4/3, so 2 MiB is ~2.8 MiB of JSON —
  inside the frame with room. A 1080p/1440p screenshot PNG is
  usually well under this. Bigger images stay local with a log line
  (once per copy, not every 300 ms poll); they are never silently
  downscaled. Raising the cap later means chunking images or a
  bigger frame, not a bigger constant. The decoded size is also
  capped at **16 MP** (`MAX_CLIPBOARD_IMAGE_PIXELS`, 64 MiB RGBA):
  a 2 MiB flat-colour PNG can decode to hundreds of megapixels, so
  `decode_png` reads the dimensions from the IHDR chunk first and
  rejects absurd sizes before decoding (review S1).
- The engine (`sync.rs`) treats text and images as one clipboard:
  one seen-set, one last-write-wins watermark, one pending slot.
  `on_remote` validates an image envelope the same way it validates
  text (finding 16): base64 must decode, the bytes must start with
  the PNG magic (review S2 — checked before `remember()`, so a
  hash-correct non-PNG payload cannot poison the seen-set or the
  watermark), `size` must match the decoded length, the PNG must be
  within the cap, and the recomputed SHA-256 must match the
  envelope's hash. PNG decoding itself happens in the reader when
  it decodes for `set_image` — a peer that sends non-PNG bytes with
  a correct hash gets its image ignored with a warning.
- Watcher disambiguation: a copy can carry both text and an image
  (an image copied from a web page brings alt text / a URL). When
  both changed in the same 300 ms poll the image wins and the text
  is only baselined — sending both would make the peer apply one
  and then the other. When only the text changed, the text goes.
  When the image leaves (text copied over it), the text goes.
  When the image is oversize or fails to encode, the text that came
  with it is **not** baselined — it falls through to the text branch
  and still syncs (review S4). Change detection compares raw RGBA
  pixels (a memcmp, ~1 ms for 1080p); PNG encoding runs only on a
  changed image, once per copy, because encoding every poll would
  burn a CPU core.
- `set_image` retries 4x with 40 ms gaps, same as `set_text`
  (same Windows clipboard-lock hazard).

### Auto-start

- macOS: a LaunchAgent plist at
  `~/Library/LaunchAgents/com.macwinsync.app.plist` (label = the
  bundle id), `ProgramArguments` = the running binary's path,
  `RunAtLoad`. Windows: the HKCU Run key (`MacWinSync`), written
  via `reg.exe` — no new dependency; shelling out to OS tools is
  already the pattern (powershell for the already-running dialog,
  explorer for "Open log file"). Linux: an XDG autostart
  `.desktop` file. The value always holds
  `std::env::current_exe()`, so a debug build and an installed
  build do not fight over one entry. The binary is GUI-subsystem,
  so no console window opens at login.
- Toggle in the status window ("This device" card) and in the tray
  menu (a plain MenuItem whose label flips to "✓ Start at login",
  like the pause item — no CheckMenuItem API surface). The
  preference lives in `settings.json` (`SyncSettings.auto_start`),
  but the OS entry is the source of truth: on startup the app
  reconciles the two — a plist/key deleted by hand turns the
  preference off instead of being silently recreated, and an entry
  pointing at a moved app is rewritten with the current path.
  Windows details (review S6): disabling checks entry existence
  first instead of parsing `reg`'s locale-sensitive stderr, and a
  non-ASCII exe path trusts the entry's existence because `reg
  query` renders it in the console codepage and the path could
  never match after `from_utf8_lossy`. Linux: the `.desktop`
  `Exec` line is quoted so paths with spaces work (review S5).
- The entry is only written, never loaded: the app is already
  running when the user enables it, and loading a LaunchAgent for
  a running app would launch a second copy (which the
  single-instance guard would reject with a dialog).
- Side fix: `apply_sync_folder` used to construct a fresh
  `SyncSettings` with only the folder, which would have reset
  `auto_start` to false on every folder change. It now loads the
  existing settings and updates only the folder.

### Multi-address discovery

- `Discovery::start` now advertises **two explicit addresses**:
  the LAN address from the default route first, then the
  Tailscale address (100.64/10) when one exists. `ServiceInfo::new`
  accepts a slice of addresses (`AsIpAddrs` for `&[IpAddr]`), so
  no addr-auto is needed. When neither is known, the old addr-auto
  fallback still applies.
- Tailscale detection (`pick_tailscale_ip`, pure and tested):
  only an interface whose name looks like Tailscale
  (`tailscale*`, macOS `utun*`) qualifies. A 100.64/10 address on
  an unnamed interface is an ISP CGNAT WAN address, not a tailnet
  address, and is deliberately NOT picked — advertising it would be
  a dead end that costs a 3 s dial timeout whenever LAN is down
  (review S3).
- Dial order (`sort_addresses`, refined): RFC1918 LAN IPv4 → CGNAT
  100.64/10 → other IPv4 → global IPv6 → link-local IPv6 →
  loopback. The dialer (`connect_to_peer`) already tries addresses
  in order with a 3 s per-address timeout, so a peer on the same
  Wi-Fi connects over LAN and a peer on another network falls back
  to the tailnet address after one timeout. The v0.3.2 mDNS
  sanitization and the v0.2.1 single-IP behaviour for the LAN
  address are unchanged.

### Clipboard history

- `history.rs` (core) + `history.json` in the data dir, newest
  first. Recorded when the watcher sees a new local copy and when
  the reader applies a remote copy (with its source marked local /
  remote). The engine's `is_known` check keeps the watcher from
  recording the echo of a remote apply as a second "local" copy;
  the store's `record` also dedups against the newest entry.
- Caps: **100 entries** total, **10 image entries**, **16 MiB**
  estimated serialized size (oldest images evicted first, then
  oldest entries). Images store PNG base64 — a 2 MiB PNG is
  ~2.8 MiB of base64, so the size cap is what actually bounds a
  history full of screenshots.
- UI: a "Clipboard history" card in the status window (newest
  first, 20 rows shown), each row with a preview (first 80 chars
  of text, or "Image · WxH"), size, source, time, and a Copy
  button. Copy puts the entry back on the clipboard **and replays
  it through the engine** (`replay_text` / `replay_image`), so it
  syncs to the peer as a normal copy: a forced pending entry skips
  the seen-set re-check in `poll`, which would otherwise drop it
  because the hash is already known. Clear button wipes the list
  and the file. No thumbnails: the CSP has no `data:` allowance,
  and the list API (`get_history`) returns a light view without
  the image payload so polling stays cheap.
- Privacy: history holds clipboard contents — passwords, tokens,
  private text. It is stored only in the local data dir, capped,
  clearable, never uploaded, never synced (each machine keeps its
  own list), and never leaves the machine except through the
  normal clipboard sync of the single item the user re-copies.

### Version

App version bumped to **0.4.0** in `tauri.conf.json` only; the
workspace `Cargo.toml` is untouched. `Cargo.lock` was regenerated
(it was stale: the v0.3.4 merge added `objc2`, `if-addrs` and
`tauri-plugin-dialog` to the manifests without updating the lock —
`cargo update -p image --offline` picked those up too, so the lock
now matches the manifests and `--locked` CI passes).

## v0.3.4 — reliable clipboard, device removal, no console window (2026-12-06)

Perez's own fix, rebased onto v0.3.3 (his commit 61dccc5 on
`build-v032`). The clipboard and connection problems that survived
v0.3.2 turned out to be three separate starvation/deadlock bugs,
plus two platform behaviours.

### Read timeouts are OS error codes, not substrings

`is_read_timeout` used to match the message text (`"os error 11"`),
which both missed Windows entirely (the message is localised) and
swallowed unrelated codes (`"os error 11"` also matches 110 and
111/ECONNREFUSED). It now parses the trailing `(os error N)` and
compares exactly: EAGAIN 11 (Linux) / 35 (macOS), ETIMEDOUT 110 /
60, WSAEWOULDBLOCK 10035, WSAETIMEDOUT 10060. On Windows an idle
read with `SO_RCVTIMEO` reports 10060, and the old check treated it
as fatal — every sync connection dropped 500 ms after opening while
the sender was mid-write. Regression test covers the localised
Windows message and the 111 must-stay-fatal case.

### Sender and reader share one TLS stream, so they share one mutex

The reader held the connection mutex for a 500 ms poll, and the
sender blocked on the same mutex — measured 14.4 s between a
clipboard envelope being queued and leaving the socket, with bursts
losing intermediate copies (22 s end to end). Three changes:

- Reader poll timeout 500 ms → 50 ms (`READ_POLL_TIMEOUT`), and the
  reader sleeps 2 ms (`READ_YIELD`) after each poll timeout so the
  woken sender wins the re-lock race instead of the reader.
- Sender uses `try_lock` instead of blocking: on a miss it leaves
  the envelope at the queue head and retries in 5 ms
  (`BULK_BUSY_WAIT`), so nothing is dropped and nothing spins.
- Write timeout 1500 ms (`WRITE_TIMEOUT`) on both directions: with
  no write timeout a full TCP window deadlocked the pair (writer
  holds the lock, peer's reader starves, neither drains). A timed-out
  write drops the connection and the envelope stays at the queue head,
  sent again after the reconnect — safe because a partial frame dies
  with the connection and a duplicate full frame is harmless for
  these envelope types. Trade-off (fixed in Phase 2, #9/#10, see
  below): a link under ~43 KB/s could never deliver one 64 KiB chunk
  inside 1500 ms, so file sync to such a peer looped; the timeout is
  now adaptive per frame and interrupted transfers resume from
  their breakpoint instead of restarting from 0.

### Clipboard write retries

The Windows clipboard is a single process-wide lock: `OpenClipboard`
fails whenever any other process — including our own 300 ms poll —
holds it open. Once open succeeds, arboard empties the clipboard
before writing, so a failure at that stage both loses the synced
text and wipes what the user had copied. `set_text` now retries 4
times with 40 ms gaps before giving up.

### macOS App Nap exemption

When the window is unfocused, App Nap coalesced the 300 ms
clipboard poll to ~7.5 s per pass (measured: 4 polls in 30 s),
so clipboard sync arrived "whenever it felt like it" and copies
between polls were silently dropped. `prevent_app_nap` holds an
`NSActivityUserInitiatedAllowingIdleSystemSleep` assertion for the
process lifetime (objc2, macOS-only dependency; a no-op stub on
other platforms). Display sleep is unaffected.

### remove_peer

Forgets a paired device completely: `paired.json` entry, pinned
certificate (`{id}.pem`, via `Store::remove_paired`, which also
deletes the cert file), discovery address, live-connection
bookkeeping and cached file-sync capability. A live connection's stream is replaced with a
`ClosedStream` (read → EOF, write → BrokenPipe) and the original
dropped, so its reader exits immediately instead of continuing to
apply that peer's clipboard. The sender worker prunes queues for
unpaired peers on every new envelope and, throttled to once a
second, on the tick path too — otherwise a removed peer's queued
file chunks would sit until the next clipboard copy arrived. The UI has a two-step Remove button
per device (Remove → Confirm delete, 5 s to reconsider); after
removal the peer is a stranger and re-pairing starts from scratch.

### Windows: no console window, ever

The `windows_subsystem = "windows"` attribute used to be gated on
`not(debug_assertions)`, so every debug build opened a console
window on launch. It now applies to all Windows builds. All
diagnostics go to the log file; `diag()` (core `lib.rs` and a local
one in `main.rs`) writes to stderr without ever panicking, because
a GUI-subsystem process launched from Explorer has no valid std
handles and `eprintln!` would abort the app on a failed write.
Remaining `println!`/`eprintln!` calls were converted (startup
banner now goes to the file log; pairing-allowed goes through
`push_log`).

### Logs and CSP

The Logs card shows the durable log file path and an "Open log
file" button (the in-app list is only a 200-entry ring buffer);
"Clear logs" is now "Clear view". CSP gains `connect-src 'self'
ipc: http://ipc.localhost` so `invoke()` works under the strict
`default-src` policy.

## v0.3.3 — status window shows the real version (2026-12-06)

The status window header hardcoded `v0.2` in `index.html` and was
never bumped, so every build since v0.2 displayed v0.2 even though
the binary was 0.3.x (Info.plist / bundle version was correct all
along). Now `get_status` returns a `version` field taken from
`app.config().version` (tauri.conf.json, the single source of truth
for releases — not the Cargo workspace version, which is 0.1.0),
and `main.js` sets the header from it on each poll. The header's
static text is version-free until the first poll lands.

## v0.3.2 — mDNS instance name + pairing/probe observability (2026-12-05)

### mDNS instance name must be a single label

macOS hostnames carry a trailing `.local` (`MacBook-Air.local`).
`default_device_name()` used to return it raw, and
`Discovery::start` passed it unchanged to `ServiceInfo::new`, so
the registered service name was
`MacBook-Air.local._macwinsync._tcp.local.` — five labels, never
resolvable — and the Mac never appeared in mDNS browsing at all
(`dns-sd -B _macwinsync._tcp` showed only the Windows peer).
Discovery dead also meant `probe_peer` (whose address table is
filled only by discovery) always returned false: peer permanently
offline, sync never started. Windows names (`DESKTOP-RNBV6M6`)
have no dot, so they worked.

Fix, three layers, all via `device::sanitize_device_name`
(first label of the name, fallback `MacWinSync`):

- `default_device_name()` sanitizes at the source.
- `Discovery::start` sanitizes defensively before
  `ServiceInfo::new` (protects a legacy stored name).
- Migration: `Store::identity_from_pems` normalizes a stored
  `device.json` name containing a dot and writes it back.
  Pairing is keyed by device id + cert fingerprint, so a
  display-name change cannot break pairing; the write is
  best-effort and never fails startup.

### Observability (P1)

- Successful pairing logs `paired with {name} ({id})` (info).
- `probe_peer` logs the reason for each failure branch (debug
  level — the probe loop runs every 30 s and `probe_all` already
  logs the reachable/offline transition once).
- `connect_to_peer` failures go to `push_log("warn")` instead of
  `eprintln!` (invisible for a GUI-launched app); it now takes
  `&Arc<AppState>`.
- `spawn_discovery` warns when `identity.fingerprint()` fails
  (was a silent return); each discovered peer is logged with id +
  addresses (debug).
- `spawn_tls_server` stays quiet while no peers are paired yet:
  the verifier cannot be built with an empty root store, and that
  is the expected pre-pairing state — the 5 s `TLS config failed`
  spam is gone. A config failure WITH peers is still logged.

## Phase 1 — wake + network recovery (Issues #1/#2, 2026-12-07)

### Wake detection is a clock jump, not a platform event

The audit asked for `NSWorkspaceDidWakeNotification` /
`PBT_APMRESUMESUSPEND` / logind `PrepareForSleep`, ideally via
Tauri's `RunEvent::Resumed`. Checked against the vendored tao
0.38 source: `Event::Resumed`/`Suspended` are only ever emitted
on Android/iOS — never on macOS, Windows or Linux. A `RunEvent`
handler would compile and never fire on desktop, so it was not
used.

Instead, `macwinsync-core::wake::WakeDetector` watches the
monotonic clock in the two short-interval loops (clipboard
watcher 300 ms, network watcher 5 s). While the machine sleeps
the thread is frozen; on wake the sleep returns and the elapsed
monotonic time is the whole sleep duration. A gap over 10 s is a
wake. False positives are harmless: recovery is idempotent
(drop conns, re-register, re-probe). Real platform hooks remain
possible follow-up work if this ever proves insufficient — each
needs a new platform dependency and cannot be exercised on a
Linux VM.

No suspend-side hook: with no platform event there is nothing
to log before sleep; the wake log line ("woke after ~Ns asleep")
is the observable equivalent.

### Wake recovery (Issue #1)

On wake, immediately: drop all conns (stream swapped for a dead
one, the `ClosedStream` pattern from `remove_peer`, so reader
threads see EOF instead of waiting out the 60 s read timeout),
clear `peer_last_activity`, re-register mDNS with fresh
addresses, probe all peers immediately, reset the sender's
per-peer retry backoff (`backoffs` map cleared via a flag — the
map itself stays local to the sender worker), run a file scan
immediately + force a manifest send, and re-baseline the
clipboard watcher so pre-sleep content is not re-sent. Status
window shows "Waking up… reconnecting" for 15 s (a deadline,
not a flag, so no thread has to remember to clear it).

### Network-change recovery (Issue #2)

A network watcher thread re-enumerates `advertise_addresses()`
every 5 s and compares the set with the advertised one
(`addresses_changed`, order-insensitive). On change it
re-registers mDNS — mdns-sd 0.15 re-registering the same service
replaces the old announcement, no `unregister` first, and the
browse session is untouched — resets the sender backoff and
probes immediately. Deliberately lighter than wake: no conn drop
(our address change does not break outbound conns; a dead
inbound socket fails its next write within 1.5 s and redials),
no clipboard re-baseline, no file scan. Retried at most every
30 s while mDNS stays broken, so the log does not spam.

The `Discovery` session is now kept in `AppState` (it used to
be dropped into a thread-local), so the handlers can reach it;
a missing session is restarted from scratch by the wake path
only — the 5 s watcher must not race the startup thread.

### Remembered addresses are timestamped (Issue #2)

`PairedDevice.last_addrs` is now `Vec<RememberedAddr>` —
`{addr, last_ok_ms}` — most-recent-success first, capped at 8.
Only the address a dial/probe actually reached is recorded
(`connect_to_peer` now returns the winning address; the old code
stored the whole tried list, dead addresses included), so after
a DHCP change the new address is tried before the stale one.
Legacy `paired.json` files with plain `"ip:port"` strings still
load (timestamp 0, sorts last). A re-proven front address inside
a 60 s quiet window writes nothing, so the 30 s probe does not
rewrite `paired.json` every pass. Downgrade note: a build from
before this change cannot parse the new object form — it would
read `paired.json` as empty. Forward-only, like every other
format change in this file.

### What this does NOT cover (Issue #14 fixed in Phase 2)

`primary_local_ip()` still picks the default-route interface via
a UDP connect to 8.8.8.8 — but it is now only a ranking hint and
the status display, not the advertised set (Phase 2, Issue #14:
all ranked local IPv4 candidates are advertised, so offline LANs
and VPN-takeover routing no longer lose the LAN address). The dial
side still relies on `sort_addresses` to try LAN first.
Re-registration makes a Wi-Fi switch / DHCP renewal recover
without a restart, and the 8.8.8.8 dependency itself is untouched
for the hint.

## Phase 1b — heartbeat ACK + TCP keepalive + exponential backoff (Issues #6/#7/#8, 2026-12-07)

### Heartbeat ACK (Issue #6)

Ping now carries a real per-peer sequence number (1-based,
monotonic across reconnects; the old code always sent seq 0),
and a peer that advertises `CAP_HEARTBEAT_ACK` (0x04) answers
each Ping with a Pong echoing the seq. The wire version stays 1
— the bit negotiates in the Hello `caps` field, exactly like
file sync and clipboard images. `HeartbeatState` (core) counts
unanswered Pings: a Pong for the newest Ping clears the count,
a Pong for an older Ping leaves the newer ones unanswered, and
stale/duplicate/future Pongs are ignored. At 3 consecutive
unanswered Pings (`MAX_MISSED_HEARTBEATS`) the sender worker
drops the connection, clears that peer's last-activity so the
status flips to Offline at once, and redials with backoff —
a zombie peer is detected ~15 s after its last Pong.

The reader answers Pongs directly (not via the sender worker's
queue): the reply must prove the *reader* is alive, and a Pong
queued behind bulk file chunks could arrive late enough to
trip the peer's own missed count. The write takes the
connection lock blocking, like the reader's own read path — the
sender holds it for at most one `WRITE_TIMEOUT` envelope, and a
skipped Pong during a long transfer would count against us on
the peer. A failed Pong write breaks the read loop: the socket
is dead anyway.

`connected` is now receive-only for every peer that sends
heartbeats — a successful send no longer counts as activity,
because a zombie peer's TCP still accepts our writes. This
partly reverses the v0.3.0 decision ("driving 'connected' from
last-received only was rejected"): the exception is now narrow
and explicit instead of global. A peer proves it sends
heartbeats by carrying any caps field in its Hello (v0.3+) or
by sending us a Ping; only a peer that never proves it —
pre-0.3, no caps field and no Ping ever seen — still counts
successful sends toward `connected`, because it has no other
liveness signal. Healthy current-version peers all send a Ping
every 5 s, so their status is unchanged; the only behaviour
change for them is that a wedged peer now shows Offline
instead of a false Online.

### Backward compatibility rule for Pong (Issue #6)

Older peers (v0.4.2 and earlier) never send Pong and are never
dropped for missing one. The missed-Pong drop only runs for
peers that advertised `CAP_HEARTBEAT_ACK` in their Hello (or
proved it by sending a Pong), and Pongs are only *sent* to such
peers — a legacy peer would parse a Pong as `Unknown` and warn
once per connection. Capability is per-connection and cleared
in `drop_conn` with the file/image caps, so a peer that
reconnects as an older build re-proves from its Hello. The
missed count also resets on disconnect, so a fresh connection
never inherits a stale count.

### TCP keepalive (Issue #7)

Every sync socket gets TCP keepalive right after connect
(`connect_tls_timeout`, outbound) and right after accept
(`accept_tls`, inbound): idle 10 s, probe every 5 s, 3 probes
before the kernel drops the socket — half-open detection in
~25 s, well under the 60 s app-layer read timeout that used to
be the only defence. std's `TcpStream::set_keepalive` only
takes a bool, so the values come from socket2 (new direct dep
of core, 0.6.5, already in Cargo.lock as a transitive dep — no
new crate versions). `with_retries` needs socket2's `all`
feature, which is an empty flag: it adds no dependencies and
exposes `TCP_KEEPCNT` on Linux, macOS and Windows alike, so
there is no per-platform retries gap to document. A keepalive
failure is best-effort — logged via `diag`, connection
proceeds, the app-layer heartbeat still watches the peer.
Keepalive is the kernel layer under the heartbeat ACK: it
notices a peer whose machine died or whose NAT mapping expired,
which Pong counting alone cannot, because Ping writes still
land in the local TCP send buffer.

### Exponential backoff with jitter (Issue #8)

The sender worker's fixed 5 s retry is now per-peer
`ReconnectBackoff` (core): 5 s → 10 s → 20 s → 40 s, capped
at 60 s, each step jittered ±25% (uniform sample), so two
machines that drop together desynchronise instead of
re-dialling in lockstep. The failure count lives in the worker
(`backoffs: HashMap<String, ReconnectBackoff>`); a successful
send clears it, so a flapping peer does not climb the ladder
on stale failures. Wake / network recovery resets the whole
map through the same `reset_backoff` flag Phase 1a introduced
— one mechanism, not two: the flag already existed, the state
it clears is now the backoff map. Deliberately unchanged: the
TLS server's 5 s sleep on config failure (a local config
rebuild loop, not a peer reconnect) and the 30 s `probe_all`
cadence (a poll, not a retry).

### What this does NOT cover

A Pong reply can still be delayed while the peer's sender
worker holds the connection lock for a file chunk write
(bounded by `WRITE_TIMEOUT` per envelope); sustained bulk
transfer with a wedged reader on either side is what the
3-missed threshold tolerates before dropping. Non-Pong peers
(v0.4.2 and earlier) rely on keepalive plus the 10 s recency
window for zombie detection — no drop, just an honest Offline
once their Pings stop arriving.

## Phase 2 — identity key + history privacy (Issue #5, 2026-12-07)

### Windows ACL for identity_key.pem / history.json

Unix already wrote the key 0600 (`atomic_write_mode`); Windows had
no equivalent — `%APPDATA%\MacWinSync\identity_key.pem` and
`history.json` carried the directory's inherited ACL. Both files are
now private writes (`Store::atomic_write_private`):

- Unix: mode 0600, applied to the temp file before the rename, as
  before. `history.json` now gets 0600 too.
- Windows: `core::acl::restrict_to_current_user` (windows-sys 0.61,
  already in the lockfile via arboard/tauri — no new crate
  versions) replaces the DACL with a single ACE granting the current
  user full control and marks the DACL protected, so nothing is
  inherited from `%APPDATA%`. The ACL is applied to the temp file
  *before* any secret bytes are written: the rename preserves the
  file's own security descriptor, so the destination inherits the
  restriction and the secret is never briefly world-readable.
- A failed ACL application is logged loudly (`MacWinSync: WARNING
  failed to restrict …`, via `diag`) and the write continues:
  losing the identity key or the history over an ACL quirk (e.g. a
  data dir on a FAT volume, which has no ACLs at all) would be worse
  than a loose ACL, but it must never fail silently.
- The identity cert (`identity.pem`) keeps the plain write: it is
  public by design. `paired.json` / `device.json` are unchanged.

### History privacy settings

Three new fields on `SyncSettings` (`settings.json`), all with
`serde` defaults so a pre-#5 file loads unchanged:

| setting | default | meaning |
|---|---|---|
| `history_paused` | false | recording on, as before |
| `history_filter_secrets` | **true** | do not record text that looks like a secret |
| `history_retention_hours` | 0 | never expire — the pre-#5 behaviour; set 24 for a day |

The filter default is the one intentional behaviour change in #5:
a clip that looks like a credential no longer lands in
`history.json`. Ordinary clips are unaffected, the drop is counted
in the status window (`history_secret_dropped`, plus an info log
line that never includes the content), and the filter can be turned
off. The other two defaults preserve existing behaviour exactly.

### Secret heuristic (`history::looks_like_secret`)

Pure and unit-tested; the exact rule lives in the code comments.
Short version: a pasted private-key block (`-----BEGIN …`) is
always a secret; a `http(s)://` URL never is; a known token prefix
(`sk-`, `ghp_`, `AKIA`, `xoxb-`, …) at length >= 16 is; otherwise
the clip must be a single whitespace-free token of >= 20 chars and
then counts when it is a long (>= 32 chars) high-entropy blob
(>= 4.5 bits/byte), or mixes >= 3 character classes with entropy
>= 4.0 bits/byte, or is a long hex digest (>= 32 chars, entropy
>= 3.0). Images are never scanned: the filter is text-only by
design. Known blind spots, accepted: a password inside prose, a
token inside a URL query string — those need a human, not a
heuristic.

### Expiry (`history::prune_expired`)

Retention prunes on load (startup), on every record, and
immediately when the setting changes. Expiry applies going
forward: entries already in `history.json` keep working, and old
ones are pruned, not kept forever. A corrupt `history.json` still
loads as empty (never a startup failure), and pruning never deletes
the whole file on a parse error; future-dated entries (clock skew)
are kept, never deleted on a guess.

### What this does NOT cover — OS keychain / DPAPI (explicit follow-up)

The private key still lives in `identity_key.pem`, now with a
current-user-only ACL instead of in the OS keychain (macOS
Keychain / Windows DPAPI). That move was deliberately deferred:
it cannot be verified on a Linux VM at all, and a bad migration
breaks every pairing. When it is done, the requirements are:
migrate-on-read with fallback to the existing
`identity_key.pem`, the migration must preserve the current key
bytes and keep pairing working (the property is already locked by
the `identity_generated_once_and_reused` test, which asserts
`key_pem` equality across loads), and the `.pem` must only be
removed once the keychain copy is proven readable — never before.

## Phase 2 — file transfer resume + adaptive write timeout (Issues #9/#10, 2026-12-07)

### Resume (Issue #10)

An interrupted transfer no longer restarts from 0. The receiver
keeps its temp file (`.macwinsync-tmp/<peer>-<hash>.part`) and its
received byte count in `FileEngine.incoming`, and reports the offset
in its `FileRequest` envelope (`offset` field, previously
FileChunk-only). The sender queues a transfer task for the file that
starts its chunks there (`send_file_to_peer(..., Some(resume_from))`,
clamped to the file size by the task merge; Round 2, #36 reworked the
sender to work one task per file instead of queueing one envelope per
chunk, so a resume rewinds the task rather than re-queueing envelopes);
the 60 s manifest re-send re-drives the transfer from the retained
offset, so a disconnect mid-file is a pause, not a restart.

Validation, in order:

- The receiver only offers an offset for the version the peer's
  manifest actually lists (`resume_offset` checks the stored remote
  manifest entry's hash + size against the in-progress transfer).
- The offset is clamped to the temp file's actual length on disk
  and to the file size, at `FileMeta` time and at `FileRequest`
  time — the receiver never trusts its own counter over what is
  provably on disk. A temp file longer than the counter (a failed
  append wrote part of a chunk) is truncated back to the counter
  first; a temp file that vanished restarts from 0.
- The sender clamps the peer-supplied offset to the file size, and
  the receiver re-validates every chunk's offset against its own
  counter — a peer-supplied offset can never corrupt a file.
- A `FileMeta` for a different version (different hash/size)
  restarts from 0: a resume never mixes bytes from two versions.
- A chunk at offset 0 while bytes were already received means the
  sender restarted from 0 anyway (an old peer that ignored the
  offset): the temp file is truncated and the new stream is taken
  from the start.
- A chunk with the wrong offset aborts only that chunk — the temp
  file and the transfer state are RETAINED now (previously
  `abort_incoming` deleted the temp file). Only a `FileDone`
  hash/size mismatch discards the temp file, because then the
  received bytes are proven wrong.
- Completion still requires the full SHA-256 check in
  `on_remote_done` before the atomic rename: a corrupt or partial
  temp file is never renamed into place.

Resume composes with the Phase 2 conflict logic (#4): a resumed
transfer of a diverged file still preserves the local version as a
conflict file at commit time (the check runs against the current
disk file in `on_remote_done`, unchanged).

### Adaptive write timeout + smaller chunks (Issue #9)

`WRITE_TIMEOUT` (1500 ms) is now the FLOOR of a per-envelope
adaptive timeout (`protocol::write_timeout_for`), not a fixed
value. The sender worker sets the socket timeout before each write
(`send_envelope_timed`, via a new `ReadWrite::set_write_timeout`
method on the connection trait object — the TLS stream types
implement it through their inner `TcpStream`, `ClosedStream` is a
no-op): twice the time the frame needs at the peer's measured
bandwidth plus 500 ms of slack, clamped to [1500 ms, 30 s]. Small
frames (Ping, Pong, clipboard) keep the floor, so a dead peer still
cannot hold the connection lock longer than before; a 64 KiB chunk
frame on a slow link gets up to 30 s. The bandwidth is a per-peer
EWMA in `AppState.send_bps`, updated after each successful send
(`protocol::update_send_ewma`, 0.7 old / 0.3 new, sub-millisecond
samples skipped as noise); it survives reconnects and is cleared
when a peer is unpaired.

When even the 30 s ceiling cannot deliver a 64 KiB frame, the
sender shrinks the chunk (`protocol::chunk_bytes_for`, ~1 s of
transfer per frame at the measured rate, floor 8 KiB): the receiver
accepts any chunk length, so this needs no negotiation. A count
guard keeps the whole file under ~8000 envelopes. Unmeasured or
fast peers get the full 64 KiB, exactly as before — LAN throughput
is unchanged.

The ceiling is deliberate: below ~1 KB/s sustained, even an 8 KiB
frame cannot complete inside 30 s, and the answer is resume (one
chunk per reconnect, banking progress each time), not a boundless
wait. The missed-heartbeat drop (3 unanswered Pings, ~15 s) still
catches a wedged peer before the ceiling does in practice.

## Round 2 — transfer budget + incremental receive (Issues #36/#37, 2026-12-07)

### Bounded transfer tasks + manifest paging (Issue #36)

The sender no longer queues one envelope per chunk. `send_file_to_peer`
now queues a single transfer task per file (`FileTransferRequest` ->
sender worker's per-peer task queue, cap `MAX_TASKS_PER_PEER` = 1024
tasks, metadata only), and the worker reads chunks from disk as it
sends them, within the same 256 KiB per-tick budget the bulk queue
already used. A 256 MiB file is one small task, not ~4100 envelopes:
the bulk queue can no longer drop a chunk mid-stream, memory stays
bounded however large the file or the directory is, and a connection
failure leaves the task at the head with its offset — the receiver
re-requests from what it holds and the task rewinds to that offset
(`merge_transfer_task`: same version rewinds + re-sends FileMeta, a
different version replaces the task, a new path past the cap is
dropped and re-driven by the manifest cycle). The bulk queue now
holds only file *control* envelopes (manifest pages, deletes,
requests). A task is dropped whole — never half-sent — when the file
is deleted locally (a FileDelete is already queued ahead of it) or
becomes unreadable mid-send.

A manifest over the 4 MiB single-frame limit used to fail `encode()`
as a whole and could never be sent, even after a reconnect. It is now
split into pages by exact encoded size (`protocol::paginate_manifest`,
64 bytes of headroom for seq/ts digit growth) and sent as several
FileManifest envelopes carrying the additive optional `page`/`pages`
fields; the receiver accumulates the pages in
`FileEngine::on_remote_manifest_page` and only processes the complete
manifest. A manifest that fits is sent as one plain FileManifest,
byte-identical to before. An old peer ignores the page fields and
treats each page as a full manifest, which is safe: a partial manifest
only under-syncs for that round (downloads and deletes are decided per
listed entry, and the 60 s cycle re-drives the rest). Out-of-order or
stale pages drop the accumulation; the next page 0 restarts it.

Sent vs peer-saved are now distinguished: the receiver sends a
`FileAck` (new message type, `path` + `hash` + `size` of the committed
version) after `on_remote_done` commits, and the sender tracks files
whose FileDone went out but whose ack has not arrived
(`AppState::files_awaiting_save`, counters `files_sent_total` /
`files_saved_total`, shown in the status window as "sent / saved").
An old peer parses FileAck as Unknown and ignores it; a missing ack is
never a failure, only "sent, not yet confirmed saved". FileAck is not
a file type for the paused gate — an ack is bookkeeping, not file
content.

Clipboard latency behind file traffic is measurable: the priority
queue stamps each envelope when it reaches the sender worker, and a
successful clipboard send records the wait per peer
(`AppState::clipboard_wait_ms`, last + max, shown per peer in the
status window); a paste that waited over 1 s behind file traffic is
also logged.

### Incremental frame receive (Issue #37)

The reader no longer reads frames with `read_exact`, whose local
buffers vanished on a read timeout: a timeout mid-frame discarded the
partially-read bytes, and the next call started a fresh frame at the
wrong offset. Each connection now has a `FrameReceiver`
(`transport::FrameReceiver`) holding the incremental receive buffer +
cursor, and the reader polls through `recv_envelope_buffered`, which
returns one of four distinct outcomes: `Envelope` (a complete frame),
`Idle` (nothing arrived, nothing buffered — pure idle polling),
`Incomplete` (bytes arrived but the frame is not whole yet — the
partial bytes are retained), `Closed` (clean EOF). Errors are fatal
to the connection: oversize frames, unsupported versions, too many
undecodable frames, EOF mid-frame, and a whole-frame timeout — a frame
that cannot complete within `FRAME_RECV_TIMEOUT` (60 s from its first
byte) is dropped with its partial bytes discarded. A frame already
fully buffered decodes without touching the socket, so a second frame
that arrived with the first is returned on the next poll. The old
blocking `recv_envelope` is unchanged (first-Hello path is now
buffered too, with Idle still terminal after the 60 s window; tests
still use the blocking form).

### Compatibility

No wire version bump (`v` stays 1) and no new capability bit:
the `offset` field on `FileRequest` is `#[serde(default)]`, so an
old peer ignores it and sends from 0, and the receiver's offset-0
restart rule accepts that stream — a v0.4.2 peer still completes
transfers, from 0, as before. A fresh `FileRequest` (offset 0) is
byte-identical to the pre-resume form. An old receiver never asks
for an offset, so a new sender never sends one a nonzero offset to
it.

## Round 2 — persisted baseline + root isolation (Issue #38, 2026-12-07)

### One baseline per folder

Each sync folder keeps its own persisted baseline in
`filesync-state.json`, keyed by the canonical root path string: a
versioned `FileSyncState` holding the folder's delete tombstones,
its agreement history (capped at `AGREED_HISTORY` per path), and
its resume index — one entry per in-progress incoming transfer
(peer, path, hash, size, received bytes, temp file name). The
scanner re-saves the baseline whenever the tombstones or the resume
index change (at most one small atomic write per 2 s scan tick), so
a restart resumes from a checkpoint at most one tick old; the
snapshot is taken under the engine lock, so a tombstone and its
matching resume entry are always written together.

`FileEngine::snapshot()` builds the baseline;
`FileEngine::restore()` applies one — but only for the same root
and the same version (anything else restores nothing, never on a
guess). A resume entry is re-created only when its temp file still
exists under the folder's tmp dir; `received` is clamped to the
file's actual length on disk, and the file is truncated back to it
when longer — exactly the `on_remote_meta` rule — so a stale
counter can never claim bytes that are not there, and a missing
temp file means the transfer restarts from 0 on the next manifest
cycle. Entries that fail validation (bad path, non-hex hash,
oversize, a temp name that is not a plain file name) are skipped
and counted. The startup cleanup (`cleanup_stale_parts`) takes the
restored temp names as a keep-list: a `.part` the resume index
still needs is a checkpoint, not an orphan.

The legacy `tombstones.json` (which held deletes with no folder
attached) is migrated exactly once, at the first startup after the
upgrade, into the then-current folder's baseline; the file is left
in place afterwards and never migrated again — attaching those
deletes to a different folder on a later switch would be wrong.
There is no `save_tombstones` anymore: one writer for the baseline,
or the two files would drift apart.

### Root switch isolation

Switching folders is a clean break, in three places:

- The engine: `set_root` now also clears the tombstones (the old
  doc said they survived — that was the #38 bug: a file deleted in
  the old folder stayed deleted in the new one). The caller
  snapshots the old root's baseline to disk before the switch and
  restores the new root's baseline after it, so switching back
  restores the old folder's deletes and checkpoints. The generation
  is bumped BEFORE `set_root`, not after: a scanner tick that lands
  between the bump and the switch still sees the old folder against
  the old engine (consistent), while a tick after the switch always
  resets its caches first — the reverse order would let one tick
  scan the new folder against the old folder's hash-reuse baseline
  and stamp the new files with the old files' hashes.
- The scanner: it watches a `sync_root_gen` counter and, on change,
  drops its cached manifest (the hash-reuse baseline belongs to the
  old folder — the new folder re-hashes from scratch), its
  tombstone/resume snapshots, and forces an immediate manifest
  send for the new folder instead of waiting out the 60 s cycle.
- The sender worker: on a generation change it drops every queued
  file task and every queued bulk control envelope (adjusting
  `outbox_depth`, saturating) and clears the awaiting-save set, so
  no old-folder file can be sent into the new folder. The clipboard
  queue is untouched — a paste is not folder content. A stale task
  that somehow survives is still self-healing: the receiver's hash
  check rejects wrong bytes, and the reader's `FileDone` for an
  unknown transfer is ignored because `set_root` cleared the
  incoming entry.

Cross-restart resume, corrected scope: Phase 2 (#10) kept the
resume offset in memory only, so the CHANGELOG line claiming a
restart resumed "instead of starting over" was inaccurate. With
#38 the claim is true — the resume index and the temp files it
names persist, and a restart re-creates the incoming entries from
the checkpoint (clamped to the bytes actually on disk) and resumes
from there when the peer re-sends FileMeta. What #38 does NOT do:
it does not persist outbound (sender-side) tasks — a file this
machine was sending is re-queued by the next scan/manifest cycle,
not resumed mid-file from the sender side — and it does not make
the sender remember which chunks it already sent. The receiver-side
checkpoint is what makes a restart a resume instead of a restart.

## Phase 2 — deterministic dial, Tailscale detection, interface ranking, TLS 1.3-only (Issues #12/#13/#14/#17, 2026-12-07)

### Deterministic dial tie-break + per-peer dial threads (Issue #12)

When two peers discover each other at the same moment, exactly one
of them dials: the one with the larger device id
(`transport::is_designated_dialer`, pure and tested — UUID strings
compare lexicographically, so the rule is deterministic on both
sides with no clock or randomness). The smaller peer only listens;
equal ids (a duplicated identity) never dial. `register_conn`
first-wins stays as the backstop for old peers that dial
unconditionally — a duplicate from one is dropped exactly as
before, with no redial loop (the loser backs off like any other
failed dial).

Dialling moved off the sender worker onto a per-peer thread
(`connect_and_register` runs there and reports a `DialOutcome`
over a channel; the worker never blocks on a dial). One peer's
3 s-per-address dial no longer delays other peers' clipboard:
envelopes stay queued and the worker moves on. Only a `Failed`
outcome records backoff and evicts the discovered peer (stale
address); `NotDialer` is not a failure. The 16-connection cap is
unchanged, but the reservation is now atomic: `fetch_add` first
and release on the spot when the slot is not ours, mirroring
`spawn_tls_server` — the old load-then-add could overshoot the cap
when several dialer threads raced. The reader thread still owns
the −1 on exit for both directions.

### Tailscale detection via the daemon, not interface names (Issue #13)

`tailscale_ip()` now asks the daemon first: `tailscale status
--json` (tried at `tailscale` on PATH, the macOS app bundle
`/Applications/Tailscale.app/Contents/MacOS/Tailscale`, Homebrew,
`/usr/local/bin`, and the Windows install dir), parsed by
`tailscale_ip_from_status_json` (`Self.TailscaleIPs`, first IPv4
in 100.64/10). The result is cached for 30 s — the network
watcher calls `advertise_addresses()` every 5 s and must not
spawn a process on every tick — and the run is bounded to 2 s, so
a wedged daemon cannot stall discovery. The CLI runs only when a
CGNAT-shaped address exists on some interface at all; with no
100.64/10 address anywhere, Tailscale is skipped outright.

Only when the CLI is unavailable does it fall back to the
interface-name heuristic (`pick_tailscale_ip`), and that heuristic
no longer accepts macOS `utun*`: `utun*` is the generic tunnel
interface, so a company VPN's 100.64/10 address on `utun5` used to
be misidentified as a tailnet address and broadcast to peers. Now
only an interface literally named *tailscale* qualifies. When
Tailscale is absent, discovery is unchanged (LAN-only is the
common case) — the fallback is logged, at most once per 30 s.

### Interface ranking: advertise every local IPv4 candidate (Issue #14)

`advertise_addresses()` no longer advertises only the
default-route address: it advertises every ranked local IPv4
candidate (`rank_local_ipv4`, pure and tested) plus the Tailscale
address when one exists. Order: the default-route (primary)
address first when it is not on a tunnel/virtual interface, then
other RFC1918 LAN addresses on real interfaces, then other IPv4,
then anything on a tunnel/virtual interface (VPN tunnels
`utun*`/`tun*`/`tap*`/`ppp*`/`wg*`/`*vpn*`, container/VM bridges
`docker*`/`br-*`/`veth*`/`virbr*`); a numeric tiebreak keeps the
order deterministic. Loopback, IPv6, and CGNAT never appear here —
the tailnet address comes from `tailscale_ip()`.

Effect: on a purely offline LAN (no gateway, `primary_local_ip()`
is `None`) the Wi-Fi address is still advertised; when a VPN
takes the default route the LAN address outranks the VPN address
instead of the peer dialling a dead end first. `primary_local_ip()`
survives as the ranking hint and the status display. The Phase 1
(#2) network-change re-registration is untouched:
`addresses_changed` still compares the advertised set, so an
address appearing, vanishing, or changing still triggers a
re-announce. Residual: a VPN adapter with a non-tunnel-like name
(e.g. Windows "Ethernet 2") can still outrank the LAN address
when it also holds the default route — the LAN address is still
broadcast and tried second, costing one 3 s dial timeout.

### TLS 1.3 only (Issue #17)

See the Transport & security section: every config is built with
`builder_with_protocol_versions(&[&TLS13])`, the rustls `tls12`
feature is off in both crates, and a TLS 1.2-only hello is
rejected (`SupportedVersionsExtensionRequired`, covered by a
wire-bytes unit test; a real handshake negotiates TLS 1.3, also
tested). A Hello-send failure is now logged with a TLS 1.3 hint
when the peer only speaks TLS 1.2 — before this fix that failure
was silent (the TCP connect had already succeeded, so the
handshake only runs on the first write).

### Compatibility

No wire version bump (`v` stays 1) and no new capability bit.
Mixed-version behaviour: a new peer and a v0.4.2 peer still
connect — v0.4.2 already negotiates TLS 1.3, and its
unconditional dial loses the first-wins race cleanly against a
new peer's designated dial (or wins it; either way one connection
survives). A peer that offers only TLS 1.2 (no released
MacWinSync build does) can no longer connect at all. The
advertised set is a superset of the old one, so old peers just
try more addresses in an order they already sort.

## Round 2 — release hardening (Issue #41, 2026-12-07)

The release workflow (`.github/workflows/release.yml`) used to run
with a workflow-wide `contents: write`, floating Action tags
(`actions/checkout@v4`), a floating Rust toolchain (`stable`), a
floating Tauri CLI (`--version "^2"`), and `gh release upload
--clobber` — so a re-run could silently replace a shipped installer
with a different build, and a compromised or moved Action tag could
change what the release did without any diff in this repo.

### What changed

- **Least privilege.** The workflow defaults to `contents: read`.
  Only the `publish` job gets `contents: write` (create the release,
  upload assets) plus `id-token: write` / `attestations: write` for
  build provenance. The build jobs can read the repo and nothing
  else.
- **Pinned inputs.** Every Action is pinned to a full commit SHA,
  with the tag it came from in a `# vN` comment — re-resolve the SHA
  when bumping, never float the tag. Tools are pinned too: Rust
  `1.100.1`, Tauri CLI `2.13.0` (cache keys carry the version, so a
  bump does not reuse a stale `cargo-tauri` binary). The runner
  labels stay floating on purpose: GitHub rejects the pinned
  `macos-14` label on this repo (see the comment in the workflow).
- **Immutable assets.** `gh release upload` runs without `--clobber`.
  An asset with the same name already on the release makes the step
  fail instead of silently replacing a shipped installer. To re-cut
  a tag, delete the release first; uploading a genuinely new asset
  to an existing release still works.
- **Digests + provenance.** The publish job writes `SHA256SUMS.txt`
  over exactly the files that ship and uploads it alongside them,
  then attests every asset with `actions/attest-build-provenance`
  (GitHub OIDC identity — no external certificate needed). The
  release notes record the tag and the exact commit. Verification
  steps are in `docs/RELEASE.md`.

### What this does NOT do

The installers are still **unsigned**: no Apple Developer ID or
Windows code-signing certificate is available to this repo, so
Gatekeeper / SmartScreen still warn. The digests and the attestation
prove which build a file came from; they are not a signature, and
the docs say so explicitly instead of claiming signing. What signing
needs (certificate, notarization credentials, bundle config,
rotation plan) is listed as a checklist in `docs/RELEASE.md`.

## Round 2 — cross-platform acceptance (Issue #42, 2026-12-07)

### Deterministic NIC test input

The `advertise_addresses_is_lan_first_tailscale_second` test called
the live `advertise_addresses()`, so its result depended on the test
host's NICs: a VM with no Tailscale interface exercised a different
branch than a developer's Mac, and a host with a CGNAT WAN address
yet another. The composition is now a pure function,
`advertise_addresses_from(lan, tailscale)` — ranked LAN candidates
plus the tailnet address, appended only when not already present —
and the test asserts the ordering on injected interface lists (LAN
first, tailnet second, alias deduped, CGNAT and loopback excluded),
identical on every host. `advertise_addresses()` is the same
composition over live data. The other host-dependent tests
(`local_addresses_never_includes_loopback`,
`primary_local_ip_is_ipv4_if_present`) assert properties that hold
on any host, so they stay as-is.

### File-commit errors, split three ways

`DoneDecision::Mismatch` used to cover everything `on_remote_done`
could refuse: a genuine hash/size mismatch, a disk failure (local
file unreadable, conflict preserve failed, rename failed, case
conflict), and a transfer that had simply gone stale while in
flight. The reader logged all of them as "file transfer failed
hash check", so a locked file looked like corrupt bytes. The enum
now has three distinct outcomes:

- `Mismatch` — checksum only: the received bytes failed the size
  or hash check.
- `CommitFailed { reason }` — the bytes verified but the commit to
  disk failed (unreadable local file, preserve failure, refused
  name, failed rename / directory creation). The reason travels
  with the outcome, and the reader logs it at warn level.
- `Stale` — the transfer is obsolete, not failed: the local copy
  moved on since agreement. Logged as info, never as a failure.

Two existing tests that asserted `Mismatch` for a refused name and
an unreadable file now assert `CommitFailed`; two new tests pin the
split from the other sides (corrupt bytes are still `Mismatch`, a
superseded transfer is `Stale` and leaves the local file alone).

### Status-page JS errors in CI

`node --check` proves `main.js` parses. It does not catch a runtime
error on the load path, and the render functions swallow their own
errors (the status window is best-effort), so a renamed element id
or a render branch that throws for one status shape would fail
silently at runtime. `scripts/status-smoke.mjs` loads the page in a
`node:vm` with a stubbed DOM and a fake Tauri `invoke`, drives the
real `refresh()` / `refreshLogs()` / `refreshHistory()` render path
with two status shapes (peer online, peer offline), and asserts on
what was actually rendered (device name, version, pill text, paired
rows, pairing code, history and log rows). Because `refresh()`
swallows errors, "it did not throw" proves nothing — the assertions
on rendered text are the test. It runs in CI (new
`status-js-smoke` job) and in the release workflow's `js-syntax`
job. Verified by negative test: renaming `device_name` to
`device_nam` in `main.js` fails the smoke test with exit 1.

### Acceptance records

The scenarios CI cannot run — dual-platform installer
(install/upgrade/uninstall), Mac ↔ Windows online acceptance,
network switch, sleep/wake, old-version interop, file locks — are
documented as checklists with a results table in
`docs/ACCEPTANCE.md`. They are records to fill in on real machines,
not claims of automated coverage.

## Round 2 — incremental file scan (Issue #43, 2026-12-07)

### The problem

The scanner walked the whole sync folder every 2 s. A settled
folder was cheap per file (hashes reused from the (size, mtime)
cache), but the walk itself — readdir + stat of every file — grew
with the file count even when nothing changed. And the cache had a
hole: an edit that keeps the file's size and mtime (an editor that
preserves the timestamp, a restore that re-stamps it) is invisible
to a (size, mtime) comparison, so it never synced.

### What changed

- **Event-driven fast path.** The scanner thread owns a `notify`
  watcher (inotify on Linux, FSEvents on macOS,
  ReadDirectoryChanges on Windows — all from `notify`'s default
  features) and waits on its channel with a 2 s timeout. Changed
  paths go to `scan_changed` in the core, which re-scans only those
  paths against the previous manifest and returns the full manifest,
  so `on_local_scan` diffs it exactly like a full scan's report.
  A changed file is re-hashed unconditionally — the event is the
  evidence of change, so a same-size/same-mtime edit is caught
  here. A changed directory re-scans its whole subtree (one event
  covers its children); a vanished path is confirmed against its
  parent's listing before it becomes a delete, so the #31 rule
  (uncertain, not deleted) holds on the incremental path too.
- **Full scan as the safety net, not the tick.** A full scan still
  runs every 60 s (the manifest cycle), after a wake (events may
  have been missed while asleep), on resume after a pause (paused
  ticks drain and drop their events), and whenever the watcher is
  unavailable — in that case every tick is a full scan, the pre-#43
  behaviour. A burst of more than 200 changed paths also falls
  back to a full scan instead of 200 subtree walks.
- **Forced rehash.** Every 10 minutes the full scan re-hashes
  everything (`scan_dir_with(force_rehash = true)`), which catches
  a same-size/same-mtime edit whose event was lost. That is the
  answer to the cache hole: the cache is still used on the fast
  paths, but nothing relies on it forever.
- **Benchmark harness.** `crates/macwinsync-core/examples/scan_bench.rs`
  builds a 2000-file tree and measures cold / warm / incremental /
  forced-rehash scans plus the engine diff; reference numbers are in
  `docs/PERF_BASELINE.md` (incremental ~2–3 ms vs warm full scan
  ~8–11 ms at 2000 files, 2.7–3.9×).

### What this does NOT do

- **No lost-event guarantee from the watcher alone.** The watcher
  can miss a file created in a directory it had not yet started
  watching (verified in a probe: a file created in a brand-new
  subdirectory before the watch was added produced no event). The
  60 s full reconciliation is what makes a lost event a delay, not
  a loss — the tests pin this (`lost_events_reconverge_on_full_scan`).
- **No true OS event subscription for the clipboard watcher.**
  That is still the counter-assisted poll from #15; this PR only
  covers the file scanner.
- **No per-platform numbers yet.** The baseline was measured on
  Linux (inotify). The scan code is shared, but the watcher
  backends differ; re-run the harness on macOS / Windows before
  quoting numbers for those platforms.

### Compatibility

No wire change, no TLS change. The engine sees the same
`ScanReport` shape from a different producer; `on_local_scan`,
tombstones, and the #31/#32/#38 rules are untouched. A peer
running the old build interoperates exactly as before.

## v0.7.0 development · session controls and acknowledgments

The tray and set_paused control a session-wide override. set_channel_paused
accepts clipboard or files and a paused boolean. Status exposes the raw
channel choices separately. Effective pause is the OR of the override and
the channel flag. Restart resets all three. Clipboard resume requests a
baseline before the watcher sends anything. Queued copies wait behind
the pause while heartbeat messages continue. File traffic resumes through
the existing scanner and manifest reconciliation. oversized_image_ms marks
the latest oversized PNG for a dismissible in-app warning.

After FileDone is written, track only the most recent hash per peer/path.
Only the matching FileAck consumes that entry and increments files_saved.
A delayed receipt for superseded content is ignored. Identical content
retransmissions have no unique transfer ID in the current wire format.

## v0.8.0 development · clipboard handoff

Each authenticated Hello advertises CAP_HANDOFF (0x10). Both peers have to
select each other in the current session. Each direction uses the existing
paired stream. The handoff sequence number identifies a batch. Start carries
a JSON manifest in text (relative paths, directory flags, sizes, image flag,
SHA-256 of the concatenated payload). Chunk carries a byte offset and up to
128 KiB encoded as base64 in data. End triggers validation and writes to a
new UUID folder in Inbox. Saved reports successful persistence, independently
of applying the clipboard. Rejected, Cancel, disconnect or a missing receipt
never count as saved. Retry uses the buffered snapshot and a new sequence.
Old peers get no new message types. This feature adds no listener.

One batch is buffered in memory per direction (32 MiB, 256 entries,
32 levels). Native file lists use arboard. An incoming batch only replaces
an unchanged clipboard when the OS generation is available. Automatic sending
requires an observed change after startup and excludes Inbox paths.
The receiving side keeps saved files if native clipboard application fails.

Status includes handoff byte counts and the latest active folder file per
peer and direction. Folder counts use accepted chunks and successful writes,
including resume offsets. Samples expire after 15 seconds without progress.
Overview and Files request status every 250 ms during visible transfers.
Brief transfers can complete within the normal one-second polling interval.

## Developer workflow · v0.9.0

Directory mappings live in path-mappings.json and are applied only on explicit conversion. The desktop owns peer selection and pause checks. A session-only mutual TLS endpoint on loopback accepts mws commands from the same user via cli-session.json. See [developer workflow](docs/DEVELOPER_WORKFLOW.md).
