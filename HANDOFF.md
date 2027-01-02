# Handoff

Everything a new developer or AI agent needs to continue without the earlier chat history. Rules are
in [AGENTS.md](AGENTS.md), the design is in [ARCHITECTURE.md](ARCHITECTURE.md), and intentional trade-offs are in
[DECISIONS.md](DECISIONS.md). *Last updated: 2 January 2027.*

## Current status

- **Repository:** `Straategem/skink-sync` (public, MIT). Default branch `main`; this handoff was
  prepared on branch `chore/handoff-prep`, which should be merged into `main`.
- **Version:** 0.5.0 beta (`src-tauri/tauri.conf.json`, `src-tauri/Cargo.toml`, `package.json`).
  `CHANGELOG.md` has an `[Unreleased]` section for the next release.
- **Verification:** `npm run verify` passes (clippy clean with `-D warnings`, 9 JS tests, 90 Rust
  tests with 13 live tests ignored by default, `cargo audit` and `npm audit` clean, release build OK).

### Finished and working (Windows, hand-tested)

- Sync engine: two-way, backup and mirror jobs; live file watching; schedules; filters; BLAKE3
  verification; delta copies; resume and checkpoints; version history and restore; conflicts; rename
  detection; safety brakes; preview (dry run); automatic retry; pause and resume per job.
- Connections: local folders, **SFTP, FTP, FTPS** (tested against local servers), **WebDAV, S3**
  (unit tests and local servers), **IMAP** e-mail sync and **POP3** backup (end-to-end against
  GreenMail).
- Background app: tray (colour or greyscale, syncing badge), close-to-tray, bandwidth limit, desktop
  notifications, start at login, privacy wipes.
- **Automatic updates** (`src-tauri/src/updates.rs`): check, notify, download with progress, signature
  verification, install and relaunch, outcome report, settings backup and recovery, org policy. Shown
  end to end on 2 Jan 2027 (a real 0.5.0 NSIS install updated itself to 0.5.1 from a local server;
  tampered and interrupted downloads were rejected and reported).
- CI: tests and audits on every PR; release workflow that signs update packages and publishes a
  validated `latest.json`, checksums and attestations.

### Partially built or waiting on the owner

| Item | State | Blocker |
| --- | --- | --- |
| Production update signing key | Code and CI done; `plugins.updater.pubkey` is **empty**, so installed copies say updates aren't included, and tagged releases **fail on purpose**. | The owner generates the key and sets the GitHub secrets (RELEASING.md "One-time setup"); then paste the public key into `tauri.conf.json`. |
| Google Drive / Dropbox / OneDrive | Stores and OAuth code written with unit tests; shown as **"coming soon"**. | OAuth app registrations (and Google verification); sign-in opener bug (task 3); never tested with real accounts. |
| macOS and Linux | Compile and pass unit tests in CI; **not hand-tested**. | Access to machines (TESTING.md "macOS plan" and "Linux plan"). |
| Code signing (Windows/macOS) | Plan only (TESTING.md). | Certificates and Apple developer account (cost). |
| Website donations | Stripe embedded checkout built (site repo); buttons read "Card donations open soon". | The owner sets the Stripe keys as Worker secrets. |

## Exact local setup

**Prerequisites**

- **Rust 1.94 or newer** (`rustup update stable`), **Node.js 22 or newer**, Git.
- Windows 10/11: Microsoft C++ Build Tools and WebView2 (built into Windows 11).
- macOS: Xcode Command Line Tools (`xcode-select --install`).
- Linux (Ubuntu/Debian):
  `sudo apt-get install -y libwebkit2gtk-4.1-dev libayatana-appindicator3-dev librsvg2-dev patchelf libdbus-1-dev pkg-config build-essential`
- Optional: `cargo install cargo-audit --locked` (otherwise `verify` skips that audit locally; CI
  still runs it).

**Steps**

```powershell
git clone https://github.com/Straategem/skink-sync.git
cd skink-sync
npm ci                          # installs the Tauri CLI (the only npm dependency)
$env:CARGO_TARGET_DIR = "C:\t"  # Windows only: short build path (long paths break linking)
npm run verify                  # lint → tests → audits → release build (first run ~10 min)
```

**Environment:** nothing is required. There is no `.env` loader. `.env.example` documents every
variable (sandbox folder, test servers, build-time OAuth IDs, CI signing secrets) with dummy values.

**"Database" and seed data:** there is no database. The equivalent is a settings folder of JSON files.
Create a throwaway one with demo jobs and sample files (Unicode names, nested folders, a 6 MB file for
delta copies, a filtered file):

```powershell
npm run sandbox                 # creates ./.sandbox (git-ignored); --reset to start again
npm run sandbox -- --dev        # creates it, then runs the app against it (tauri dev)
```

**Run it**

| Goal | Command |
| --- | --- |
| Interface only, demo data, no Rust build | `npm run ui` → http://127.0.0.1:5179 |
| Real app, hot reload | `npm run dev` (or `npm run sandbox -- --dev` for isolated settings) |
| Installers for this OS | `npm run build` (outputs in `src-tauri/target/release/bundle/`) |
| Fast checks while coding | `npm run verify:quick`, `npm test`, `npm run lint` |
| Live server and end-to-end suites | see TESTING.md and `.env.example` (ignored tests, run explicitly) |

## Next concrete tasks (in priority order)

### 1. Ship the first signed release (v0.5.1)
- **Owner first:** RELEASING.md "One-time setup" (generate the key, set `TAURI_SIGNING_PRIVATE_KEY`
  and `_PASSWORD`).
- **Then:** put the public key in `src-tauri/tauri.conf.json` → `plugins.updater.pubkey`; bump
  the version in `tauri.conf.json`, `src-tauri/Cargo.toml` and `package.json`; rename
  `## [Unreleased]` in `CHANGELOG.md` to `## [0.5.1] - <date>` (keep the `Type:` line); tag `v0.5.1`.
  Update the file names in the website repo (`public/download.js`, `download.html`).
- **Done when:** the release has installers for all three OSes, `latest.json` lists every platform with
  `signature`, `size` and the `skink` block, and an installed 0.5.0 from the installer offers and
  completes the update.

### 2. Replace `imap` 2 with `imap` 3 (or `async-imap` on a blocking executor)
- **Files:** `src-tauri/Cargo.toml`, `src-tauri/src/engine/store/imap.rs`,
  `src-tauri/.cargo/audit.toml` (remove the RUSTSEC-2023-0086 ignore), `engine/mail_e2e.rs`.
- **Done when:** `SKINK_MAIL_E2E=1` end-to-end tests pass against GreenMail (TESTING.md "E-mail"),
  `cargo audit` needs no lexical-core ignore, the imap-proto future-incompat warning is gone, and
  Dependabot alert #1 closes.

### 3. Make cloud-drive sign-in work before enabling those providers
- **Bug:** `connect_cloud` in `src-tauri/src/main.rs` opens the provider page with `open_link`, whose
  allowlist (`LINK_HOSTS`) only has github.com, skinksync.app and www.straategem.com, so
  `accounts.google.com`, `www.dropbox.com` and `login.microsoftonline.com` would be refused.
- **Do:** add a separate opener for sign-in URLs that allows exactly the three providers' https
  authorisation hosts (keep `open_link` unchanged), with a unit test next to
  `only_plain_https_links_to_our_own_sites_can_be_opened`. Then register the OAuth apps, build with
  the `SKINK_*` IDs (`.env.example`) and test each provider against a real test account.
- **Done when:** each provider signs in, lists, uploads, downloads and deletes in a real job, and the
  test passes. Update README and CLAUDE.md claims only after that.

### 4. Hand-test macOS and Linux; add code signing
- **Files:** TESTING.md ("macOS plan", "Linux plan", "Code signing"), `.github/workflows/release.yml`.
- **Done when:** the TESTING.md manual checklist passes on macOS (Apple silicon) and Ubuntu 24.04,
  including tray, watcher, autostart and an auto-update; signing secrets are wired into the release
  workflow and the SmartScreen and Gatekeeper warnings are gone.

### 5. Rate-limit the website's donation endpoint (separate repo)
- **Repo:** `Straategem/skinksync-site`, file `src/worker.js` (`POST /api/support`).
- **Do:** add a Cloudflare rate-limiting rule or a Workers Rate Limiting binding (for example 10
  requests/min per IP) before creating Stripe sessions.
- **Done when:** a burst of requests from one IP gets HTTP 429, and normal checkout still works.

## Known bugs, tech debt and gotchas

- **One copy at a time.** The single-instance lock is per app identifier, so a second launch (including
  `npm run dev` or a sandbox run) only brings the running Skink Sync to the front. Quit the installed
  app from the tray first. The auto-update demo used a separate identifier for this reason.
- **Windows build paths:** use a short `CARGO_TARGET_DIR`, or linking fails past 260 characters.
- **UI changes need a rebuild** of the binary (Tauri embeds `ui/`); `npm run dev` reloads, a release
  exe doesn't.
- **A copy made with plain `cargo build` can't self-update** (no installer bundle type); it says so.
  Set `SKINK_SYNC_FORCE_UPDATER=1` only for testing.
- **An interrupted update download restarts from zero** (no HTTP Range resume). Packages are ~4–15 MB,
  so this is acceptable for now.
- **Installed files can't roll back automatically** after a new version has started; reinstall the
  previous release (settings are kept, and backups are in `backups/`).
- **Encrypted SFTP keys don't work on Windows** (libssh2 with WinCNG reads only unencrypted RSA PEM).
  A clear message is shown; the fix is moving to `russh` (DECISIONS R1).
- **Timer resolution on Windows:** `sleep` under 1 ms lasts ~15 ms unless something raised the timer
  resolution, so tests must not depend on sub-millisecond sleeps (one flaky test was fixed this way).
- **CI lints with the newest stable Rust**, which can add clippy lints or deprecations that an older
  local toolchain doesn't show yet. If CI's clippy step fails but `npm run verify` passed, run
  `rustup update stable` and fix the new lint (or allow it at the call site with a reason, as done
  for `filetime::set_file_mtime`).
- **Not rustfmt-formatted** and `dead_code` is allowed (Cargo.toml `[lints]`). Don't mass-reformat.
- **`cargo build` prints a future-incompat warning for `imap-proto` 0.10.** Known; task 2 removes it.
- **`cargo audit` ignores** four advisories for a never-compiled `zbus` 4.4 (via keyring's weak feature)
  and `lexical-core` via `imap` 2. Each has its reason in `src-tauri/.cargo/audit.toml`. The compiled
  `zbus` copies are patched (5.19.3, 6.12.0): keep them at or above those versions.
- **This working copy lives in a Synology Drive folder**, so `.gitignore` excludes Synology artefacts,
  and git may need `git -c safe.directory='*' …` on the owner's PC.
- **Branches:** `main` is the only branch and `v0.5.0` the only tag and release. Open Dependabot PRs
  propose major-version bumps (notify 9, walkdir 3, sha2 0.11, hmac 0.13, base64 0.23, actions):
  each needs a build and test before merging.
- **Installers are unsigned:** SmartScreen and Gatekeeper warn on first run (task 4).
- **Cloud providers are "coming soon"** and have the sign-in opener bug above (task 3).

## ChatGPT / next-agent starter prompt

```text
You are continuing development of Skink Sync, an open-source Rust + Tauri v2 desktop file-sync app
(repo root = this folder). Before doing anything:
1. Read AGENTS.md (working rules; they override your defaults), then HANDOFF.md (status, setup,
   prioritised tasks, gotchas), ARCHITECTURE.md and DECISIONS.md. CLAUDE.md is the product brief.
2. Run `npm ci` and `npm run verify` and tell me the result before changing code (on Windows set
   CARGO_TARGET_DIR to a short path such as C:\t first).
3. Propose a short plan for HANDOFF.md task 1 (or the task I name), listing the files you will
   touch and the acceptance criteria, and wait for my go-ahead.
Rules that matter most: never risk user data (tests for every engine change), no secrets in the repo,
no telemetry, treat the UI as untrusted (validate in Rust, escape with esc()), no new polling loops,
keep the updater's signature checks, don't mass-reformat Rust files, and `npm run verify` must pass
before every commit. Don't push, tag, release or deploy unless I ask.
```
