# Skink Sync — shared project brief

> **Working rules for every agent (Claude, ChatGPT/Codex, IDE agents) are in [AGENTS.md](AGENTS.md).**
> Start there, then [HANDOFF.md](HANDOFF.md). This file is the product brief.

Read this before working on the app **or** the marketing website. It is the single source of truth
for what Skink Sync is, how it looks and what has been decided. Keep it current: when a decision
changes, update this file in the same change.

## 1. What the product does

Skink Sync is a lightweight desktop app that keeps folders in sync automatically, in the background,
on **Windows, macOS and Linux**.

- **Jobs** pair two locations: a folder on this computer, or a folder on a server or cloud service
  (e.g. Documents ↔ Google Drive, a NAS over SFTP, an S3 bucket, an external disk).
- Three modes: **Two-way sync** (both sides equal, deletions travel both ways), **Backup** (one way,
  deletions at the source are kept), **Mirror** (one way, exact copy including deletions).
- Runs quietly from the system tray / menu bar. **Live sync:** local folders are watched and a change
  syncs within ~2 s (at most 10 s even in folders that never go quiet, e.g. OneDrive). Servers and
  cloud services can't report changes, so they are checked on a schedule (every 1 min up to daily).
  Catches up on changes made while it was closed and when an unplugged drive comes back.
- **User-chosen bandwidth limit** for background transfers (presets Light / Balanced / Fast /
  Unlimited, or a custom KB/s value), shared by all jobs and applied instantly.
- **Integrity first:** every copy is checksum-verified (BLAKE3); a "sync quality" check compares
  both sides and gives a score.
- **Block-level (delta) copies** for large files, and interrupted copies resume. Run progress is
  checkpointed to `state/<job>.json` every ~3 s, so a restart or crash mid-run never re-transfers or
  re-hashes already-copied files — it picks up where it stopped.
- **Pause/resume per job** (tape-recorder transport on each job card: ▶ Sync now · ⏹ Stop · ▶ Resume).
  A paused job truly holds — no watcher, schedule or manual run starts it — and stays paused across
  restarts until resumed. This is the reliable "stop" for watched folders (e.g. OneDrive) that never
  go quiet, where a plain cancel would just re-trigger. There is also a global Pause in the hero/tray.
- **Versioning & recovery:** replaced/deleted files are kept (configurable count and age) and can
  be restored in one click. Version history lives in the hidden per-user data folder
  (`<config>/versions/<job>/<side>`), **never beside the user's files**; it is pruned to the limits,
  removed when a job is deleted, and migrated out of any old `.skink-versions` folder on upgrade.
  For a backup/mirror to a *remote* destination, versions are therefore kept locally on this PC.
- **Desktop notifications** for sync problems and unresolved conflicts (only — successful syncs stay
  silent). On by default; Settings → Startup has a toggle. No notification for routine catch-up.
- **Rename/move detection:** a file renamed in the same folder is a cheap move on the other side,
  not a re-transfer — confirmed by content hash, conservative (falls back to copy+delete if unsure).
- **Conflict handling:** keep both, newer wins, either side wins, or ask.
- **Filters:** name patterns, folders, file size, file age.
- **Safety:** if one side suddenly looks empty (e.g. unplugged drive) the job stops instead of
  deleting everything on the other side.
- **Small footprint:** ~11 MB executable; ~15–30 MB RAM in the background.
- **Preview (dry run):** "Preview next sync" (job menu) and a Preview button in the job editor list
  exactly what the next sync would copy, rename and delete (deletions first) without changing
  anything. Live progress; closing the dialog cancels the scan.
- **Automatic retry:** files that fail (e.g. locked by another program) or a run that fails (server
  down) are retried after 1, 5, 15 min, then hourly, until a clean run. Online-only cloud files
  never trigger retries. The Activity history is kept across restarts (`activity.json`, 300 lines).
- **Automatic updates:** checks GitHub Releases at start-up and every 24 h (configurable, or off),
  shows a dot on the version button, a one-time toast and (window closed) a desktop notification;
  download in the background with progress; install now / when quitting / later. Packages are
  minisign-signed and verified before install; no downgrades. See RELEASING.md.
- **Free and open source (MIT)**, public on GitHub, no account or licence needed. Currently
  **v0.5 BETA**; the project actively asks for beta testers and contributors.

Works with anything the OS shows as a folder (local and external disks, network shares/NAS, the
local folders of OneDrive, Dropbox, Google Drive and iCloud Drive) **and** with built-in connections:
**SFTP, FTP, FTPS, WebDAV, S3-compatible storage** (Amazon S3, Backblaze B2, Wasabi, Cloudflare R2,
MinIO), **IMAP e-mail** (sync a mailbox to another address), **POP3 e-mail backup** (read-only:
download an inbox as .eml files) and **Google Drive, Dropbox and
OneDrive** (browser sign-in). Connections are added in
Settings → Connections or straight from the New job form. Passwords, keys and sign-in tokens are
stored only in the system keychain (Windows Credential Manager / macOS Keychain / Secret Service).
Before public release the Google/Dropbox/Microsoft sign-ins need Skink Sync's own developer app
registrations (and Google's restricted-scope verification) — see README.

Marketing claims must match what is built. Measured on Windows: bandwidth limit held within ~2%;
local edits propagate in ~2–3 s; 5,000 small files in 12 s; 4 GB file edited → only ~2 MB rewritten;
idle memory ~30 MB, CPU near zero. SFTP/FTP/FTPS tested against local test servers; WebDAV/S3 have
unit tests. Cloud drives have not been tested against real accounts yet. Mac and Linux builds compile in CI but are not
yet hand-tested — say "Windows, macOS and Linux" but avoid platform-specific performance claims
for Mac/Linux.

## 2. Technology stack

| Area | Choice |
| --- | --- |
| Language | Rust (2021 edition), release profile `opt-level="s"`, LTO, stripped |
| Desktop shell | Tauri v2 (system WebView: WebView2 / WKWebView / WebKitGTK) with tray-icon |
| Plugins | tauri-plugin-dialog, -autostart, -single-instance, -notification, -updater (signed self-updates) |
| Sync engine | pure Rust: blake3, walkdir, notify 8, globset, filetime, chrono, serde |
| HTTP (WebDAV, S3, cloud APIs) | ureq 2 (blocking, rustls) |
| Remote protocols | ssh2 (SFTP), suppaftp (FTP/FTPS, rustls), imap 2 + native-tls (IMAP e-mail), own POP3 client on native-tls, keyring (system keychain) |
| UI | plain HTML/CSS/JS in `ui/` — no framework, **no build step**: Tauri embeds `ui/` as is |
| Licence | MIT (`LICENSE`); contributions accepted under MIT |
| CI | GitHub Actions (`.github/workflows/release.yml`), tauri-action, Win/macOS universal/Ubuntu |
| Repo | **public** GitHub `Straategem/skink-sync`, branch `main`; Issues (bug / beta feedback / feature forms) and Discussions |

## 3. Architecture and folder structure

```
skink-sync/
  CLAUDE.md                 this file (product brief)
  AGENTS.md                 working rules for every agent and contributor (authoritative)
  HANDOFF.md ARCHITECTURE.md DECISIONS.md   status + next tasks, design + data flow, intentional choices
  .env.example              every environment variable, dummy values (no .env loader)
  tests/                    Node tests: manifest contract, UI escaping, sandbox contract
  README.md                 the public face of the project: pitch, download, beta testers, contributing
  CONTRIBUTING.md           how to set up, conventions, sending a PR
  CHANGELOG.md              release notes; each version's section becomes the release text + in-app notes
  RELEASING.md              how releases, signing and automatic updates work; the org policy file
  scripts/updater-manifest.mjs  completes and validates latest.json (type, minimum version, notes, sizes) in CI
  scripts/verify.mjs        `npm run verify`: lint → tests → audits → release build
  scripts/sandbox.mjs       `npm run sandbox`: throwaway settings folder with demo jobs (.sandbox/)
  scripts/serve-ui.mjs      `npm run ui`: the interface with demo data, no Rust build
  LICENSE                   MIT
  docs/screenshot.png       README screenshot (taken from the browser demo, generic data)
  assets/                   source artwork (original logo, 1024px icon source) — NOT shipped
  ui/                       the app's interface — embedded as is in the app; also runs in a browser
    index.html  styles.css  app.js
    brand.png               full logo (mark + wordmark), top bar
    brand-mark.png          mark only
  src-tauri/
    src/main.rs             Tauri shell: window, tray, commands, startup, close behaviour
    src/service.rs          background service: queue, worker, watchers, scheduler, status
    src/updates.rs          automatic updates: check, notify, download, verify, install, policy
    src/engine/             pure Rust sync engine, unit-tested, no UI code
      sync.rs               analyse → plan → execute; conflicts; safety checks
      transfer.rs           block-level copy, resume (.skinkpart), verification
      throttle.rs           global token-bucket bandwidth limiter
      e2e.rs                large end-to-end suite (ignored by default; see TESTING.md)
      store/                `Store` trait: local, sftp, ftp, webdav, s3, imap (mailbox=folder,
                            message=.eml by Message-ID), gdrive, dropbox, onedrive,
                            oauth (browser sign-in), secrets (keychain). Remote paths: remote://<conn>/<path>
      scan.rs filters.rs state.rs versions.rs verify.rs config.rs util.rs
    icons/                  generated by `npm run icons` from assets/icon-source.png
    tauri.conf.json  Cargo.toml  capabilities/
  .github/workflows/        installer builds (tag v* → public beta pre-release), E2E suite
  .github/ISSUE_TEMPLATE/   bug_report / beta_feedback / feature_request forms (the app pre-fills version + os)
```

Runtime flow: the UI calls Tauri commands (`window.__TAURI__.core.invoke`) and listens for a
`snapshot` event. The service owns all state; the UI is a view. With the window closed (tray mode)
no WebView is kept in memory.

Per-user data (config dir, or `SKINK_SYNC_HOME` if set): `config.json` (settings + jobs),
`state/<job>.json` (last synced state per job), `versions/<job>/<side>/` (kept versions, hidden from
the user's own folders), `activity.json` (Activity history), `updates.json` + `updates/` (update checks; a downloaded
package waiting to install) and `backups/config-before-<version>-*.json` (settings copied before
each update, last 5). An unreadable `config.json` is never replaced with empty settings: it is kept
as `config.unreadable-<time>.json` and the newest good backup restored. Next to synced files only: transient `*.skinkpart` files
(and `.skink-versions/` from older builds, migrated away on first start).

## 4. Design system and branding

**Logo:** a white skink lizard with a blue tongue over four rounded colour blocks (purple top-left,
red-orange top-right, blue bottom-left, yellow bottom-right), with the lowercase wordmark
**"skink sync"** in near-black heavy sans. Originals in `assets/`.

**Style:** flat, colourful, editorial. Warm cream canvas, heavy black headlines with tight
letter-spacing, solid colour blocks and quarter-circle shapes, white cards with soft shadows,
pill-shaped tabs, and "offset hard shadow" hovers (`3px 3px 0 ink`). Light theme only — no dark mode.

**Colours** (defined once in `ui/styles.css` `:root`; reuse these exact values on the website):

| Token | Hex | Use |
| --- | --- | --- |
| `--cream` | `#f7f2e8` | page background |
| `--cream-2` | `#efe8da` | tracks, subtle fills |
| `--ink` | `#0a1013` | text, dark buttons, active tab |
| `--muted` | `#6b665f` | secondary text |
| `--line` | `#e6ddcc` | borders |
| `--purple` | `#5a2dde` | two-way jobs, progress, toggles |
| `--red` / `--orange` | `#f53c0c` | primary buttons (accent), errors, score ring |
| `--blue` | `#0a7ff5` | mirror jobs, info, transfer stats |
| `--yellow` | `#fbb00a` | backup jobs, highlights, "new" pills |
| `--green` | `#22a565` | success, verified |
| `--tan` | `#a8937a` | neutral tiles, disabled |
| menu bar | purple `#5a2dde` | top bar holding tabs, Report Bug / Support / Donate (red) / version pills, New job |

**Type:** system UI stack — Segoe UI Variable (Windows), SF Pro (macOS), Inter/Ubuntu/Cantarell
fallbacks. Display headings weight 800, letter-spacing about −0.04 to −0.05em. Body 14px.

**Service icons:** each connection type shows in an identical white rounded tile (same size, border,
padding): official-style Google Drive, Dropbox and OneDrive marks; simple line icons for SFTP, FTP,
FTPS, WebDAV and S3 (a bucket, not the AWS logo).

**Mode colours are meaningful:** two-way = purple, backup = yellow, mirror = blue. Keep them
consistent in marketing illustrations.

**Voice:** plain, calm, confident; British spelling ("synchronise", "licence" as noun, "colour").
Short sentences. Emphasise "set it once and forget it", integrity ("checked, not assumed"),
lightness and control over bandwidth.

## 5. Coding conventions

- Engine code in `src-tauri/src/engine/` stays pure Rust with no Tauri/UI dependencies, and every
  behaviour change gets a unit test. Run `npm run verify` before committing (lint, tests, audits,
  release build). The Rust code is not rustfmt-formatted: don't mass-reformat.
- Never risk user data: prefer versioning over deletion, refuse mass deletes, write via temp file +
  rename, verify after copy. Internal files start with `.skink` or end `.skinkpart`.
- UI: vanilla JS, no framework, no build step — what is in `ui/` is what ships. All colours via CSS variables. Escape any user or file-system text with
  `esc()` before inserting HTML. The UI must also run in a plain browser with the built-in demo
  backend (for previews), so give every new Tauri command a demo stub in app.js.
- Keep the binary small: think twice before adding a crate; no large assets in `ui/`.
- Windows builds: use a short `CARGO_TARGET_DIR` (paths over 260 chars break linking).
- Commits: clear imperative summary, body explaining why. Secrets never go in the repo.

## 6. Important decisions and constraints

- **Rust + Tauri, not Electron**, for size and memory. Window is optional; the service runs alone.
- **Close button (✕)** closes the window: it leaves the taskbar but Skink Sync keeps running in the
  tray and syncing carries on (the WebView is freed). Minimise works as normal. Only *Quit* in the
  tray menu stops syncing.
- **Open source, no licence gate (since v0.5):** MIT, public repo. Earlier private builds needed a
  free Creem licence key; that system (licence.rs, the Cloudflare licence proxy, the activation
  screen) was removed entirely, and a leftover `licence.json` is deleted on start. Don't
  reintroduce accounts or keys.
- **Report Bug** opens the bug issue form (beta testers use the beta-feedback form on GitHub; the app has no button for it since 2 Jan 2027) with version and OS pre-filled;
  **Support** opens GitHub Discussions (the website links the same page), not the Straategem site. Cloud-provider requests open the feature form.
- **Credit:** "Made with ♥ by Straategem" appears in the app (footer under the main view, linking to
  www.straategem.com, skinksync.app and the repo), on the website (also to www.straategem.com) and at the end of the README.
- **Website:** a single static page (no build step) in its own **private** repo
  `Straategem/skinksync-site`, served by Cloudflare Workers static assets (worker `skinksync-site`,
  `npx wrangler deploy`), live at **https://skinksync.app** (www redirects to it, http → https,
  HSTS + strict CSP in `public/_headers`). The workers.dev address is turned off.
  **BETA** tag beside the logo (site nav and the app top bar) while in beta. Pages: `/` (home), `/donate` (the support form on its own; donate.html shares download.js) and `/download` (download.html + download.js: pick an OS file from the
  GitHub release, with an optional monthly/one-off support form shown first; a "No thanks,
  just download" link is always there, because donating must never gate the download). Support
  is paid in the page via **Stripe embedded checkout**: `src/worker.js` (runs only for `/api/*`)
  creates the Checkout Session; Stripe.js loads only when someone chooses to pay; card data never
  reaches the Worker. Until the Stripe secrets are set the API returns 503 and the donate buttons
  show "Card donations open soon" (the download always works). Only `/download` and `/donate` have a CSP that allows Stripe. Setup steps: the site repo README.
  No tracking. Bump the release tag/file
  names in download.js and download.html on each release. Feature and "works with" icons are inline
  SVG (the service icons are copied from `ui/app.js`).
- **Donations:** a red ♥ **Donate** pill in the top bar, the README badge/section and
  `.github/FUNDING.yml` (GitHub Sponsor button) all point to **https://skinksync.app/donate** (Stripe
  embedded checkout, AUD, monthly or one-off). **Stripe only — no Ko-fi or other service.** Until
  the Stripe keys are set, the donate buttons read "Card donations open soon" (disabled). The app also shows one friendly, dismissible "Enjoying Skink
  Sync?" prompt after 14 days of use, only after a clean sync and never during a problem
  (`maybeAskDonate` in app.js, state in localStorage `skink.donate`; "Maybe later" = ask again in
  60 days). Keep it that gentle: no nagging, no repeated pop-ups, nothing gated.
  The website download page takes support in-page through Stripe (see Website above).
  Donations are optional and unlock nothing in the app.
- **Privacy:** no telemetry or analytics of any kind; the app only contacts the servers/cloud the
  user configures, plus one GET of the public GitHub release manifest per update check (can be
  turned off in Settings → Updates; an org policy can turn it off for everyone). File names and contents never leave the computer. Secrets live
  only in the system keychain. Settings → Privacy & security offers two wipes, both backed by Rust
  commands (`forget_logins`, `erase_all_data`): **Forget all connection logins** (removes every
  keychain secret + connection; remote jobs are disabled, local jobs keep running) and **Erase all
  Skink Sync data** (config, jobs, state, activity, kept version history + all secrets — all Skink
  Sync's own data — then the app quits to restart clean; the user's own files are never touched).
- **Release build:** stripped + LTO (no `panic=abort` on purpose — it would turn a worker panic
  into a full crash of the background app). No obfuscation: the code is public.
- **Version label:** "v0.5 BETA" (derived from the package version); the pill is also the update
  indicator and opens the update panel. Releases are built by CI from a `v*` tag matching the version,
  named "… beta" but **not** marked GitHub pre-release (the updater reads `releases/latest`); notes come
  from CHANGELOG.md. Older (1.0.0 private draft) releases were deleted.
- **Updates:** Tauri updater plugin, `requireSignedVersion: true`, endpoint
  `https://github.com/Straategem/skink-sync/releases/latest/download/latest.json`. The private
  signing key exists only in the repo secrets `TAURI_SIGNING_PRIVATE_KEY`(+`_PASSWORD`) and the
  owner's password manager; the public key is `plugins.updater.pubkey` in tauri.conf.json. Release
  CI fails without the key (so no release ships that users can't receive). Before installing: settings
  backup, pending marker (outcome reported next start), running sync stopped at a safe point. Only
  installer-made copies self-update. Org policy file (`policy.json`, see RELEASING.md) can force or
  disable updates and make security updates mandatory (installed on quit, never mid-work).
- **SFTP host-key pinning:** a server's host key is recorded (trust on first use; fetching it sends
  no credentials) before Skink Sync ever signs in; a connection with no recorded key is refused,
  and a changed key is refused. Stored in the connection's `host_key` option.
- **Security model (keep it):** names from servers that could escape the job folder are refused
  (`util::unsafe_rel`, checked in `scan`; `abs` can never leave the root); a sync deleting more
  than half of the synced files (at least 50) stops unless the job's one-off `allow_mass_delete` is
  set; IMAP messages and WebDAV/S3 listing replies are capped at 256 MB; UI commands only accept
  existing job ids, job folders (`open_folder`) and https links to github.com, www.straategem.com and
  skinksync.app (`open_link`). See SECURITY.md. CI (`ci.yml`) runs tests + `cargo audit`
  (policy: `src-tauri/.cargo/audit.toml`) + `npm audit` on every PR; actions are pinned by SHA;
  releases get SHA256SUMS + build-provenance attestations; main and `v*` tags are protected.
- **E-mail (IMAP):** mailboxes are indexed by UID + UIDVALIDITY; exact sizes come from the message
  bytes (`Store::sizes_exact()` is false for IMAP, so comparisons use dates/hashes, not listed
  sizes). Tested end to end against GreenMail (`engine/mail_e2e.rs`, see TESTING.md).
- **E-mail (POP3, `store/pop3.rs`):** read-only and always encrypted (TLS, or STLS on port 110; no
  plaintext). Only allowed as the Source of a Backup/Mirror job (`save_job`). Messages appear as
  `INBOX/<id>.eml` with the same names IMAP uses (Message-ID, else a hash of the Date header's
  timestamp, subject and sender), so POP3 and IMAP backups of one account match. Never sends
  DELE. A new session per listing (a POP3 session sees a snapshot of the mailbox).
- **Micro footprint:** the background scheduler sleeps for seconds when idle and is woken instantly
  by the file watcher (no fixed polling); idle CPU is effectively zero and idle RAM ~15–30 MB. Keep
  it this way — don't reintroduce fixed-interval polling loops.
- **Not built yet / roadmap:** live change notifications from servers/cloud (they are polled);
  encrypted SFTP private keys on Windows (libssh2 + WinCNG reads only unencrypted RSA PEM — full
  support needs a pure-Rust SSH stack such as `russh`, a deliberate follow-up); code signing for
  Windows/macOS installers.
- Installers are unsigned for now: Windows SmartScreen and macOS Gatekeeper will warn.
