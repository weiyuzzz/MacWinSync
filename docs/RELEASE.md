# Release process (MacWinSync)

How a release is cut, how to verify an installer, and what is still
missing (code signing). Round 2, Issue #41.

## How a release is cut

1. Bump the app version in `apps/desktop/src-tauri/tauri.conf.json`,
   `README.md`, `DESIGN.md`, and `CHANGELOG.md` (CI's `version-check`
   job enforces that they agree), and add the CHANGELOG entry.
2. Push a tag `vX.Y.Z` on the reviewed release commit containing the updater workflow. The `Release` workflow
   (`.github/workflows/release.yml`) builds the macOS universal `.dmg`
   and the Windows NSIS `.exe` from that exact tag, gated on the
   status-window JS syntax check, the macOS `NSBonjourServices` gate,
   and the Windows GUI-subsystem gate — and publishes them to the
   GitHub release for the tag. `workflow_dispatch` with a tag input
   builds the same way (the input tag is checked out, not the branch).
3. Nothing is built by hand. A release built from a working tree
   instead of the tag is how v0.3.4 shipped without
   `NSBonjourServices` and could not connect to a Mac.

## Online updates

The first update-capable release is 1.0.1. Install it manually on each
older device. For this branch, after review, push a matching tag from the
release commit with `git tag v1.0.1` and `git push origin v1.0.1`. For later
releases, bump the version and tag the new commit. Let Actions create the
release. Uploading only an EXE and DMG by hand leaves clients without the
manifest. Check that GitHub marks the new stable release as **Latest**.

The repository Actions secret `TAURI_SIGNING_PRIVATE_KEY` must match the
public key embedded in `tauri.conf.json`. Keep the original private key
backed up outside the checkout. To restore the secret from that backup,
use `gh secret set TAURI_SIGNING_PRIVATE_KEY < /path/to/updater.key` in Bash.
This key was generated for noninteractive signing with an empty password.
Never print it, commit it, or run a release from untrusted code. Replacing
the key would prevent existing clients from accepting the new signatures.
Ordinary development and CI builds omit the release-only
`src-tauri/updater-build.json` override and need no private key.

The workflow signs the Windows x64 NSIS installer and a universal macOS
`.app.tar.gz` for both CPU architectures. It verifies the packages, key
and signed version before writing `latest.json` for stable tags. Both
packages, their `.sig` files, the DMG and the manifest are included in
checksums and provenance. This updater signature is separate from
Apple Developer ID and Windows Authenticode.

After publishing, check
`https://github.com/weiyuzzz/MacWinSync/releases/latest/download/latest.json`
and verify that all three platform entries resolve to that tag. Test from
an older updater-enabled app on each OS. Confirm the new version, pairing,
sync directory and preferences after restart. Check cancellation before
download, denied elevation, offline retry, and a same-version check.

## Pre-releases

Use a separate branch and a matching SemVer tag such as `v0.7.0-beta.1`. Include optional release notes in `docs/releases/<tag>.md`. The workflow in the tagged commit checks the installer pair and uses `--prerelease --latest=false` for hyphenated tags. Keep the stable download link pointing at the last stable version. To retry a pre-release, run the workflow from the same tagged revision. A stable release requires a separate version change and tag after acceptance.

## What the workflow guarantees

- **Least privilege.** The workflow defaults to `contents: read`.
  Only the `publish` job gets `contents: write` (create the release,
  upload assets) plus `id-token: write` / `attestations: write`
  (build provenance). The build jobs can read the repo and nothing
  else.
- **Pinned inputs.** Every Action is pinned to a full commit SHA
  (the `# vN` comment records the tag the SHA was taken from), and
  the tools are pinned too: Rust `1.100.1`, Tauri CLI `2.13.0`.
  Bumping one is a deliberate diff in `release.yml`. The runner
  labels (`macos-latest`, `windows-latest`) intentionally stay
  floating: GitHub rejects the pinned `macos-14` label on this repo.
- **Immutable assets.** `gh release upload` runs without `--clobber`:
  re-running the workflow for a tag whose assets already exist fails
  loudly instead of silently replacing a shipped installer. To
  re-cut a tag, delete the GitHub release first (the tag itself can
  stay). Uploading a genuinely new asset to an existing release —
  e.g. after a partial earlier run — still works.
- **Traceable.** The release notes record the tag and the exact
  commit (`git rev-parse HEAD` after checking out the tag), and every
  asset ships with a SHA-256 digest and a build-provenance
  attestation (see below).

## Verifying a downloaded installer

Download the installer **and** `SHA256SUMS.txt` from the same
release, then:

```sh
sha256sum -c SHA256SUMS.txt   # macOS / Linux
# Windows (PowerShell):
#   (Get-FileHash <installer> -Algorithm SHA256).Hash
#   compared against the matching line in SHA256SUMS.txt
```

A mismatch means the download is corrupt or not the file this
release shipped — do not install it.

Build provenance — proof that the file was built by this repo's
release workflow from the tagged commit, not just uploaded by
someone with a token — is attached to the release as an attestation:

```sh
gh attestation verify <installer-file> --repo weiyuzzz/MacWinSync
```

A rebuild from the same tag and commit must produce the same
digests; if it does not, the build is not reproducible and the
difference needs investigating before the release is trusted.

## Code signing — NOT done yet

The `.dmg` and the `.exe` are **unsigned**. The digests and the
provenance attestation above prove *which* build a file came from;
they do not prove anything to the OS. What a user sees today:

- **macOS:** Gatekeeper warns (or blocks, depending on settings)
  that the app is from an unidentified developer; the user must
  right-click → Open, or remove the quarantine attribute. The app is
  not notarized.
- **Windows:** SmartScreen warns that the publisher is unknown.

What signing needs (nobody has set this up yet — this is the
checklist, not a claim that it exists):

1. **macOS — Apple Developer ID.** An Apple Developer Program
   membership, a "Developer ID Application" certificate installed as
   a CI secret, and notarization credentials (`APPLE_ID`,
   app-specific password, team ID). The Tauri bundle config then
   names the signing identity and the workflow notarizes the `.dmg`
   after building it.
2. **Windows — Authenticode.** A code-signing certificate (an EV
   certificate, or Azure Trusted Signing) available to the Windows
   build job, and the Tauri bundle config naming the certificate
   thumbprint so the NSIS installer is signed at build time.
3. **Rotation plan.** Certificates expire; the secrets and the
   bundle config must record expiry dates, and a release cut with an
   expired certificate must fail loudly instead of shipping an
   unsigned installer silently.

Until that is in place, do not describe a release as "signed".
