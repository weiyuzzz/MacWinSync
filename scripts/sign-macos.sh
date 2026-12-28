#!/bin/bash
# Only the signing step receives the encrypted PKCS#12 and password.
set -euo pipefail
app=${1:?Pass the path of MacWinSync.app}
test -f "$app/Contents/Info.plist"
test "$(/usr/libexec/PlistBuddy -c 'Print :CFBundleIdentifier' "$app/Contents/Info.plist")" = com.macwinsync.app
identity='CEB3F4FC275785F507D9BC1B7B079BFEA9BE38D5'
args=()
if [[ -n "${MACOS_SIGNING_P12:-}" || -n "${GITHUB_ACTIONS:-}" ]]; then
  : "${MACOS_SIGNING_P12:?Missing fixed signing certificate}" "${MACOS_SIGNING_PASSWORD:?Missing certificate password}"
  umask 077
  scratch=$(mktemp -d "${TMPDIR:-/tmp}/mws-sign.XXXXXXXX")
  kc="$scratch/sign.keychain-db"
  original=()
  cleanup() {
    if [[ ${#original[@]} -gt 0 ]]; then
      security list-keychains -d user -s "${original[@]}" || true
    fi
    security delete-keychain "$kc" >/dev/null 2>&1 || true
    rm -f "$scratch/identity.p12" "$scratch/leaf.cer"
    rmdir "$scratch" 2>/dev/null || true
  }
  trap cleanup EXIT
  kp=$(openssl rand -hex 28)
  # codesign also checks the user's search list on headless runners.
  hosted=false
  if [[ ${GITHUB_ACTIONS:-} == true && ${RUNNER_ENVIRONMENT:-} == github-hosted ]]; then
    hosted=true
    while IFS= read -r path; do
      [[ -z "$path" ]] || original+=("$path")
    done < <(security list-keychains -d user | sed -E 's/^[[:space:]]*"//; s/"[[:space:]]*$//')
  fi
  security create-keychain -p "$kp" "$kc"
  security set-keychain-settings -lut 1800 "$kc"
  security unlock-keychain -p "$kp" "$kc"
  printf '%s' "$MACOS_SIGNING_P12" | base64 -D > "$scratch/identity.p12"
  security import "$scratch/identity.p12" -k "$kc" -P "$MACOS_SIGNING_PASSWORD" -T /usr/bin/codesign
  unset MACOS_SIGNING_P12 MACOS_SIGNING_PASSWORD
  rm -f "$scratch/identity.p12"
  security set-key-partition-list -S apple-tool:,apple:,codesign: -s -k "$kp" "$kc" >/dev/null
  security find-certificate -c 'MacWinSync Release Signing' -p "$kc" | openssl x509 -outform DER > "$scratch/leaf.cer"
  test "$(shasum -a 256 "$scratch/leaf.cer" | awk '{print $1}')" = '151c23bfbcb6ec3b38115a2a5716406cd1539281cc3a44b0e2ed1883358c2e93'
  if $hosted; then
    security list-keychains -d user -s "$kc"
    security list-keychains -d user
    security unlock-keychain -p "$kp" "$kc"
    security find-identity -p codesigning "$kc" | grep -F "$identity"
  else
    args=(--keychain "$kc")
  fi
fi
# macOS ships Bash 3.2. Avoid expanding an empty array under nounset.
codesign ${args[@]+"${args[@]}"} --force --sign "$identity" --timestamp=none "$app"
bash "$(dirname "$0")/verify-macos.sh" "$app" "${2:-}"
