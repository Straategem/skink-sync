//! File versioning: replaced and deleted files are kept so they can be recovered.
//!
//! Versions live in a **separate store** (`vstore`), not beside the synced files. In the app that
//! store is a local folder inside the hidden per-user data directory
//! (`<config>/versions/<job>/<side>`), so version history never clutters the user's folders and is
//! never itself synced or uploaded. The content to keep is read from the file's own store (`src`,
//! which may be local or remote) and written into `vstore`; restoring reads it back from `vstore`.
//!
//! A version's path inside `vstore` mirrors the original, with a timestamp in the name, e.g.
//! `docs/Report [2026-12-15 143005].docx`.

use std::collections::BTreeMap;
use std::sync::atomic::AtomicBool;

use chrono::{Local, NaiveDateTime};
use serde::Serialize;
use super::store::{join, Item, Store};
use super::util::now_ms;

const TS: &str = "%Y-%m-%d %H%M%S";

/// Older builds kept versions in this folder beside the synced files. The service migrates any it
/// finds into the hidden per-user versions store on start-up, so users' folders are left clean.
pub const LEGACY_DIR: &str = ".skink-versions";

fn split_name(name: &str) -> (&str, &str) {
    match name.rfind('.') {
        Some(i) if i > 0 => (&name[..i], &name[i..]),
        _ => (name, ""),
    }
}

fn split_rel(rel: &str) -> (&str, &str) {
    match rel.rfind('/') {
        Some(i) => (&rel[..i], &rel[i + 1..]),
        None => ("", rel),
    }
}

/// The path a version of `rel` should take inside the versions store, with the timestamp in the
/// name and a numeric suffix if that name is already taken.
fn version_path(vstore: &dyn Store, rel: &str) -> Result<String, String> {
    let (dir, name) = split_rel(rel);
    let (stem, ext) = split_name(name);
    let ts = Local::now().format(TS).to_string();
    let mut target = join(dir, &format!("{stem} [{ts}]{ext}"));
    let mut n = 2;
    while vstore.stat(&target)?.is_some() {
        target = join(dir, &format!("{stem} [{ts}-{n}]{ext}"));
        n += 1;
    }
    Ok(target)
}

/// Keep the current content of `rel` (read from `src`) as a version in `vstore` before it is
/// replaced or deleted. When `keep_src` is false the original is then removed from `src` (so this
/// both versions and deletes); the returned path is where the version went, so a caller whose
/// replacement then fails can put it back with [`undo_preserve`]. When `keep_src` is true the
/// original is left in place (needed when it is about to be updated block by block) and `None` is
/// returned.
pub fn preserve(src: &dyn Store, vstore: &dyn Store, rel: &str, keep_src: bool) -> Result<Option<String>, String> {
    let Some(meta) = src.stat(rel)? else { return Ok(None) };
    let target = version_path(vstore, rel)?;
    let mut r = src.open_read(rel)?;
    vstore.write(&target, &mut r, meta.size, meta.mtime)?;
    if keep_src {
        Ok(None)
    } else {
        src.delete(rel)?;
        Ok(Some(target))
    }
}

/// Put a version kept by [`preserve`] back in place, if nothing has been written there since. Used
/// when a replacement failed after the old file was moved into history.
pub fn undo_preserve(src: &dyn Store, vstore: &dyn Store, rel: &str, version_path: &str) {
    if matches!(src.stat(rel), Ok(None)) {
        if let Ok(Some(meta)) = vstore.stat(version_path) {
            if let Ok(mut r) = vstore.open_read(version_path) {
                if src.write(rel, &mut r, meta.size, meta.mtime).is_ok() {
                    let _ = vstore.delete(version_path);
                }
            }
        }
    }
}

#[derive(Serialize, Clone, Debug)]
pub struct VersionItem {
    pub side: String,
    /// Original path, relative to the job root.
    pub path: String,
    /// Path of the stored version, relative to the versions store.
    pub version: String,
    /// "YYYY-MM-DD HH:MM:SS"
    pub time: String,
    pub size: u64,
    #[serde(skip)]
    pub stamp: Option<NaiveDateTime>,
}

fn parse(vrel: &str) -> Option<(String, String, Option<NaiveDateTime>)> {
    let (dir, name) = split_rel(vrel);
    let (stem_ts, ext) = split_name(name);
    let open = stem_ts.rfind(" [")?;
    let close = stem_ts[open..].find(']')? + open;
    let stem = &stem_ts[..open];
    let inner = &stem_ts[open + 2..close];
    let ts = inner.get(..17).unwrap_or(inner);
    let stamp = NaiveDateTime::parse_from_str(ts, TS).ok();
    let orig = if dir.is_empty() { format!("{stem}{ext}") } else { format!("{dir}/{stem}{ext}") };
    let pretty = stamp.map(|s| s.format("%Y-%m-%d %H:%M:%S").to_string()).unwrap_or_else(|| ts.to_string());
    Some((orig, pretty, stamp))
}

/// Every version held in `vstore`, newest first per file.
pub fn list(vstore: &dyn Store, side: &str) -> Vec<VersionItem> {
    let mut out = vec![];
    let never = AtomicBool::new(false);
    let _ = vstore.walk("", &never, &|_, _| false, &mut |item| {
        if let Item::File { rel, size, .. } = item {
            if let Some((path, time, stamp)) = parse(&rel) {
                out.push(VersionItem { side: side.into(), path, version: rel, time, size, stamp });
            }
        }
    });
    out.sort_by(|a, b| a.path.cmp(&b.path).then(b.stamp.cmp(&a.stamp)));
    out
}

/// Put a kept version back into `src`. The current file (if any) is itself kept as a version first.
pub fn restore(src: &dyn Store, vstore: &dyn Store, version_rel: &str) -> Result<String, String> {
    let (orig, _, _) = parse(version_rel).ok_or("Not a version file")?;
    let meta = vstore.stat(version_rel)?.ok_or("That version no longer exists")?;
    preserve(src, vstore, &orig, false)?;
    let mut r = vstore.open_read(version_rel)?;
    src.write(&orig, &mut r, meta.size, now_ms() * 1_000_000)?;
    Ok(orig)
}

/// Remove versions in `vstore` beyond the count / age limits (0 = unlimited).
pub fn prune(vstore: &dyn Store, keep: u32, max_age_days: u32) {
    let mut groups: BTreeMap<String, Vec<VersionItem>> = BTreeMap::new();
    for v in list(vstore, "") {
        groups.entry(v.path.clone()).or_default().push(v);
    }
    let cutoff = (max_age_days > 0).then(|| Local::now().naive_local() - chrono::Duration::days(max_age_days as i64));
    for (_, items) in groups {
        for (i, v) in items.iter().enumerate() {
            let too_many = keep > 0 && i >= keep as usize;
            let too_old = matches!((cutoff, v.stamp), (Some(c), Some(s)) if s < c);
            if too_many || too_old {
                let _ = vstore.delete(&v.version);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::store::local::Local;

    #[test]
    fn parse_names() {
        let (o, t, s) = parse("docs/Report [2026-12-15 143005].docx").unwrap();
        assert_eq!(o, "docs/Report.docx");
        assert_eq!(t, "2026-12-15 14:30:05");
        assert!(s.is_some());
        let (o, _, _) = parse("Makefile [2026-12-15 143005-2]").unwrap();
        assert_eq!(o, "Makefile");
    }

    #[test]
    fn preserve_list_restore_in_vstore() {
        let src_dir = tempfile::tempdir().unwrap();
        let v_dir = tempfile::tempdir().unwrap();
        let src = Local::new(src_dir.path());
        let vstore = Local::new(v_dir.path());
        src.write("docs/a.txt", &mut &b"one"[..], 3, now_ms() * 1_000_000).unwrap();

        // Keep the current content, then overwrite it.
        preserve(&src, &vstore, "docs/a.txt", true).unwrap();
        src.write("docs/a.txt", &mut &b"two"[..], 3, now_ms() * 1_000_000).unwrap();

        // The version is in the versions store, not beside the file.
        assert!(src.stat("docs/a.txt").unwrap().is_some());
        let v = list(&vstore, "left");
        assert_eq!(v.len(), 1);
        assert_eq!(v[0].path, "docs/a.txt");

        // Restore brings the old content back and keeps the current one as a new version.
        restore(&src, &vstore, &v[0].version).unwrap();
        let mut buf = String::new();
        std::io::Read::read_to_string(&mut src.open_read("docs/a.txt").unwrap(), &mut buf).unwrap();
        assert_eq!(buf, "one");
        assert_eq!(list(&vstore, "left").len(), 2);
    }
}
