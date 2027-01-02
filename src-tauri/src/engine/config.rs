//! Job and application settings, persisted as JSON.

use serde::{Deserialize, Serialize};

/// How files move between the two locations of a job.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum SyncMode {
    /// Both sides are equal; changes and deletions travel both ways.
    #[default]
    TwoWay,
    /// One way, left -> right. Deletions on the left are NOT propagated.
    Backup,
    /// One way, left -> right. The right side is made an exact copy (deletions propagate).
    Mirror,
}

/// What to do when the same file changed on both sides since the last sync.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum ConflictPolicy {
    /// Keep the newer file under the original name and the older one as a conflict copy.
    #[default]
    KeepBoth,
    PreferNewer,
    PreferLeft,
    PreferRight,
    /// Leave both untouched and let the user decide in the app.
    Ask,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Schedule {
    /// Periodic full check, in minutes. 0 = off.
    pub interval_minutes: u32,
    /// Optional daily run at local time "HH:MM". Empty = off.
    pub daily_at: String,
}

impl Default for Schedule {
    fn default() -> Self {
        Self { interval_minutes: 15, daily_at: String::new() }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Filters {
    /// Glob patterns. Without a '/', a pattern matches any file or folder name;
    /// with a '/', it matches the path relative to the job root.
    pub exclude: Vec<String>,
    /// If not empty, only files matching one of these are synchronised.
    pub include: Vec<String>,
    /// Skip files larger than this many MB. 0 = no limit.
    pub max_size_mb: u64,
    /// Only files modified within this many days. 0 = no limit.
    pub modified_within_days: u32,
}

impl Default for Filters {
    fn default() -> Self {
        Self {
            exclude: ["Thumbs.db", "desktop.ini", ".DS_Store", "~$*", "*.tmp", "*.crdownload", "*.part"]
                .iter()
                .map(|s| s.to_string())
                .collect(),
            include: vec![],
            max_size_mb: 0,
            modified_within_days: 0,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Versioning {
    pub enabled: bool,
    /// Versions kept per file. 0 = unlimited.
    pub keep: u32,
    /// Versions older than this are removed. 0 = keep forever.
    pub max_age_days: u32,
}

impl Default for Versioning {
    fn default() -> Self {
        Self { enabled: true, keep: 10, max_age_days: 30 }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Job {
    pub id: String,
    pub name: String,
    pub left: String,
    pub right: String,
    pub mode: SyncMode,
    pub enabled: bool,
    /// Real-time monitoring of both folders.
    pub watch: bool,
    pub schedule: Schedule,
    pub filters: Filters,
    /// Re-read every written file and compare its BLAKE3 checksum with the source.
    pub verify: bool,
    /// Block-level (delta) transfer for large files: only changed blocks are written.
    pub delta: bool,
    pub versioning: Versioning,
    pub conflict: ConflictPolicy,
    /// Held by the user: no automatic or manual runs until resumed. Survives restarts.
    #[serde(default)]
    pub paused: bool,
    /// One-off permission for the next sync to delete more than the safety limit (see
    /// `sync::MASS_DELETE_*`). Cleared automatically after that sync completes.
    #[serde(default)]
    pub allow_mass_delete: bool,
}

impl Default for Job {
    fn default() -> Self {
        Self {
            id: String::new(),
            name: "New job".into(),
            left: String::new(),
            right: String::new(),
            mode: SyncMode::TwoWay,
            enabled: true,
            watch: true,
            schedule: Schedule::default(),
            filters: Filters::default(),
            verify: true,
            allow_mass_delete: false,
            delta: true,
            versioning: Versioning::default(),
            conflict: ConflictPolicy::KeepBoth,
            paused: false,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// Background bandwidth limit in KB/s. 0 = unlimited.
    pub bandwidth_kbps: u64,
    /// Files transferred at the same time.
    pub parallel: u32,
    pub paused: bool,
    pub launch_at_login: bool,
    pub start_minimized: bool,
    /// Show desktop notifications for sync problems and conflicts.
    pub notifications: bool,
    /// Use a monochrome (greyscale) tray icon instead of the colourful one.
    pub tray_grayscale: bool,
    /// Look for new versions automatically (at start-up and every `update_interval_hours`).
    pub update_check: bool,
    pub update_interval_hours: u32,
    /// Download new versions in the background as soon as they're found (installing always waits
    /// for the user).
    pub update_auto_download: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self { bandwidth_kbps: 0, parallel: 2, paused: false, launch_at_login: false, start_minimized: false, notifications: true, tray_grayscale: false, update_check: true, update_interval_hours: 24, update_auto_download: false }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct Config {
    pub settings: Settings,
    pub jobs: Vec<Job>,
    /// Saved remote services (SFTP, S3, cloud drives…). Secrets live in the system keychain.
    pub connections: Vec<super::store::Connection>,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Settings files are written by older versions and read by newer ones (and, after a manual
    /// downgrade, the other way round). Missing fields must take their defaults and unknown fields
    /// must be ignored, or an update would wipe the user's jobs.
    #[test]
    fn settings_from_older_and_newer_versions_still_load() {
        // A file from before automatic updates, pause and mass-delete permission existed.
        let old = r#"{
            "settings": { "bandwidth_kbps": 5120, "parallel": 3, "paused": false },
            "jobs": [{ "id": "a1b2", "name": "Photos", "left": "C:\\Photos", "right": "E:\\Backup",
                       "mode": "backup", "schedule": { "interval_minutes": 30 } }]
        }"#;
        let c: Config = serde_json::from_str(old).unwrap();
        assert_eq!(c.settings.bandwidth_kbps, 5120);
        assert!(c.settings.update_check && c.settings.update_interval_hours == 24, "new settings take their defaults");
        assert!(c.settings.notifications);
        let j = &c.jobs[0];
        assert_eq!((j.name.as_str(), j.mode), ("Photos", SyncMode::Backup));
        assert!(j.enabled && j.verify && !j.paused && !j.allow_mass_delete, "new job fields take safe defaults");
        assert!(c.connections.is_empty());

        // A file from a future version with fields this one doesn't know.
        let newer = r#"{ "settings": { "some_future_switch": true }, "jobs": [{ "id": "x", "name": "N", "left": "a", "right": "b", "future_field": [1,2] }], "future_top": {} }"#;
        let c: Config = serde_json::from_str(newer).unwrap();
        assert_eq!(c.jobs[0].name, "N");

        // And what this version writes reads back identically.
        let round: Config = serde_json::from_str(&serde_json::to_string(&c).unwrap()).unwrap();
        assert_eq!(serde_json::to_value(&round).unwrap(), serde_json::to_value(&c).unwrap());
    }

    #[test]
    fn an_empty_or_minimal_file_gives_safe_defaults() {
        let c: Config = serde_json::from_str("{}").unwrap();
        assert!(c.jobs.is_empty() && !c.settings.paused && c.settings.bandwidth_kbps == 0);
        let s = Settings::default();
        assert!(!s.update_auto_download, "updates are never downloaded without the user opting in");
    }
}
