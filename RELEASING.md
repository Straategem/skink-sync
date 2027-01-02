# Releasing Skink Sync and automatic updates

Skink Sync updates itself. Each release is built and signed by GitHub Actions
(`.github/workflows/release.yml`) and published on GitHub Releases along with an update manifest
(`latest.json`). Installed copies check that manifest, then download, verify and install the update
when the user chooses.

## How updates work

| Step | What happens |
| --- | --- |
| Check | At start-up (after 20 s), then every 24 h by default (6 h / 12 h / daily / weekly in Settings → Updates), and whenever the user clicks **Check now** or the tray's **Check for updates…**. It's one HTTPS GET of `https://github.com/Straategem/skink-sync/releases/latest/download/latest.json`. Nothing about the user or their files is sent. |
| Notify | The version button in the top bar gets a dot (red for security updates), a small toast appears once per version, and a desktop notification is shown if the window is closed. **Remind me later** (4 h) or **Remind me tomorrow** hide the toast; the dot stays. |
| Download | On request, or automatically if the user turned on *Download updates in the background*. Progress, size and time left are shown, and the user can keep working. An interrupted download is reported and can be started again (it restarts from the beginning). |
| Verify | The package's minisign (Ed25519) signature is checked against the public key built into the app, after downloading and **again just before installing**. The signature also covers the version number (`requireSignedVersion`), and only newer versions are accepted, so an old release can't be replayed to downgrade anyone. HTTPS is enforced for the manifest. |
| Install | **Restart and install** (Skink Sync closes, the installer runs without questions, and the app reopens), **Install when I quit**, or later. Before installing, `config.json` is copied to `backups/`, an "install pending" marker is written, and a running sync is stopped at a safe point; its progress is checkpointed, so it carries on after the restart. |
| Report | At the next start the marker is compared with the running version. **Updated** shows a toast and an Activity line. **Failed** (still the old version) shows an error and an Activity line; nothing was changed, and the user can retry. |

Per-user files (in the config folder): `updates.json` (last check, snooze, pending marker),
`updates/` (a downloaded, verified package waiting to install; deleted once it's used or superseded)
and `backups/config-before-<version>-<time>.json` (the last 5 kept).

**If the settings can't be read.** If `config.json` can't be read after an update (for example it's
damaged), Skink Sync never replaces it with empty settings. It keeps the damaged file as
`config.unreadable-<time>.json`, restores the newest good backup, and explains what happened in
Activity.

**Reverting an update.** Installed files can't be rolled back automatically once a new version has
started; that is a limit of single-binary installers. The old version stays in place if the installer
fails. To go back deliberately, install the previous version from GitHub Releases: settings are kept,
and the backups in `backups/` hold the settings from before each update.

**Which installs can update.** Installs from the Windows installer (`.exe` or `.msi`), the macOS app
and the Linux AppImage, `.deb` and `.rpm` can update themselves (`.deb` and `.rpm` ask for an
administrator password). A copy that wasn't installed by an installer (for example a development
build) says so and points to skinksync.app.

## One-time setup: the updater signing key

The release workflow refuses to build without the key, so that no release goes out that existing users
can't receive.

1. Generate the key pair on your own computer, choosing a strong password when asked:

   ```powershell
   npx tauri signer generate -w "$env:USERPROFILE\.tauri\skink-sync-updater.key"
   ```

2. Back up both files (`skink-sync-updater.key` and `.key.pub`) and the password in your password
   manager. **If the private key is lost, installed copies can never be updated again**: everyone
   would have to reinstall by hand. If it leaks, someone could sign packages, though they would still
   need to publish them through this repository's releases to reach users.

3. Add the private key and its password as repository secrets:

   ```powershell
   Get-Content "$env:USERPROFILE\.tauri\skink-sync-updater.key" -Raw | gh secret set TAURI_SIGNING_PRIVATE_KEY --repo Straategem/skink-sync
   ```

   ```powershell
   gh secret set TAURI_SIGNING_PRIVATE_KEY_PASSWORD --repo Straategem/skink-sync
   ```

4. Put the **public** key (the one line in `skink-sync-updater.key.pub`) into
   `src-tauri/tauri.conf.json` → `plugins.updater.pubkey`, and commit. The public key is not secret.
   Never commit the private key.

## Making a release

1. Bump the version in `src-tauri/tauri.conf.json`, `src-tauri/Cargo.toml` and `package.json`
   (semantic versioning: `MAJOR.MINOR.PATCH`; 0.x while in beta).
2. In `CHANGELOG.md`, rename `## [Unreleased]` to `## [X.Y.Z] - YYYY-MM-DD`. Keep the line under it:
   `Type: feature|maintenance|security · Minimum supported version: A.B.C` (the minimum is optional;
   older copies are told they're unsupported and shown a banner). Add a fresh `## [Unreleased]` above
   it.
3. Commit, then tag and push: `git tag vX.Y.Z` and `git push origin vX.Y.Z`. The tag must match the
   version, or the build stops.
4. CI builds Windows, macOS and Linux, signs every update package and publishes the release (named
   "… beta", **not** marked as a GitHub pre-release, because the updater reads `releases/latest`).
   It then completes `latest.json` with the release type, minimum version, notes and download sizes,
   and publishes SHA-256 checksums and build-provenance attestations.
5. Check it: `gh release download vX.Y.Z --pattern latest.json` should list every platform with a
   `signature`, a `size` and the `skink` block. Installed copies see it at their next check, or straight
   away with **Check now**.
6. Update the download page in the website repo (`download.js`, `download.html`) to the new file
   names.

**Pulling a bad release.** Turn the GitHub release back into a draft (or delete it), and
`releases/latest` falls back to the previous one straight away. Copies that already updated stay on it,
since the updater never downgrades, so ship the fix as a new, higher version.

**Security releases.** Use `Type: security`. The dot and the update type turn red, and organisations
with a `mandatory_security` policy get it downloaded automatically and installed when Skink Sync next
quits.

## For organisations: update policy

Administrators can fix update behaviour for every user of a computer with a JSON file that ordinary
users can't edit:

| OS | Path |
| --- | --- |
| Windows | `%ProgramData%\Skink Sync\policy.json` |
| macOS | `/Library/Application Support/Skink Sync/policy.json` |
| Linux | `/etc/skink-sync/policy.json` |

```json
{
  "updates": "notify",
  "check_interval_hours": 12,
  "mandatory_security": true,
  "managed_by": "Contoso IT"
}
```

- `updates`: `"off"` means no checks and no update prompts, because the organisation deploys versions
  itself. `"notify"` means always check, and the user decides when to download. `"auto"` means always
  check and download in the background. Leave it out to let users choose.
- `check_interval_hours` fixes the check interval.
- `mandatory_security`: security updates download automatically, can't be snoozed, and install at the
  latest when Skink Sync next quits. Users are never interrupted mid-work.
- Anything the policy sets is shown as locked in Settings → Updates, with "set by Contoso IT".

Skink Sync is a single-user desktop app with no central server, so there is no fleet dashboard of
versions. Use your device-management tool's software inventory for that.

## Testing updates

`cargo test` covers the update logic: version comparison, when checks are due, policy, manifest
fields, judging the install outcome, and settings backup and recovery. An end-to-end update (a real
0.5.0 installer updating itself to 0.5.1 from a local server, including a tampered package and an
interrupted download) is described in TESTING.md → "Automatic updates".
