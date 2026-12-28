#!/bin/bash
# Check the exact publisher and the designated requirement of each slice.
set -euo pipefail
app=${1:?Pass the path of MacWinSync.app}
expected='151c23bfbcb6ec3b38115a2a5716406cd1539281cc3a44b0e2ed1883358c2e93'
requirement='identifier "com.macwinsync.app" and certificate root = H"ceb3f4fc275785f507d9bc1b7b079bfea9be38d5"'
test "$(/usr/libexec/PlistBuddy -c 'Print :CFBundleIdentifier' "$app/Contents/Info.plist")" = com.macwinsync.app
codesign --verify --strict --all-architectures --verbose=2 "$app"
scratch=$(mktemp -d "${TMPDIR:-/tmp}/mws-verify.XXXXXXXX")
trap 'rm -f "$scratch"/cert[0-9]*; rmdir "$scratch"' EXIT
exe=$(/usr/libexec/PlistBuddy -c 'Print :CFBundleExecutable' "$app/Contents/Info.plist")
archs=$(lipo -archs "$app/Contents/MacOS/$exe")
if [[ ${2:-} == universal ]]; then
  [[ " $archs " == *" arm64 "* && " $archs " == *" x86_64 "* ]] || { echo "Expected universal app" >&2; exit 1; }
fi
for arch in $archs; do
  rm -f "$scratch"/cert[0-9]*
  info=$(codesign -d --arch "$arch" -r- --extract-certificates="$scratch/cert" "$app" 2>&1)
  grep -Fx "designated => $requirement" <<< "$info"
  actual=$(shasum -a 256 "$scratch/cert0" | awk '{print $1}')
  [[ "$actual" == "$expected" ]] || { echo "Wrong MacWinSync certificate for $arch" >&2; exit 1; }
  echo "Verified MacWinSync $arch certificate SHA-256 $actual"
done
