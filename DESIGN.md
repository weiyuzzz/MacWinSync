# MacWinSync — DESIGN.md (v0.3.0)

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
       └─ syncfolder — ensure ~/Documents/MacWinSync exists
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

On first run, create `~/Documents/MacWinSync` (both OSes) if missing.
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
  last-write-wins by mtime, tombstones (path -> deletion ms,
  persisted in `tombstones.json`) so a delete survives the peer
  being offline, incoming transfers land in `.macwinsync-tmp/` and
  are only renamed into place after the full SHA-256 verifies.
  Paths are validated on receipt (no `..`, no absolute paths, no
  backslashes); symlinks, `.DS_Store`/`Thumbs.db`/`desktop.ini`,
  `~$*`, `*.tmp` and the temp dir are skipped.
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
- **Tests**: 6 unit tests (path validation, ignore list, scan diff,
  manifest actions, transfer commit/abort, delete-keeps-newer) +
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

`cargo test -p macwinsync-core`: **54 unit + 3 integration** pass
(caps gating, Unknown fallback, version acceptance, heartbeat /
recency, `recv_envelope` skip-boundary both sides, v0.3.2
name-sanitization + migration, v0.3.4 WSAETIMEDOUT timeout-detection
regression). Desktop crate
is not typechecked on the Linux VM (no GTK/WebKit headers) — CI
clippy is the gate for desktop code.

## v0.3.2 — mDNS instance name + pairing/probe observability (2026-12-05)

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
  these envelope types. Trade-off: a link under ~43 KB/s can never
  deliver one 64 KiB chunk inside 1500 ms, so file sync to such a
  peer loops; fine on LAN.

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
