//! Stage 1 helper: list one side of a job, applying the job's filters.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::AtomicBool;

use super::filters::Compiled;
use super::store::{Item, Store};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Entry {
    pub size: u64,
    pub mtime: i64,
}

#[derive(Default, Debug)]
pub struct Scan {
    pub files: HashMap<String, Entry>,
    /// Files that exist but are filtered out by size/age (or unreadable): never treated as deleted.
    pub ignored: HashSet<String>,
    /// Folders that could not be listed: everything below them is left alone.
    pub unreadable: Vec<String>,
    /// Files skipped because their name is unsafe here (could escape the folder, or is not a
    /// valid name on this system): "name — reason". Never synced, never treated as deleted.
    pub rejected: Vec<String>,
}

impl Scan {
    pub fn is_shadowed(&self, rel: &str) -> bool {
        self.ignored.contains(rel)
            || self.unreadable.iter().any(|d| d.is_empty() || rel.starts_with(&format!("{d}/")))
    }
}

pub fn scan(store: &dyn Store, f: &Compiled, cancel: &AtomicBool, mut tick: impl FnMut(usize)) -> Result<Scan, String> {
    store.check_root()?;
    let mut out = Scan::default();
    let skip_dir = |rel: &str, name: &str| f.exclude_dir(rel, name);
    store.walk("", cancel, &skip_dir, &mut |item| match item {
        Item::Unreadable(rel) => {
            if super::util::unsafe_rel(&rel).is_none() {
                out.unreadable.push(rel)
            }
        }
        Item::File { rel, size, mtime } => {
            if let Some(why) = super::util::unsafe_rel(&rel) {
                out.rejected.push(format!("{rel}: skipped, the name {why}"));
                out.ignored.insert(rel);
                return;
            }
            let name = rel.rsplit('/').next().unwrap_or(&rel);
            if f.exclude_file(&rel, name) {
                return;
            }
            if f.exclude_attr(size, mtime) {
                out.ignored.insert(rel);
                return;
            }
            out.files.insert(rel, Entry { size, mtime });
            if out.files.len() % 500 == 0 {
                tick(out.files.len());
            }
        }
    })?;
    tick(out.files.len());
    Ok(out)
}
