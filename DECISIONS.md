# Decisions

Choices that are **intentional**. Each one has a reason, and most trade something away on purpose.
Before undoing one, add a new entry here explaining what changed. Newest first within each section.

## Product shape

| # | Decision | Why | Don't |
| --- | --- | --- | --- |
| P1 | **Open source (MIT), no accounts, no licence keys** (since v0.5). The old Creem licence system (`licence.rs`, licence proxy, activation screen) was removed and a leftover `licence.json` is deleted at start. | The owner chose reach and trust over sales. Nothing in the app is gated. | Reintroduce keys, sign-up or feature gates. |
| P2 | **Donations via Stripe only**, optional, never gating the download. A single gentle in-app prompt after 14 days, only after a clean sync (`maybeAskDonate`). | Keeps goodwill. Ko-fi was tried and dropped so the flow stays in-page. | Nag, repeat pop-ups, or add other payment services. |
| P3 | **No telemetry or analytics.** The only outbound call the app makes by itself is the update check (one GET of a public manifest, which can be switched off). | Privacy is a headline feature, and the claim must stay true. | Add crash reporting, usage stats or "phone home". |
| P4 | **Close (✕) keeps syncing in the tray**; only *Quit* stops it. The WebView is destroyed on close. | It's a background utility, and freeing the WebView keeps idle RAM at ~15–30 MB. | Keep a hidden window alive. |
| P5 | **Marketing claims only for what is measured** (CLAUDE.md §1). Mac and Linux get no performance claims until hand-tested. | Credibility. | Advertise untested providers or platforms. |

## Stack

| # | Decision | Why | Trade-off accepted |
| --- | --- | --- | --- |
| S1 | **Rust + Tauri v2**, not Electron. | A ~15 MB binary and ~30 MB idle RAM versus ~150 MB+; memory-safe engine. | System WebView differences between platforms (WebView2 / WKWebView / WebKitGTK). |
| S2 | **UI is plain HTML/CSS/JS with no framework and no build step**; Tauri embeds `ui/` as is. A demo backend in `app.js` makes it run in any browser. | Zero toolchain, tiny, easy for contributors. Previews need no Rust build. | One large `app.js`; safety relies on the `esc()` discipline (tested). |
| S3 | **Pure-Rust engine behind a `Store` trait** (`engine/store/mod.rs`); sync logic never knows which service it talks to. | New services plug in without touching sync logic; the engine is unit-testable without Tauri. | Every store must honour the same semantics (exact sizes or not: `sizes_exact`). |
| S4 | **Blocking I/O on dedicated threads** (one worker thread runs one job at a time; files inside a job run in parallel per `settings.parallel`). `ureq` (blocking, rustls) for HTTP stores. | Simple, predictable, low memory; no async runtime in the engine. | Two big jobs don't run at the same time. |
| S5 | **Event-driven scheduler, no polling loops.** File watchers (notify 8) wake the ticker; idle sleeps are long. | Near-zero idle CPU and battery drain. | Remote services can't push changes, so they are checked on a schedule (1 min to daily). |
| S6 | **BLAKE3 verification of every copy, block-level delta copies, `.skinkpart` resume, state checkpoints every ~3 s.** | Integrity is the brand ("checked, not assumed"); large files and restarts stay cheap. | Extra read after each write. |
| S7 | **Safety brakes:** a side that suddenly looks empty stops the job; deleting more than half of the synced files (at least 50) needs a one-off `allow_mass_delete`; a modified file beats a deletion. | An unplugged drive must never wipe the other side. | An occasional manual confirmation. |
| S8 | **Kept versions live in the config folder** (`versions/<job>/<side>`), never beside the user's files; old `.skink-versions` folders are migrated away. | Users didn't want a mystery folder in their Documents. | For remote destinations, versions are kept on this PC, not on the server. |
| S9 | **State is JSON files, no database.** Every config struct is `#[serde(default)]`, unknown fields are ignored, and a damaged `config.json` is set aside and the newest backup restored, never silently replaced. | Tiny, inspectable, portable (`SKINK_SYNC_HOME`), upgrade- and downgrade-safe. | No queries; files are rewritten whole (they are small). |
| S10 | **Not rustfmt-formatted; clippy with `-D warnings` plus a documented baseline** (`Cargo.toml [lints]`). | A mass reformat would bury real history; the baseline makes new warnings fail. | Match the local style by hand. |
| S11 | **No `panic = "abort"`** in the release profile. | A panic in the worker must not crash the whole background app. | Slightly larger binary. |
| S12 | **MSRV 1.94** (`rust-version`), the highest required by the current Tauri plugins. | Honest toolchain requirement. | Needs a recent stable Rust. |

## Security

| # | Decision | Why |
| --- | --- | --- |
| C1 | **The window is untrusted.** Every command validates in Rust; IDs for jobs and connections are issued by the backend; `open_folder` only opens job folders; `open_link` only opens https links to github.com, skinksync.app and www.straategem.com; capabilities are `core:default` + `notification:default` only; strict CSP with no remote scripts. | A bug or injected content in the UI can't become file-system or network access. |
| C2 | **Secrets only in the system keychain** (`keyring`); memory store under tests (`SKINK_SECRETS_MEMORY`). Two wipes in Settings. | Nothing sensitive in files, logs or backups. |
| C3 | **SFTP host keys pinned on first use** before any credentials are sent; a changed key is refused; the window can never supply or replace a pin (changing host or port re-pins). | Stops man-in-the-middle attacks on later connections. |
| C4 | **Untrusted server names** (`..`, drive letters, device names) are refused (`util::unsafe_rel`); replies are size-capped (256 MB for IMAP messages and WebDAV/S3 listings). | A hostile server can't write outside the job folder or exhaust memory. |
| C5 | **Signed auto-updates:** minisign signatures verified after download and before install, version-bound (`requireSignedVersion`), https-only endpoint, no downgrades, a validated `latest.json`; release CI fails without the signing key; the private key lives only in GitHub secrets and the owner's password manager. | A compromised download host or mirror can't push code. |
| C6 | **Supply chain:** Actions pinned by SHA, read-only workflow tokens, `cargo audit` + `npm audit` in CI and `verify`, SHA256SUMS + build-provenance attestations for releases. Ignored advisories need a written reason (`src-tauri/.cargo/audit.toml`). | Traceable, reviewable dependencies. |

## Services and protocols

| # | Decision | Why | Known cost |
| --- | --- | --- | --- |
| R1 | **SFTP via `ssh2` (libssh2).** | Mature and small. | On Windows (WinCNG) only unencrypted RSA PEM keys work. Full key support means moving to `russh` (roadmap). |
| R2 | **IMAP via `imap` 2 + native-tls**; mailboxes are folders, messages `.eml` files named by Message-ID (else a hash of date, subject and sender), indexed by UID + UIDVALIDITY; `sizes_exact()` is false. | Works today; names match POP3 backups of the same account. | `imap` 2 pulls in `lexical-core` (RUSTSEC-2023-0086, ignored with reason) and a future-incompat warning. Move to `imap` 3 (HANDOFF task). |
| R3 | **POP3 is read-only** (own client, TLS or STLS only, never sends DELE) and only allowed as the *source* of a Backup/Mirror job. | POP3 can't write; backing up must never delete mail. | None. |
| R4 | **Cloud drives (Google Drive, Dropbox, OneDrive) use OAuth 2 + PKCE with a loopback redirect**; client IDs are baked in at build time and never committed; refresh tokens go in the keychain. Shown as "coming soon" until the project's OAuth apps are registered (Google also needs a security review). | No embedded web views, no secrets in the repo. | Untested against real accounts; sign-in opener needs fixing first (HANDOFF). |
| R5 | **S3 = any S3-compatible service** via SigV4 (`store/s3.rs`), path-style optional. | One implementation covers AWS, B2, R2, Wasabi, MinIO, Synology C2. | Provider quirks are tested only against MinIO-style servers and unit vectors. |

## Release and distribution

| # | Decision | Why |
| --- | --- | --- |
| D1 | **Releases built only by CI from `vX.Y.Z` tags** that match the three version files and a CHANGELOG section; named "… beta" but **not** marked GitHub pre-release. | `releases/latest` (the updater endpoint) skips pre-releases. |
| D2 | **Installers not code-signed yet.** | Cost; signing is planned (TESTING.md "Code signing"). SmartScreen and Gatekeeper warnings are accepted for the beta. |
| D3 | **Website in its own private repo on Cloudflare Workers** (static assets + a small `/api/*` Worker for Stripe embedded checkout, HSTS and strict CSP). | Keeps the public app repo about the app; the Worker holds the Stripe secret. |
| D4 | **Org update policy file** (`policy.json`: off / notify / auto, interval, mandatory security updates installed on quit). | Lets IT departments deploy the app without being surprised by updates. |
