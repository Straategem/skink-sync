<p align="center">
  <img src="ui/brand.png" alt="skink sync" height="64">
</p>

<h3 align="center">Set it once. Forget it. Your folders stay in sync.</h3>

<p align="center">
  Free, open-source file sync and backup for <b>Windows, macOS and Linux</b>.<br>
  Tiny, fast and written in Rust. Every copy is checked, not assumed.
</p>

<p align="center">
  <a href="https://github.com/Straategem/skink-sync/releases"><img alt="Download the beta" src="https://img.shields.io/github/v/release/Straategem/skink-sync?include_prereleases&label=download%20beta&color=5a2dde"></a>
  <a href="LICENSE"><img alt="MIT licence" src="https://img.shields.io/badge/licence-MIT-22a565"></a>
  <img alt="Windows · macOS · Linux" src="https://img.shields.io/badge/Windows%20%C2%B7%20macOS%20%C2%B7%20Linux-0a7ff5">
  <a href="#-become-a-beta-tester"><img alt="Beta testers wanted" src="https://img.shields.io/badge/beta%20testers-wanted-fbb00a"></a>
  <a href="https://skinksync.app/donate"><img alt="Donate" src="https://img.shields.io/badge/%E2%99%A5%20donate-support%20the%20project-f53c0c"></a>
</p>

<p align="center">
  <img src="docs/screenshot.png" alt="Skink Sync: the Jobs screen" width="860">
</p>

---

> **🧪 Skink Sync is in public beta (v0.5).** It already syncs real folders every day, and it needs
> more people trying it on their own machines and setups. If you can spare ten minutes,
> [become a beta tester](#-become-a-beta-tester). If you write code, [come and help](#-contributing).

## Why Skink Sync?

Most sync tools are either heavy (a whole browser engine running in the background) or fiddly
(a config file and a prayer). Skink Sync is a small Rust app that lives in your tray, uses about
**30 MB of memory when idle**, and keeps folders in step without you thinking about it.

- 🔁 **Three ways to sync:** **Two-way** (both sides equal), **Backup** (one way, deletions at the
  source are kept safe) and **Mirror** (an exact copy, deletions included).
- ⚡ **Live:** a changed file is copied within about 2 seconds. It also catches up on anything
  that changed while it was closed, and when an unplugged drive comes back.
- ✅ **Checked, not assumed:** every copy is re-read and compared with a BLAKE3 checksum. A
  **Sync quality check** compares both sides on demand and gives you a score.
- 👀 **Preview before you sync:** see exactly what the next sync would copy, rename and delete,
  with deletions listed first, before anything is touched.
- 🕰️ **Versioning and one-click restore:** replaced and deleted files are kept (you choose how
  many and for how long), stored out of the way rather than cluttering your folders.
- 🚦 **You control the bandwidth:** Light, Balanced, Fast, Unlimited or your own KB/s, shared by
  all jobs and applied instantly. Big backups won't swamp your video calls.
- 🧩 **Big files, small changes:** block-level copies mean editing a 4 GB file rewrites only the
  changed blocks (about 2 MB in our tests). Interrupted copies resume where they stopped.
- 🔀 **Renames are moves, not re-uploads:** a renamed file is moved on the other side, confirmed
  by its content hash.
- 🛟 **Safety nets:** if one side suddenly looks empty (an unplugged drive, a failed mount),
  Skink Sync stops instead of deleting everything on the other side. A modified file always beats
  a deletion, and files that fail (for example, open in another program) are retried automatically.
- 🤝 **Conflicts handled your way:** keep both (default), newer wins, either side wins, or ask me.
- ⏯️ **Pause and resume** any job. A paused job really stays paused, even across restarts.
- 🔒 **Private by design:** no accounts, no telemetry, no analytics. Passwords and keys live only
  in your system keychain. File names and contents never leave your computer.
- 🔄 **Updates itself, when it suits you:** Skink Sync tells you when a new version is out and
  installs it now, later or when you quit. Every update is checked against its digital signature
  first. ([How it works](RELEASING.md))

### Works with

Anything your computer shows as a folder: local and external disks, network shares and NAS
drives, and the local folders of OneDrive, Dropbox, Google Drive and iCloud Drive. It also
connects directly to:

| Connection | Status |
| --- | --- |
| **SFTP**, **FTP**, **FTPS** | ✅ Built in, tested against test servers |
| **WebDAV** (Nextcloud, ownCloud, NAS boxes…) | ✅ Built in |
| **S3-compatible** (Amazon S3, Backblaze B2, Wasabi, Cloudflare R2, MinIO) | ✅ Built in |
| **IMAP e-mail** (sync a mailbox to another address, with no duplicates) | ✅ Built in |
| **POP3 e-mail backup** (download an inbox to a folder as .eml files; never changes the server) | ✅ Built in |
| **Google Drive, Dropbox, OneDrive** (direct sign-in) | 🚧 Code written; needs app registrations ([help wanted](https://github.com/Straategem/skink-sync/issues)) |

## ☕ Support the project

Skink Sync is free and open source, with no accounts, no ads and no tracking. If it saves you time
(or a lost file), a small monthly donation at **[skinksync.app/donate](https://skinksync.app/donate)**
keeps the updates and fixes coming. Pay by card, Apple Pay or Google Pay; monthly support can be
cancelled any time. There's also a ♥ **Donate** button in the app's top bar. Donating is optional
and unlocks nothing: every feature is free for everyone.

## Download

Grab the latest beta from **[Releases](https://github.com/Straategem/skink-sync/releases)**:

| OS | File |
| --- | --- |
| Windows 10/11 | `.msi` or `-setup.exe` |
| macOS (Apple silicon and Intel) | `.dmg` |
| Linux | `.AppImage`, `.deb` or `.rpm` |

> **The installers aren't code-signed yet**, so your OS will warn you the first time.
> **Windows:** click *More info → Run anyway*. **macOS:** right-click the app → *Open*, or run
> `xattr -dr com.apple.quarantine "/Applications/Skink Sync.app"`.
> Code signing is on the roadmap.

## 🧪 Become a beta tester

This is the most useful thing you can do for the project right now, and you don't need to write
any code.

1. **Install it** from [Releases](https://github.com/Straategem/skink-sync/releases) and set up a
   job with folders you *also have backed up elsewhere*. It's a beta: trust it gradually.
2. **Use it normally** for a few days: edit files, rename things, unplug a drive, put the laptop to
   sleep. Try a server connection if you have one.
3. **Tell us how it went.** Click **Beta feedback** in the app's top bar (version and OS are filled
   in for you), or [open a beta feedback issue](https://github.com/Straategem/skink-sync/issues/new?template=beta_feedback.yml).
   Found something broken? Use **Report Bug** instead.

We especially want to hear from people on **macOS and Linux**, people with **big folders**
(100k+ files) or **slow network shares**, and anyone syncing to **SFTP, WebDAV or S3**.
Questions and ideas are welcome in [Discussions](https://github.com/Straategem/skink-sync/discussions).

## 🛠 Contributing

Contributions of every size are welcome: a typo fix, a test, a new storage backend. Skink Sync is
deliberately simple to work on: a pure-Rust sync engine with unit tests, a Tauri shell, and a
plain HTML/CSS/JS interface with **no framework and no build step**.

```sh
git clone https://github.com/Straategem/skink-sync && cd skink-sync
npm ci               # Tauri CLI
npm run verify       # lint, tests, security audits and a release build: must pass before a PR
npm run sandbox      # a throwaway settings folder with demo jobs and sample files
npm run dev          # run the app
```

You can even work on the interface without Rust: `npm run ui` serves `ui/` in your browser
against built-in demo data.

**Good places to start:**

- 🍎🐧 **Test on macOS and Linux** and fix what you find: the code compiles on all three in CI,
  but most hands-on testing so far has been on Windows.
- ☁️ **Google Drive, Dropbox and OneDrive:** the stores are written; they need OAuth app
  registrations and real-account testing.
- 🔑 **Encrypted SFTP keys on Windows** (needs a pure-Rust SSH stack such as `russh`).
- 📡 **Live change notifications** from servers and cloud services (today they're polled every 1+ min).
- ✉️ **OAuth sign-in for Gmail and Outlook IMAP** (today IMAP needs an app password).
- 🔏 **Code signing** for the Windows and macOS installers.

Read **[CONTRIBUTING.md](CONTRIBUTING.md)** for how to send a pull request. For the full picture:

| Document | What it covers |
| --- | --- |
| [AGENTS.md](AGENTS.md) | Working rules for every contributor and AI coding agent. **Start here.** |
| [HANDOFF.md](HANDOFF.md) | Current status, exact local setup, the next tasks, known gotchas |
| [ARCHITECTURE.md](ARCHITECTURE.md) | System diagram, folder map, data flow, security model, release pipeline |
| [DECISIONS.md](DECISIONS.md) | Intentional technical choices and why they were made |
| [CLAUDE.md](CLAUDE.md) | The detailed product brief: features, design system, voice |
| [TESTING.md](TESTING.md) · [RELEASING.md](RELEASING.md) · [SECURITY.md](SECURITY.md) | Test plans · releases and auto-updates · reporting vulnerabilities |

## How it works

Each run has three stages:

1. **Analyse:** both sides are scanned and compared with the record of the last synchronised
   state (`state/<job>.json`: size, BLAKE3 hash and the timestamp on each side). If only a
   timestamp changed, the hash decides, so touched-but-identical files aren't copied again.
2. **Determine:** a plan is built: copy either way, rename, delete, keep both, or ask.
   Copy-plus-delete pairs that are really renames become cheap moves.
3. **Synchronise:** deletions first, then copies, in parallel, through the bandwidth limiter,
   verified by checksum, with progress checkpointed every few seconds so a restart picks up
   where it left off.

```
src-tauri/src/
  engine/            pure Rust sync engine, no UI, unit tested
    sync.rs          analyse → plan → execute, preview, conflicts, safety checks
    transfer.rs      block-level copy, resume (.skinkpart), verification
    throttle.rs      global token-bucket bandwidth limiter
    store/           Store trait: local, sftp, ftp, webdav, s3, imap, gdrive, dropbox, onedrive
    scan.rs filters.rs state.rs versions.rs verify.rs config.rs util.rs
  service.rs         queue, worker, file watchers, scheduler, retries, status
  main.rs            Tauri shell: tray, window, commands
ui/                  the interface: index.html, styles.css, app.js (edit directly)
```

## Build installers

Prerequisites: [Rust](https://rustup.rs), Node.js 18+, and the
[Tauri system dependencies](https://tauri.app/start/prerequisites/) for your OS (Linux:
`libwebkit2gtk-4.1-dev libayatana-appindicator3-dev librsvg2-dev`).

```sh
npm install
npm run build        # installers in src-tauri/target/release/bundle/
```

Each OS builds its own installers. Pushing a `v*` tag runs `.github/workflows/release.yml`,
which builds all three and publishes a beta pre-release.

> Windows: keep the project in a short path (e.g. `C:\dev\skink-sync`). The MSVC linker fails on
> paths longer than 260 characters.

**Cloud sign-in (developers):** Google Drive, Dropbox and OneDrive need your own app registrations,
passed at build time: `SKINK_GDRIVE_CLIENT_ID`, `SKINK_GDRIVE_CLIENT_SECRET`,
`SKINK_DROPBOX_APP_KEY`, `SKINK_ONEDRIVE_CLIENT_ID` (loopback redirect `http://127.0.0.1`).

## Where things are stored

- **Settings, jobs, sync state, activity and kept versions:** the OS config folder
  (`%APPDATA%\app.skinksync.desktop`, `~/Library/Application Support/app.skinksync.desktop`,
  `~/.config/app.skinksync.desktop`), or the folder in `SKINK_SYNC_HOME` for portable use.
- **Partial transfers:** hidden `.<name>.skinkpart` files next to the destination, removed when done.
- **Connection logins:** the system keychain only (Windows Credential Manager, macOS Keychain,
  Linux Secret Service). Never in Skink Sync's own files.

**Settings → Privacy & security** has two wipes: *Forget all connection logins*, and *Erase all
Skink Sync data*, which removes everything Skink Sync keeps and restarts clean. Neither touches
your own files.

## Licence

[MIT](LICENSE). Free to use, change and share.

---

<p align="center">Made with <span>♥</span> by <a href="https://github.com/Straategem">Straategem</a> · <a href="https://skinksync.app">skinksync.app</a></p>
