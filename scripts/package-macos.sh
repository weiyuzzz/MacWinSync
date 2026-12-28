#!/bin/bash
# Package the already signed bundle. Never rebuild or re-sign it inside a DMG.
set -euo pipefail
app=${1:?Pass the signed MacWinSync.app}
out=${2:?Pass the output directory}
verify="$(dirname "$0")/verify-macos.sh"
bash "$verify" "$app" universal
version=$(/usr/libexec/PlistBuddy -c 'Print :CFBundleShortVersionString' "$app/Contents/Info.plist")
[[ "$version" =~ ^[0-9]+\.[0-9]+\.[0-9]+([+-][A-Za-z0-9.-]+)?$ ]]
mkdir -p "$out"
dmg="$out/MacWinSync_${version}_universal.dmg"
stage=$(mktemp -d "${TMPDIR:-/tmp}/mws-package.XXXXXXXX")
mounted=false
cleanup() {
  if $mounted; then hdiutil detach "$stage/mnt" || return; fi
  rm -rf "$stage"
}
trap cleanup EXIT
mkdir "$stage/image" "$stage/mnt"
ditto "$app" "$stage/image/MacWinSync.app"
ln -s /Applications "$stage/image/Applications"
hdiutil create -volname MacWinSync -srcfolder "$stage/image" -format UDZO -fs HFS+ "$dmg"
hdiutil attach -readonly -nobrowse -mountpoint "$stage/mnt" "$dmg"
mounted=true
bash "$verify" "$stage/mnt/MacWinSync.app" universal
hdiutil detach "$stage/mnt"
mounted=false
if [[ ${3:-} == updater ]]; then
  archive="$out/MacWinSync.app.tar.gz"
  COPYFILE_DISABLE=1 tar -czf "$archive" -C "$stage/image" MacWinSync.app
  mkdir "$stage/update"
  tar -xzf "$archive" -C "$stage/update"
  bash "$verify" "$stage/update/MacWinSync.app" universal
fi
