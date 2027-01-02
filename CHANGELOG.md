# Changelog

Every release of Skink Sync, newest first. The section for a version becomes its GitHub release text
and the notes shown in the app's update panel, so write for users: short, plain, what changed for them.

Each release heading is followed by a line giving its type (`feature`, `maintenance` or `security`) and,
optionally, the oldest version still supported (older copies are asked to update). See RELEASING.md.

## [Unreleased]
Type: feature · Minimum supported version: 0.5.0

### New
- **Automatic updates.** Skink Sync tells you when a new version is out, downloads it in the background
  if you like, and installs it when it suits you: now, tomorrow, or the next time you quit. Every update
  is checked against Skink Sync's digital signature before it is installed.
- Settings → Updates: choose how often to check, or turn checking off.

### Improvements
- The sync ring keeps its score while a job is only checking for changes, and stays visible in small
  windows.
- A BETA tag beside the logo.

### Fixes
- The window no longer freezes in very busy folders (such as OneDrive).
- A damaged settings file is never replaced with empty settings: it is set aside and the copy saved
  before the last update is restored.

### Security
- A pinned SFTP server key can no longer be changed from the app window; changing a connection's
  server pins the new one afresh. Connection ids are always issued by the app.
- Linux: updated the D-Bus library (zbus) to fix a deadlock advisory (RUSTSEC-2026-0752).
- Erase all Skink Sync data now also removes downloaded updates and the settings backups.

## [0.5.0] - 2026-12-30
Type: feature

### New
- First open-source release (MIT). No account or licence needed.
- Two-way sync, backup and mirror jobs between folders, drives, servers (SFTP, FTP, FTPS, WebDAV),
  S3-compatible storage and e-mail (IMAP sync, POP3 backup).
- Live sync, bandwidth limit, checksum-verified copies, block-level copies for large files, versions and
  one-click restore, conflict handling, pause and resume per job.
