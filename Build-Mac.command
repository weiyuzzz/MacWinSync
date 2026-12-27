#!/bin/bash
# Build a native app for this Mac with Xcode Command Line Tools and Rust.
set -euo pipefail
cd "$(dirname "$0")"
export PATH="$HOME/.cargo/bin:$PATH"
if [[ "$(uname -s)" != Darwin ]]; then echo '请在 Mac 上运行。'; exit 1; fi
xcrun --show-sdk-path >/dev/null
if ! command -v cargo >/dev/null; then echo '请先安装 Rust stable 和 Cargo。https://rustup.rs'; exit 1; fi
export CARGO_TARGET_DIR="$PWD/target"
cargo build -p macwinsync-desktop --locked --release --features tauri/custom-protocol
bundle="$(mktemp -d "$PWD/target/local-app.XXXXXXXX")/MacWinSync.app"
mkdir -p "$bundle/Contents/MacOS" "$bundle/Contents/Resources"
cp target/release/macwinsync-desktop "$bundle/Contents/MacOS/MacWinSync"
cp apps/desktop/src-tauri/icons/icon.icns "$bundle/Contents/Resources/icon.icns"
info="$bundle/Contents/Info.plist"
cp apps/desktop/src-tauri/Info.plist "$info"
version=$(/usr/bin/plutil -extract version raw apps/desktop/src-tauri/tauri.conf.json)
for item in CFBundleName=MacWinSync CFBundleDisplayName=MacWinSync CFBundleIdentifier=com.macwinsync.app CFBundleExecutable=MacWinSync CFBundleIconFile=icon.icns CFBundlePackageType=APPL CFBundleShortVersionString="$version" CFBundleVersion="$version" LSMinimumSystemVersion=11.0; do
  /usr/libexec/PlistBuddy -c "Add :${item%%=*} string ${item#*=}" "$info"
done
/usr/bin/plutil -lint "$info"
/usr/bin/codesign -s - --force "$bundle"
/usr/bin/codesign --verify --strict "$bundle"
echo "$bundle"
/usr/bin/open -R "$bundle"
