//! Stage 1 helper: list every relevant file of one side of a job.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use walkdir::WalkDir;

use super::filters::Compiled;
use super::util::{is_internal, mtime_of, rel_of, CANCELLED};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Entry {
    pub size: u64,
    pub mtime: i64,
}

#[derive(Default, Debug)]
pub struct Scan {
    pub files: HashMap<String, Entry>,
    /// Present but filtered out by size/date rules: must not be treated as deleted.
    pub ignored: HashSet<String>,
    /// Folders that could not be read: nothing below them may be treated as deleted.
    pub unreadable: Vec<String>,
}

impl Scan {
    pub fn is_shadowed(&self, rel: &str) -> bool {
        self.ignored.contains(rel)
            || self.unreadable.iter().any(|d| d.is_empty() || rel.starts_with(&format!("{d}/")))
    }
}

pub fn scan(root: &Path, f: &Compiled, cancel: &AtomicBool, mut tick: impl FnMut(usize)) -> Result<Scan, String> {
    let md = fs::metadata(root).map_err(|e| format!("\"{}\" is not reachable ({e})", root.display()))?;
    if !md.is_dir() {
        return Err(format!("\"{}\" is not a folder", root.display()));
    }
    let mut out = Scan::default();
    let walker = WalkDir::new(root).follow_links(false).into_iter().filter_entry(|e| {
        if e.depth() == 0 {
            return true;
        }
        let name = e.file_name().to_string_lossy();
        if is_internal(&name) {
            return false;
        }
        if e.file_type().is_dir() {
            return !f.exclude_dir(&rel_of(root, e.path()), &name);
        }
        true
    });
    for item in walker {
        if cancel.load(Ordering::Relaxed) {
            return Err(CANCELLED.into());
        }
        let e = match item {
            Ok(e) => e,
            Err(err) => {
                let rel = err.path().map(|p| rel_of(root, p)).unwrap_or_default();
                out.unreadable.push(rel);
                continue;
            }
        };
        if !e.file_type().is_file() {
            continue;
        }
        let rel = rel_of(root, e.path());
        let name = e.file_name().to_string_lossy();
        if f.exclude_file(&rel, &name) {
            continue;
        }
        let md = match e.metadata() {
            Ok(m) => m,
            Err(_) => {
                out.ignored.insert(rel);
                continue;
            }
        };
        let ent = Entry { size: md.len(), mtime: mtime_of(&md) };
        if f.exclude_attr(ent.size, ent.mtime) {
            out.ignored.insert(rel);
            continue;
        }
        out.files.insert(rel, ent);
        if out.files.len() % 500 == 0 {
            tick(out.files.len());
        }
    }
    tick(out.files.len());
    Ok(out)
}
