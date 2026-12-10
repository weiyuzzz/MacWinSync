# Security policy

## Reporting a vulnerability

Use [GitHub private vulnerability reporting](https://github.com/weiyuzzz/MacWinSync/security/advisories/new) if the repository has enabled it. If that option is unavailable, contact the maintainer through their public GitHub profile to arrange a private channel; do not post exploit details, credentials, clipboard data, private keys or sensitive logs in a public issue.

Include affected versions, a description of the impact, reproduction steps and sanitized evidence. Please allow the maintainer an opportunity to investigate before publicly disclosing details.

## Supported versions

Prefer the [latest release](https://github.com/weiyuzzz/MacWinSync/releases/latest). Older releases may lack security fixes. No fixed support window or response-time commitment is currently documented.

## Security model and limits

- Pair on a trusted network using the short-lived six-digit pairing code. The initial TLS pairing uses trust on first use; subsequent sync connections authenticate pinned device certificates.
- The sync channel uses TLS 1.3. Pairing requires explicit acceptance within a 60-second window; repeated incorrect codes close the window.
- Clipboard contents, including passwords, may be transferred to paired devices while sync is on. Pause sync before copying secrets and remove devices you no longer trust.
- A synced folder is not a backup; deletions propagate.
- Current installers are unsigned. Review the release checksums and provenance information; see [release engineering](docs/RELEASE.md).

For implementation details, see [DESIGN.md](DESIGN.md) and the [changelog](CHANGELOG.md).
