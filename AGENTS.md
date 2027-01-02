# AGENTS.md: rules for every AI coding agent and human contributor

This file is tool-agnostic (ChatGPT/Codex, Claude, Cursor, Copilot, or a person). It is the
**authoritative list of working rules** for this repository. Read it in full before you change
anything, then read, in this order:

1. [HANDOFF.md](HANDOFF.md): current status, local setup, next tasks, known gotchas.
2. [ARCHITECTURE.md](ARCHITECTURE.md): how the pieces fit, and the data flow.
3. [DECISIONS.md](DECISIONS.md): choices that are intentional. Don't undo them without a new decision.
4. [CLAUDE.md](CLAUDE.md): the full product brief (features, brand, colours, voice). It is named for
   one tool but applies to all of them.

If these documents and the code disagree, the code is the truth. Fix the document in the same change.

## What this is

Skink Sync is a small open-source (MIT) desktop app that keeps folders in sync in the background on
Windows, macOS and Linux. It is a **Rust + Tauri v2** app with a plain HTML/CSS/JS interface. There is
**no server, no database, no user accounts and no telemetry**. The app stores its state in JSON files
in the user's config folder. Public repo: `Straategem/skink-sync`, branch `main`.

## The one command

```powershell
npm run verify
```

It runs lint → tests → security audits → production build, and stops at the first failure
(`scripts/verify.mjs`). **It must pass before every commit.** Faster loops while working:

| Command | What it does |
| --- | --- |
| `npm run verify:quick` | lint + tests only |
| `npm test` | JS tests (`tests/`) then Rust tests |
| `npm run lint` | `cargo clippy --all-targets -- -D warnings` |
| `npm run ui` | the interface in a browser with built-in demo data (no Rust build) |
| `npm run sandbox` | throwaway settings folder with demo jobs and sample files (`.sandbox/`) |
| `npm run dev` | the real app with hot reload (`tauri dev`) |

On Windows, set `CARGO_TARGET_DIR` to a short path (for example `C:\t`). Paths longer than 260
characters break linking.

## Hard rules (never break these)

1. **Never risk user data.** The app syncs people's real files. Prefer keeping versions over deleting;
   write through a temp file and rename; verify after copying; stop instead of mass-deleting. Any change
   to `src-tauri/src/engine/` needs a unit test that shows the data stays safe.
2. **No secrets in the repo.** Passwords, keys and tokens live only in the system keychain
   (`engine/store/secrets.rs`) or in GitHub Actions secrets. Never write them to config files, logs,
   test fixtures or commits. `.env.example` lists every environment variable, with dummy values only.
3. **No telemetry, analytics, accounts or licence keys.** The app may contact only the servers the
   user configures, plus GitHub for update checks. Don't add any other network call.
4. **The window is untrusted.** Every Tauri command must validate its input in Rust. The UI can only
   open a job's own folders (`is_job_folder`) and https links to allow-listed hosts (`check_link`).
   IDs are issued by the backend, never taken from the UI. Don't widen
   `src-tauri/capabilities/default.json` or the CSP in `tauri.conf.json` without a DECISIONS.md entry.
5. **Escape everything shown as HTML.** The UI builds HTML strings, so any user, file-system or server
   text must go through `esc()` in `ui/app.js`. `modal()` titles and `toast()` messages are plain text
   (tested in `tests/ui-safety.test.mjs`).
6. **Don't reintroduce polling loops.** The background service sleeps until the file watcher or a
   schedule wakes it. Idle CPU must stay near zero and idle RAM at about 15–30 MB.
7. **Signed updates only.** Never weaken the updater (`requireSignedVersion`, pubkey, https-only
   endpoint, no downgrades), and never commit the private signing key. See RELEASING.md.
8. **Don't send e-mail, chat messages or any other message on the owner's behalf**, and don't
   publish, purchase or create accounts without the owner's explicit say-so.
9. **Marketing claims must match what is built.** README and website copy describe only tested
   features (see CLAUDE.md §1 for what has been measured).

## Coding conventions

- **Rust engine** (`src-tauri/src/engine/`): pure Rust, no Tauri or UI imports, unit-tested. Remote
  services implement the `Store` trait (`engine/store/mod.rs`); sync logic must only talk to `Store`.
- **Tauri shell** (`main.rs`) stays thin: window, tray, commands that forward to `Service` or
  `Updates`. Business logic goes in `service.rs`, `updates.rs` or the engine.
- **UI** (`ui/`): vanilla JS, **no framework and no build step**. What's in `ui/` ships as is. All
  colours come from CSS variables in `ui/styles.css` `:root`. Every new Tauri command needs a stub in
  the demo backend at the bottom of `ui/app.js`, so `npm run ui` keeps working.
- **Formatting:** the Rust code uses wide lines and is **not** rustfmt-formatted. Don't mass-reformat
  files (it buries real changes). Match the surrounding style in code you touch.
- **Lints:** clippy runs with `-D warnings`. The baseline of allowed style lints is in
  `src-tauri/Cargo.toml` `[lints]`. Don't add to it to silence a new warning; fix the code.
- **Dependencies:** keep the binary small (about 15 MB). Think twice before adding a crate or npm
  package, pin GitHub Actions by commit SHA, and keep `cargo audit` and `npm audit` clean. Record any
  ignored advisory, with its reason, in `src-tauri/.cargo/audit.toml`.
- **Settings compatibility:** every config struct uses `#[serde(default)]`, and new fields need safe
  defaults. Old settings files must keep loading (`engine/config.rs` tests). Never make a field
  required.
- **Writing style** (UI, docs, commits): plain, calm, British spelling ("synchronise", "colour",
  "licence" as a noun). Short sentences. No jargon in anything a user reads.
- **Tests:** a behaviour change ships with a test. Live-server tests are `#[ignore]` and driven by
  environment variables (see `.env.example` and TESTING.md); they never run by default.

## Git and releases

- Branch from `main`; use short imperative commit subjects with a body that explains *why*.
  `main` and `v*` tags are protected.
- Releases are built by CI from a `vX.Y.Z` tag that matches the version in `tauri.conf.json`,
  `Cargo.toml` and `package.json`, with a matching `CHANGELOG.md` section. Follow RELEASING.md exactly.
- Don't push, tag, publish a release or deploy the website unless the owner asked for it.

## Related repository

The marketing site (https://skinksync.app) is a separate **private** repo, `Straategem/skinksync-site`
(static files plus a small Cloudflare Worker for Stripe donations). Its own README covers it. Keep the
colours and claims consistent with CLAUDE.md.
