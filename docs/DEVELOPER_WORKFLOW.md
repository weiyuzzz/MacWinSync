# Developer workflow preview · v0.9.0

Use the desktop build from this branch. The stable v0.6.0 download does not include these features.

## Open the same checkout on both computers

In Settings → Developer tools, map `/Users/me/Projects` to `D:\Projects` on each computer. Copy a path, then press Cmd+Shift+P on Mac or Ctrl+Shift+P on Windows while the app has focus. Review the local path before copying it. Ordinary paste keeps the original text. Copying a result or restoring history may sync it to other peers under normal clipboard settings.

Mappings are local. The longest matching directory wins. The converter works on absolute paths without checking whether the destination exists. It does not move files or expand URLs, home shortcuts or network shares.

## Choose a destination

Use Cmd+K or Ctrl+K in the app to search paired devices, recent handoffs and clipboard history. Selecting a peer disables automatic file sending. Confirm the destination under Files. Copy files or a screenshot and send from the panel. Follow byte progress and save confirmation under Files.

## Use mws with a GitHub checkout

Build the CLI from this checkout with Rust installed. This preview ships the CLI as source only.

```sh
cargo install --locked --path crates/macwinsync-core --bin mws
mws path 'D:\Projects\示例 项目\README.md' --to mac
mws path '/Users/me/Projects/示例 项目/README.md' --to windows
```

Path conversion reads local settings even when the desktop is closed. For the remaining commands, enable Local CLI in Settings → Developer tools for the current session. Use the full device ID from `mws devices` matching the online peer selected in Files. These examples use a POSIX shell at the repository root.

```sh
mws status
mws devices
peer='replace-with-device-id'
git diff -- README.md | mws copy --to "$peer"
mws send README.md docs/DEVELOPER_WORKFLOW.md --to "$peer"
mws clipboard --to "$peer"
mws paste
```

- Review diffs before sending. A nonempty UTF-8 diff of up to 1 MiB goes directly to the peer without replacing the sender's clipboard. Paste prints local clipboard text.
- Send accepts files and directories. Clipboard sends copied files or an image. File handoffs use the desktop limits of 256 files and 32 MiB per batch. Queue acceptance does not confirm delivery.
- Clipboard pause blocks clipboard operations. File transfers also require the files channel to be active. Offline or mismatched recipients fail without rerouting.
- The desktop listens on loopback using session-specific mutual TLS. Processes running as your user can use the session credentials to read clipboard text and send data. Enable only for trusted local scripts and turn off when finished. Restarting leaves Local CLI off.
