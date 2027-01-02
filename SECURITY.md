# Security policy

Skink Sync moves people's files and holds their server passwords, so security reports are taken
seriously and handled first.

## Reporting a vulnerability

**Please do not open a public issue.** Use GitHub's private reporting instead:
[Report a vulnerability](https://github.com/Straategem/skink-sync/security/advisories/new).
Include the version (Settings shows it), your OS, and steps to reproduce. You'll get a reply
within a few days, and credit in the release notes if you'd like it.

## Supported versions

Skink Sync is in beta: only the latest release gets fixes.

## How Skink Sync protects you

- **No telemetry, no accounts.** The app only talks to the servers and cloud services you add, and
  to GitHub to check for new versions (one plain HTTPS request for the public release manifest; it
  can be turned off in Settings → Updates).
- **Signed updates.** Every update package is signed with the project's updater key and verified
  against the public key built into the app, after download and again before install. The signature
  covers the version, and only newer versions are accepted (no downgrades). See RELEASING.md.
- **Secrets stay in the system keychain** (Windows Credential Manager, macOS Keychain, Secret
  Service) — never in Skink Sync's own files or logs. Settings → Privacy & security can wipe them.
- **Untrusted servers are treated as untrusted.** File names that could escape the job's folder
  (`..`, drive letters, device names, …) are refused; deletions beyond a safety limit stop the
  sync; replaced and deleted files are kept as versions; message and reply sizes are capped.
- **Encrypted transport by default** (TLS for FTPS, WebDAV, S3, IMAP and the cloud APIs; SSH for
  SFTP with the server's host key pinned on first use, which the app window can never
  change). Plain FTP and http:// are possible only
  where you choose them.
- **A locked-down interface:** a strict Content-Security-Policy, no remote code, and backend
  commands that only accept the job's own folders and links to a fixed list of sites. Job and
  connection ids are issued by the backend, never taken from the window. These guards have tests
  (`service.rs` `guard_tests`, `main.rs` `check_link`, `tests/ui-safety.test.mjs`).
- **Supply chain:** every pull request runs the tests plus `cargo audit` and `npm audit`;
  GitHub Actions are pinned to exact commits; releases come with SHA-256 checksums and a signed
  build-provenance attestation — check a download with
  `gh attestation verify <file> --repo Straategem/skink-sync`.

Installers are not code-signed yet (on the roadmap), so Windows SmartScreen and macOS
Gatekeeper warn on first launch.
