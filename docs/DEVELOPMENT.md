# Development

## Build from source

### Repository layout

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
  src/index.html            status page + pairing form
  src-tauri/src/main.rs     tray menu, watcher, discovery, TLS server
.github/workflows/ci.yml    core tests (Linux) + macOS/Windows builds
```

### Prerequisites and commands

Prerequisites: Rust stable (rustup), Node.js 18+ (Tauri CLI via npx or
`cargo install tauri-cli`).

```sh
# Core only (compiles and tests on Linux, macOS and Windows)
cargo test -p macwinsync-core

# Desktop app (macOS / Windows only — see below)
cd apps/desktop
cargo tauri build
```

See [release engineering](RELEASE.md) for packaging and signing. The Windows NSIS installer is per-machine, runs as administrator, adds an inbound firewall rule for MacWinSync at installation and removes it at uninstall.

## Verification

CI builds macOS and Windows installers and checks the Rust core and status-window JavaScript. See [CI](../.github/workflows/ci.yml) and [acceptance records](ACCEPTANCE.md) for the separate real-device test matrix. A built installer or a mocked clipboard test does not establish a real-device pass.

### Basic manual smoke test

1. Pair the machines as above.
2. On the Mac, copy a sentence. On Windows, paste it into Notepad.
3. On Windows, copy a different sentence. On the Mac, paste it into Notes.
4. Copy on both at the same time: the later copy wins on both sides.
5. Tray → Pause sync: copies no longer cross over; Resume restores it.

<details>
<summary>Historical Linux development VM limitations (not current release test results)</summary>

The earlier README recorded the following limitations of its development environment:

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

</details>
