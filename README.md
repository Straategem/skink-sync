# Skink Sync

Lightweight file synchronisation and backup for **Windows, macOS and Linux**, built in Rust.
It lives in the system tray / menu bar and keeps folders in step automatically — with
checksum verification, versioning and a user-chosen bandwidth limit.

## Features

| | |
|---|---|
| **Jobs** | Pair two folders; each job has its own mode, schedule, filters and rules. |
| **Two-way sync** | Changes, new files and deletions travel both ways. |
| **Backup** (one way) | Source → destination; files deleted at the source are kept. |
| **Mirror** (one way) | Destination becomes an exact copy, deletions included. |
| **Real-time monitoring** | Native file-system events (ReadDirectoryChangesW / FSEvents / inotify), debounced. |
| **Periodic & scheduled** | Every N minutes and/or daily at a set time; a catch-up run at startup. |
| **Bandwidth control** | Global limit (128 KB/s … unlimited) shared by all transfers; changes apply instantly. |
| **Integrity verification** | Every copy is re-read and compared with a BLAKE3 checksum; mismatches are retried. |
| **Sync quality check** | On demand, compares every file on both sides and reports a score plus any differences. |
| **Block-level transfer** | Large files (≥ 4 MB) are updated in place: only changed 1 MB blocks are written. |
| **Resume** | Interrupted transfers continue from the partial `.skinkpart` file. |
| **Atomic writes** | New files are written to a temporary file and renamed into place. |
| **Versioning & recovery** | Replaced/deleted files go to `.skink-versions`; keep N versions / N days; one-click restore. |
| **Conflicts** | Keep both (default), newer wins, left wins, right wins, or ask me. |
| **Filters** | Exclude/include globs, max file size, modified within N days. |
| **Safety nets** | Refuses to propagate a mass deletion when a side suddenly looks empty (unplugged drive, failed mount); unreadable folders and size-filtered files are never treated as deleted; a modification always wins over a deletion. |
| **Lightweight** | The window is destroyed when closed — in the background only the small Rust service runs. |

### Storage locations

Any folder the operating system can open: local disks, external drives, network shares / NAS
(SMB, NFS, mapped drives), and the local folders of cloud drives (OneDrive, Dropbox, Google
Drive, iCloud Drive). It also connects directly to SFTP, FTP/FTPS, WebDAV and S3-compatible servers,
syncs an **IMAP mailbox** to another e-mail address (a message is matched across servers by its
Message-ID, so nothing is copied twice), and signs in to Google Drive,
Dropbox and OneDrive (pick them in Settings → Connections or from the New job form). Secrets live
only in the system keychain.

**Cloud sign-in setup (developers):** Google Drive, Dropbox and OneDrive need your own app
registrations, passed at build time: `SKINK_GDRIVE_CLIENT_ID`, `SKINK_GDRIVE_CLIENT_SECRET`,
`SKINK_DROPBOX_APP_KEY`, `SKINK_ONEDRIVE_CLIENT_ID` (redirect `http://127.0.0.1` loopback). Google's
full-Drive scope is restricted and needs Google's verification before public release.

## How it works

Each run has the three stages described in the spec:

1. **Analyse** – both sides are scanned (size, modification time) and compared with the
   per-job record of the last synchronised state (`state/<job>.json`: size, BLAKE3 hash and the
   timestamp on each side). If only the timestamp changed, the hash decides — touched but
   identical files are not copied again.
2. **Determine** – a list of operations is built: copy left→right / right→left, delete, record,
   keep-both, or conflict.
3. **Synchronise** – deletions first, then copies, in parallel (configurable), through the
   bandwidth limiter, with verification; the record is updated as each operation completes.

Source layout:

```
src-tauri/src/
  engine/            pure Rust, no UI — unit tested
    sync.rs          analyse / plan / execute, conflicts
    transfer.rs      block-level copy, resume, verification
    throttle.rs      global token-bucket bandwidth limiter
    scan.rs filters.rs state.rs versions.rs verify.rs config.rs util.rs
  service.rs         queue, worker, watchers, scheduler, status
  main.rs            Tauri shell: tray, window, commands
ui/                  HTML/CSS/JS interface (readable source — edit this)
ui-dist/             generated, obfuscated UI embedded in the shipped build (do not edit)
scripts/build-ui.mjs obfuscates ui/ → ui-dist/ (run automatically by `npm run build`)
```

## Build

Prerequisites: [Rust](https://rustup.rs), Node.js 18+, and the
[Tauri system dependencies](https://tauri.app/start/prerequisites/) for your OS
(on Linux: `libwebkit2gtk-4.1-dev libayatana-appindicator3-dev librsvg2-dev`).

```sh
npm install
npm test            # engine unit tests
npm run dev         # run the app in development mode
npm run build       # installers in src-tauri/target/release/bundle/
```

`npm run build` produces `.msi`/`.exe` on Windows, `.dmg`/`.app` on macOS and
`.deb`/`.rpm`/`.AppImage` on Linux. Each OS builds its own installers; the included GitHub
Actions workflow (`.github/workflows/release.yml`) builds all three when you push a `v*` tag.
It runs `scripts/build-ui.mjs` first (via Tauri's `beforeBuildCommand`) to obfuscate the UI into
`ui-dist/`, which is what gets embedded — so `npm install` must have run so the obfuscator is present.

> Windows note: keep the project in a short path (e.g. `C:\dev\skink-sync`); the MSVC linker
> fails on paths longer than 260 characters.

Previewing the interface without building: serve the `ui/` folder with any static server — in a
plain browser it runs against built-in demo data.

## Licensing

Skink Sync is free, but needs a licence: people sign up (name + email) on a Creem checkout page for
a $0 product and receive a key by email. The app blocks syncing until a key is activated
(activation screen on first start; **◆ Licenced** pill in the top bar opens the licence manager).

- The app talks to `licence-proxy/` (a Cloudflare Worker), never to Creem directly — Creem’s licence
  API needs the secret API key, which must not ship in the app. Setup: `licence-proxy/README.md`.
- Re-checked online every 24 h; if the server can’t be reached the last good check is honoured
  for 7 days. Revoked / expired / disabled keys stop syncing immediately.
- Fill in before release (build-time env vars, defaults in `src-tauri/src/licence.rs`):
  `SKINK_LICENCE_API`, `SKINK_CHECKOUT_URL`, `SKINK_SUPPORT_EMAIL`.

## Branding

- Colours come from the Skink Sync logo (purple, red-orange, blue, yellow on a warm cream
  background, near-black type); they are defined once at the top of `ui/styles.css`. The
  interface always uses the light theme.
- `assets/Skink Sync_logo.png` is the original artwork. From it:
  - `ui/brand.png` — the full logo (mark + wordmark) shown in the top bar.
  - `ui/brand-mark.png` — the mark on its own, used inside the app.
  - `assets/icon-source.png` — a 1024 px square of the mark; `npm run icons` turns it into every
    app, taskbar and tray icon size in `src-tauri/icons/`.
- Keep large source files in `assets/`, not `ui/`: everything in `ui/` is built into the app.

## Where things are stored

- Settings and jobs: the folder in the `SKINK_SYNC_HOME` environment variable if set (portable
  use), otherwise the OS config folder (`%APPDATA%\app.skinksync.desktop`,
  `~/Library/Application Support/app.skinksync.desktop`, `~/.config/app.skinksync.desktop`).
- Previous versions: `.skink-versions/` inside each synchronised folder.
- Partial transfers: hidden `.<name>.skinkpart` files next to the destination.
- Connection logins (passwords, keys, cloud tokens): the system keychain only — Windows Credential
  Manager, macOS Keychain, Linux Secret Service. Never in Skink Sync's own files.

## Privacy & security

- **No telemetry, no analytics.** Skink Sync only contacts the servers and cloud services you set up,
  plus a licence check about once a day. Your file names and contents never leave your computer.
- **Logins stay in the system keychain**, not in config files.
- **Two wipes** in Settings → Privacy & security: *Forget all connection logins* clears every saved
  secret (remote jobs pause, local jobs keep running); *Erase all Skink Sync data* removes config,
  jobs, licence, state and all secrets, then restarts clean. Neither touches your actual files or the
  `.skink-versions` kept beside them.
- **Hardening:** the release binary is stripped, the embedded UI is obfuscated, and the licence
  endpoint is not stored as plain text. This deters casual inspection — it is not unbreakable, which
  is why licence validation and the Creem key live on the server, never in the app.

## Roadmap

- Live change notifications from servers and cloud services (they are checked every 1+ minutes).
- Encrypted SFTP private keys on Windows (only unencrypted PEM keys work; needs a pure-Rust SSH stack).
- IMAP sign-in via OAuth for Gmail and Outlook (today IMAP needs an app password; works with
  Fastmail, iCloud, Yahoo and self-hosted servers now).
- Code-signing for the Windows and macOS installers.
