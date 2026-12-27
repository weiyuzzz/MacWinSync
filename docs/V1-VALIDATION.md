# MacWinSync 1.0.0 verification

Base revision d1f554f on codex/input-sharing. Linux cross-build, no release publication.

| Check | Result |
| --- | --- |
| Core, locked dependencies, umask 022 | 251 unit and 5 integration tests passed. The original public certificate file mode test expects a non-private umask. |
| Desktop input tests in an isolated Rust harness | 11 passed. The harness compiled the gate, sender and auxiliary handshake with the actual core library and excluded Tauri and OS adapters. Includes 10,000 simulated wake cycles and paired TLS loopback. |
| Cargo check with tests | Windows x64 GNU and both macOS architectures passed. No native test execution. |
| Clippy with warnings denied | Core, Windows x64 GNU and Apple Silicon macOS passed. |
| UI | Node smoke tests and Chromium fixture tests passed, including Mac as controller, permission changes, screen drag, file settings and revocation. Screenshots in docs/ui/visual-tests. |
| Windows x64 portable | Cross-compiled dev profile with tauri/custom-protocol, embedded UI and WebView2Loader.dll. Unsigned. PE dependencies inspected. No Windows launch test. |
| macOS | Build-Mac.command passed Bash syntax validation. No Xcode SDK or native executable here. |
| Release gates still open | Two-device physical testing, lock/wake and mixed DPI, actual file drops and paste, 7-day endurance, installer signing and distribution. |

See [the guide](INPUT-SHARING.md) for setup and manual checks.
