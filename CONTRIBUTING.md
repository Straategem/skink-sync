# Contributing to Skink Sync

Thanks for wanting to help! Skink Sync is a small, friendly codebase and every contribution
counts, from a one-line fix to a new storage backend.

## Ways to help

- **Beta test** on your own machine and [send feedback](https://github.com/Straategem/skink-sync/issues/new?template=beta_feedback.yml).
  macOS and Linux reports are especially valuable.
- **Report bugs** with steps to reproduce ([bug form](https://github.com/Straategem/skink-sync/issues/new?template=bug_report.yml)).
- **Pick up an issue.** Look for `good first issue` and `help wanted`, or ask in
  [Discussions](https://github.com/Straategem/skink-sync/discussions) before starting something big.
- **Improve the docs**: the README, these notes, or the comments in the code.

## Getting set up

Prerequisites: [Rust](https://rustup.rs) 1.94 or newer, Node.js 22+, and the
[Tauri prerequisites](https://tauri.app/start/prerequisites/) for your OS.

```sh
git clone https://github.com/Straategem/skink-sync && cd skink-sync
npm ci               # installs the Tauri CLI
npm run verify       # lint, tests, audits and a release build (run before every PR)
npm run dev          # runs the app (npm run sandbox -- --dev: with throwaway demo settings)
```

**Interface only?** You don't need Rust. `npm run ui` serves `ui/` at http://127.0.0.1:5179,
where it runs against a built-in demo backend.

**Windows:** keep the checkout in a short path (e.g. `C:\dev\skink-sync`), or set
`CARGO_TARGET_DIR` to one. The MSVC linker fails on paths over 260 characters.

The large end-to-end suite (real files, big transfers, the bandwidth limit) is ignored by default;
see [TESTING.md](TESTING.md).

## How the code is organised

| Where | What |
| --- | --- |
| `src-tauri/src/engine/` | The sync engine: pure Rust, **no Tauri or UI code**, unit-tested. `sync.rs` is the heart (analyse → plan → execute). |
| `src-tauri/src/engine/store/` | The `Store` trait and one file per backend (local, SFTP, FTP, WebDAV, S3, IMAP, Google Drive, Dropbox, OneDrive). Adding a backend means implementing `Store`. |
| `src-tauri/src/service.rs` | The background service: job queue, worker, file watchers, scheduler, retries, status. |
| `src-tauri/src/main.rs` | The Tauri shell: window, tray, and the commands the UI calls. |
| `ui/` | The interface: `index.html`, `styles.css`, `app.js`. Plain JS, no framework, no build step. |

The UI calls Tauri commands (`invoke`) and listens for a `snapshot` event; the service owns all
state and the UI is only a view.

## Conventions

- **Never risk user data.** Prefer versioning over deletion, refuse mass deletes, write through a
  temp file and rename, verify after copying. Internal files start with `.skink` or end in `.skinkpart`.
- **Engine changes come with a unit test.** Run `npm run verify` before you push.
- The full rules for contributors and AI agents are in [AGENTS.md](AGENTS.md).
- **Keep it light.** Think twice before adding a crate. There's no fixed-interval polling: idle
  CPU should stay at zero.
- **UI:** vanilla JS; colours only via the CSS variables in `styles.css`; escape any user or
  file-system text with `esc()` before inserting it as HTML; give every new Tauri command a stub
  in the demo backend at the bottom of `app.js`, so the browser preview keeps working.
- **Secrets** (passwords, keys, tokens) only ever go in the system keychain. Never in config
  files, logs or the repo.
- **Privacy:** no telemetry or analytics of any kind.
- **Style:** the Rust code is *not* rustfmt-formatted (wide lines): match the surrounding code and
  don't reformat whole files. `npm run lint` (clippy, warnings are errors) must pass. British
  spelling in user-facing text ("synchronise", "colour").
- **Commits:** a clear, imperative summary line, and a body that explains *why*.

## Sending a pull request

1. Fork, create a branch, make your change.
2. Run `npm test` (and try it in the app or the browser demo).
3. Open a pull request describing what changed and how you tested it. Small, focused PRs get
   reviewed fastest.

By contributing you agree that your contribution is licensed under the [MIT licence](LICENSE).
