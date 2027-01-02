# Testing Skink Sync

Three layers, cheapest first. Run all three on every system before a release.

| Layer | What it proves | Time | Where |
| --- | --- | --- | --- |
| 1. Unit tests | Sync logic, preview, retries, keychain, stores | ~5 s | `cargo test --release` |
| 2. End-to-end suite | The real engine on real disks with realistic data | 5–15 min | `cargo test --release e2e -- --ignored` |
| 3. Manual checklist | The app itself: window, tray, watcher, settings, links | ~45 min | By hand, below |

Always use throwaway folders. Never point a new build at real files first.

---

## 1 + 2. Automated tests

From `src-tauri/`:

```sh
cargo test --release                     # unit tests (always)

# end-to-end suite: two scratch folders, ideally on two different drives
SKINK_E2E_A=/path/one SKINK_E2E_B=/path/two SKINK_E2E_BIG_GB=4 \
  cargo test --release e2e -- --ignored --test-threads=1 --nocapture
```

On Windows PowerShell:

```powershell
$env:SKINK_E2E_A='C:\SkinkTest'; $env:SKINK_E2E_B='D:\SkinkTest'; $env:SKINK_E2E_BIG_GB='4'
cargo test --release e2e -- --ignored --test-threads=1 --nocapture
```

What the suite covers (`src-tauri/src/engine/e2e.rs`):

| Test | Scenario |
| --- | --- |
| `e2e_many_small_files` | 5,000 files (0 B–64 KB) in 50 nested folders, both directions; second run copies nothing; integrity 100% |
| `e2e_names` | 190-character names, paths over 260 characters, accents, Japanese, Greek, Cyrillic, emoji, spaces, punctuation, dotfiles, no extension; rename and edit on the other side |
| `e2e_media` | 40 real PNGs, 30 × 25 MB RAW photos, 4 × 300 MB clips, one multi-GB video; backup keeps deleted files |
| `e2e_large_file_delta` | Multi-GB file edited in two places: only ~1 MB written; old version kept |
| `e2e_resume_after_interrupt` | 1 GB copy stopped half way; no half file under the real name; next run resumes |
| `e2e_bandwidth_limit` | 120 MB at a 20 MB/s limit stays within the limit |
| `e2e_conflicts` | Keep both, Newer wins (older kept as a version), Ask (nothing changes until resolved) |
| `e2e_deletes_versions_and_safety` | File and folder deletes both ways, restore a version, mass-delete guard |
| `e2e_locked_readonly_and_changing` | File locked by another program, read-only destination, a log growing during the copy |
| `e2e_edges_and_mirror` | Sizes at block boundaries, 0-byte files, mirror removes extras, files shrinking and growing |

The suite needs about 3 × `SKINK_E2E_BIG_GB` + 4 GB free on each drive and deletes its files when it finishes.

### Run it on all three systems from GitHub

The **E2E tests** workflow (`.github/workflows/e2e.yml`) runs the unit tests and the end-to-end suite on Windows, macOS and Ubuntu. It only runs when started by hand (Actions → E2E tests → Run workflow), because macOS minutes count 10× against the free allowance. One run uses roughly 60–90 minutes of allowance.

---

## 3. Manual checklist (every system)

Make two empty folders, `A` and `B`.

**Top bar**
- [ ] The app opens straight to Jobs (no sign-up or licence screen) and syncs.
- [ ] **Report Bug** and **Beta feedback** open the GitHub issue form with version and OS filled in; **Support** opens Discussions.

**Syncing**
- [ ] Two-way: add, edit, delete a file in A, then in B. The other side matches within ~3 s.
- [ ] Copy a folder of photos and a video into A. Everything arrives; **Check sync quality** shows 100%.
- [ ] Edit the same file on both sides before it syncs. A conflict appears; nothing is lost.
- [ ] Backup job: delete in A, file stays in B. Mirror job: a stray file in B is removed.
- [ ] Restore an old version from the job's ⋯ menu.
- [ ] **Preview next sync** lists the right copies/deletions and changes nothing; closing it mid-scan stops the scan.
- [ ] Open a file in A in Excel (locks it), sync: the card shows the problem and “retrying automatically in 1 min”; close Excel and it syncs on the retry.
- [ ] **Versions are hidden:** after a replace/delete with versioning on, **no `.skink-versions`
      folder appears in A or B** — versions live in the app's data folder. Deleting the job removes them.
- [ ] **Upgrade migration:** if the folder had a `.skink-versions` from an older build, it is moved
      into the app's data folder and gone from A/B after the first start.
- [ ] **Rename:** rename a large file inside a folder in A. B shows it renamed; the activity log says
      "renamed" and the bytes-sent figure is ~0 (no re-transfer).
- [ ] Copy a 2 GB file with the limit at 1 MB/s. The system's network/disk monitor shows ~1 MB/s.
- [ ] Rename B while syncing. The job stops with an error; **nothing is deleted in A**.
- [ ] Quit, change files in A, start again. It catches up.

**Remote connections** (local test servers: see `src-tauri/src/engine/store/*.rs` test notes)
- [ ] Add an SFTP, FTP/FTPS, WebDAV and S3 connection; **Test connection** says Connected.
- [ ] Browse folders, create a folder, pick it for a job, sync both ways.
- [ ] Passwords are not in `config.json` (they live in the system keychain).
- [ ] **SFTP host key is pinned:** a saved SFTP connection has a `host_key` in its options. Point it
      at a server presenting a different key (or regenerate the test server's key) → sign-in is
      refused with a "identity has changed" message, and no password is sent.

**App**
- [ ] First open: the whole page is visible without scrolling the window.
- [ ] ✕ closes the window to the tray; the taskbar/dock entry goes; tray **Open** brings it back.
- [ ] Launching a second copy brings the first window forward instead.
- [ ] Launch at login works after a restart.
- [ ] Report Bug and Support open the email app.
- [ ] **Notifications:** a sync error or an unresolved conflict raises a desktop notification; a
      normal successful sync is silent; turning off Settings → **Desktop notifications** stops them.
- [ ] Idle memory stays under ~40 MB with the window closed.
- [ ] **Micro footprint:** with everything in sync and the window closed, idle CPU is ~0% over a
      minute (Task Manager / Activity Monitor), and a change in a watched folder still syncs within
      a few seconds (the scheduler wakes on the change, it is not polling).

---

## Linux plan

Test on the two families people actually use, in VMware (free for personal use):

| VM | Package | Desktop | Why |
| --- | --- | --- | --- |
| Ubuntu 24.04 LTS | `.deb` | GNOME | Most common desktop Linux |
| Fedora 41 Workstation | `.rpm` | GNOME | RPM family, newer libraries |
| Linux Mint 22 (optional) | `.AppImage` | Cinnamon | Tray works out of the box; tests the AppImage |

Steps:
1. Install the VM; give it 4 GB RAM and a second 40 GB virtual disk mounted at `/mnt/b` (so A and B are on different disks).
2. Install the package from the draft GitHub release (`sudo apt install ./Skink.Sync_*.deb` or `sudo dnf install ./Skink.Sync-*.rpm`).
3. Run the end-to-end suite in the VM: install Rust (`curl https://sh.rustup.rs -sSf | sh`), clone the repo, and run with `SKINK_E2E_A=~/skinktest SKINK_E2E_B=/mnt/b/skinktest`.
4. Run the manual checklist.

Linux-specific things to watch:
- **Tray icon on GNOME:** GNOME hides tray icons unless the *AppIndicator and KStatusNotifierItem Support* extension is on (Ubuntu has it on; Fedora needs it installed). Without it, ✕ must not leave the app unreachable: relaunching must bring the window back.
- **Keychain:** passwords go to the Secret Service (GNOME Keyring / KWallet). On a desktop without one, saving a connection must show a clear error, not lose the password.
- **File watching limit:** a folder with more than ~65,000 subfolders can exceed `fs.inotify.max_user_watches`. Syncing must still work through the periodic check.
- **Case-sensitive names:** `Report.txt` and `report.txt` can both exist on Linux but not on Windows/macOS. Sync one such pair to an NTFS/exFAT USB drive and check it reports a conflict instead of overwriting.
- **Permissions:** a file B can't write to (`chmod 444`, owned by root) is reported as an error, not a crash.
- **Launch at login:** creates `~/.config/autostart/skink-sync.desktop`.

## macOS plan

A Mac can't run in a virtual machine on a PC, so use one of:

| Option | Cost | Good for |
| --- | --- | --- |
| The **E2E tests** GitHub workflow | Free allowance | The automated suite on a real Mac (Apple Silicon) |
| A friend's or a beta tester's Mac | Free | The manual checklist |
| Rent a cloud Mac (e.g. MacinCloud, Scaleway Mac mini) by the hour | ~$1/hour | Full manual testing over remote desktop |

Steps:
1. Run the **E2E tests** workflow; check the macOS job passes.
2. On a real Mac, open the `.dmg`, drag Skink Sync to Applications, then **right-click → Open** the first time (the build isn't notarised yet).
3. Run the manual checklist, ideally on both an Apple Silicon and an Intel Mac (the `.dmg` is universal).

macOS-specific things to watch:
- **Gatekeeper:** until the app is signed and notarised, macOS says it "can't be opened". Signing needs an Apple Developer account ($99/year).
- **Folder permissions:** the first sync of Desktop, Documents, Downloads or an external drive triggers a macOS permission prompt. Denying it must give a clear error.
- **Keychain prompt:** macOS may ask to allow Skink Sync to use the keychain; **Always Allow** must stick across restarts.
- **Unicode names:** macOS stores some accented names in a different form (NFD). Sync `Café.txt` from a Mac to Windows and back; it must not create a duplicate or loop.
- **Menu bar:** the tray icon sits in the menu bar; ✕ hides the Dock icon; the app keeps running.
- **iCloud "Optimise Mac Storage":** files that are only in iCloud (not downloaded) must not be copied as empty files.
- **Sleep:** close the lid mid-sync, reopen; the copy resumes.

---

## Code signing (when ready)

Installers are unsigned today, so Windows SmartScreen and macOS Gatekeeper warn. The release
workflow is already wired to sign automatically once the certificates exist — until then nothing
changes.

**macOS** (needs an Apple Developer account, $99/year): add these repository secrets (Settings →
Secrets and variables → Actions). `tauri-action` picks them up and signs + notarises the `.dmg`:

| Secret | What |
| --- | --- |
| `APPLE_CERTIFICATE` | base64 of the "Developer ID Application" `.p12` |
| `APPLE_CERTIFICATE_PASSWORD` | the `.p12` password |
| `APPLE_SIGNING_IDENTITY` | e.g. `Developer ID Application: Your Name (TEAMID)` |
| `APPLE_ID`, `APPLE_PASSWORD` | Apple ID + an app-specific password, for notarisation |
| `APPLE_TEAM_ID` | the 10-character team id |

**Windows** (needs a code-signing certificate — OV is cheaper, EV avoids the SmartScreen warming-up
period; or Azure Trusted Signing, ~$10/month): set `bundle.windows.certificateThumbprint` (and a
timestamp URL) in `src-tauri/tauri.conf.json`, or a `signCommand` for cloud signing. No workflow
change is needed; the runner must have the certificate available.

After adding either, run the **Build installers** workflow and confirm the download no longer warns.

## E-mail (IMAP) end-to-end tests

Run a local GreenMail server (Java; `greenmail-standalone` from Maven Central):

    java -Dgreenmail.setup.test.all -Dgreenmail.hostname=127.0.0.1 \
         -Dgreenmail.users=alex:alexpass@test.local,sam:sampass@test.local \
         -Dgreenmail.users.login=email -jar greenmail.jar

Then, from `src-tauri` (use a fresh server each time: GreenMail keeps mailboxes until restarted):

    SKINK_MAIL_E2E=1 SKINK_E2E_A=<empty temp folder> cargo test --release mail_e2e -- --ignored --test-threads=1 --nocapture

Covers (IMAP): backup of 12 tricky messages in 4 mailboxes to a folder (byte-exact), re-runs copy nothing,
incremental runs copy only new mail, server deletions are kept in the backup, copying one account
to another without duplicates, and restoring a backup into an empty account.

Covers (POP3, `mail_e2e_pop3_backup`): byte-exact inbox backup over POP3S, the same file names as
an IMAP backup, re-runs copy nothing, new mail is picked up, nothing is removed from the server,
and a plain (unencrypted) POP3 server is refused.

## Automatic updates

Unit tests (`cargo test updates`, plus `an_unreadable_settings_file_is_never_silently_replaced` in
service.rs) cover version comparison, when checks are due, the organisation policy, manifest fields,
judging an install's outcome, and settings backup and recovery.

**End to end (Windows).** This takes a real installed copy from one version to the next without
touching your own Skink Sync.

1. Make a throwaway key: `npx tauri signer generate --ci -p "" -w <scratch>/test-updater.key`.
2. Write two config overrides, `conf-0.5.0.json` and `conf-0.5.1.json`. Each sets its `version`, a
   separate `identifier` (`app.skinksync.updatetest`) and `productName` (so a separate install
   folder and settings folder), `bundle.targets: ["nsis"]`, and `plugins.updater` with the test public
   key, a local endpoint (`http://127.0.0.1:<port>/latest.json`) and
   `dangerousInsecureTransportProtocol: true`. Only test builds ever set that last flag.
3. Build both with `TAURI_SIGNING_PRIVATE_KEY` set:
   `npx tauri build --config conf-0.5.0.json` (and 0.5.1).
4. Serve a `latest.json` for 0.5.1, built with `scripts/updater-manifest.mjs`'s `augment()`, plus the
   0.5.1 installer, from a small local server. Make it able to serve a byte-flipped package and to drop
   the connection halfway.
5. Install 0.5.0 (`setup.exe /S`) and start it. It checks at start-up, the version button shows the
   dot, and the toast appears. Then try:
   - a **tampered** package: the download ends in the signature error and nothing is installed;
   - an **interrupted** download: an error with "nothing was installed", then **Download** again
     works;
   - **Restart and install**: the app closes, the passive installer runs, and 0.5.1 opens by itself
     with "Updated to version 0.5.1" in Activity and the toast;
   - jobs and settings created in 0.5.0 are still there, and `backups/` holds the pre-update copy;
   - **failed-install detection**: write `updates.json` → `pending: {from: "0.5.0", to: "0.5.1", at:
     <now>}` while 0.5.0 is installed and restart it. It reports that the update didn't finish.
6. Uninstall the test copy (`%LOCALAPPDATA%\Skink Sync Update Test\uninstall.exe /S`) and delete
   `%APPDATA%\app.skinksync.updatetest`.

Results of the first run (2 Jan 2027) are in the commit that added the updater.
