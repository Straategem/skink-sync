//! The record of what both sides looked like after the last successful sync.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use serde::{Deserialize, Serialize};

use super::sync::RunReport;

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct Record {
    pub size: u64,
    /// BLAKE3 checksum of the content.
    pub hash: String,
    /// Modification time on the left / right side (ns since epoch).
    pub lm: i64,
    pub rm: i64,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct ConflictInfo {
    pub path: String,
    pub left_size: u64,
    pub left_mtime: i64,
    pub right_size: u64,
    pub right_mtime: i64,
}

#[derive(Serialize, Deserialize, Default, Clone, Debug)]
#[serde(default)]
pub struct BaseState {
    pub left: String,
    pub right: String,
    pub records: BTreeMap<String, Record>,
    pub conflicts: BTreeMap<String, ConflictInfo>,
    pub last_report: Option<RunReport>,
}

impl BaseState {
    pub fn load(path: &Path) -> Self {
        match fs::read(path) {
            Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_else(|_| {
                // Corrupt state: keep a copy and start over. With an empty base, files that
                // differ become conflicts (never deletions), so this is safe.
                let _ = fs::rename(path, path.with_extension("corrupt.json"));
                Self::default()
            }),
            Err(_) => Self::default(),
        }
    }

    pub fn save(&self, path: &Path) -> Result<(), String> {
        if let Some(p) = path.parent() {
            fs::create_dir_all(p).map_err(|e| e.to_string())?;
        }
        let tmp = path.with_extension("tmp");
        let data = serde_json::to_vec(self).map_err(|e| e.to_string())?;
        fs::write(&tmp, data).map_err(|e| e.to_string())?;
        fs::rename(&tmp, path).map_err(|e| e.to_string())
    }
}
