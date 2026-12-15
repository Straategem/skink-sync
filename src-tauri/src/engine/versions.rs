//! File versioning: replaced and deleted files are kept in `<root>/.skink-versions`.

use std::collections::BTreeMap;
use std::sync::atomic::AtomicBool;

use chrono::{Local, NaiveDateTime};
use serde::Serialize;
use super::store::{join, Item, Store};
use super::util::now_ms;

pub const DIR: &str = ".skink-versions";
const TS: &str = "%Y-%m-%d %H%M%S";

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

/// Keep the current file at `rel` as a version. `copy` leaves the original in place.
/// Keep the current content of `rel` as a version before it is replaced or deleted.
/// `copy` keeps the file in place (needed when it is about to be updated block by block).
/// Keep the current `rel` as a version. Returns where it went when it was *moved* (not copied),
/// so a caller whose replacement then fails can put it back with [`undo_preserve`].
pub fn preserve(store: &dyn Store, rel: &str, copy: bool) -> Result<Option<String>, String> {
    let Some(meta) = store.stat(rel)? else { return Ok(None) };
    let (dir, name) = split_rel(rel);
    let (stem, ext) = split_name(name);
    let vdir = join(DIR, dir);
    let ts = Local::now().format(TS).to_string();
    let mut target = join(&vdir, &format!("{stem} [{ts}]{ext}"));
    let mut n = 2;
    while store.stat(&target)?.is_some() {
        target = join(&vdir, &format!("{stem} [{ts}-{n}]{ext}"));
        n += 1;
    }
    if copy {
        let mut r = store.open_read(rel)?;
        store.write(&target, &mut r, meta.size, meta.mtime)?;
        Ok(None)
    } else {
        store.rename(rel, &target)?;
        Ok(Some(target))
    }
}

/// Put a version moved by [`preserve`] back in place, if nothing has been written there since.
pub fn undo_preserve(store: &dyn Store, rel: &str, moved_to: &str) {
    if matches!(store.stat(rel), Ok(None)) {
        let _ = store.rename(moved_to, rel);
    }
}

#[derive(Serialize, Clone, Debug)]
pub struct VersionItem {
    pub side: String,
    /// Original path, relative to the job root.
    pub path: String,
    /// Path of the stored version, relative to the versions folder.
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

pub fn list(store: &dyn Store, side: &str) -> Vec<VersionItem> {
    let mut out = vec![];
    let never = AtomicBool::new(false);
    let _ = store.walk(DIR, &never, &|_, _| false, &mut |item| {
        if let Item::File { rel, size, .. } = item {
            let vrel = rel.strip_prefix(DIR).unwrap_or(&rel).trim_start_matches('/').to_string();
            if let Some((path, time, stamp)) = parse(&vrel) {
                out.push(VersionItem { side: side.into(), path, version: vrel, time, size, stamp });
            }
        }
    });
    out.sort_by(|a, b| a.path.cmp(&b.path).then(b.stamp.cmp(&a.stamp)));
    out
}

/// Put a kept version back. The current file (if any) is itself kept as a version first.
pub fn restore(store: &dyn Store, version_rel: &str) -> Result<String, String> {
    let (orig, _, _) = parse(version_rel).ok_or("Not a version file")?;
    let src = join(DIR, version_rel);
    let meta = store.stat(&src)?.ok_or("That version no longer exists")?;
    preserve(store, &orig, false)?;
    let mut r = store.open_read(&src)?;
    store.write(&orig, &mut r, meta.size, now_ms() * 1_000_000)?;
    Ok(orig)
}

/// Remove versions beyond the count / age limits (0 = unlimited).
pub fn prune(store: &dyn Store, keep: u32, max_age_days: u32) {
    let mut groups: BTreeMap<String, Vec<VersionItem>> = BTreeMap::new();
    for v in list(store, "") {
        groups.entry(v.path.clone()).or_default().push(v);
    }
    let cutoff = (max_age_days > 0).then(|| Local::now().naive_local() - chrono::Duration::days(max_age_days as i64));
    for (_, items) in groups {
        for (i, v) in items.iter().enumerate() {
            let too_many = keep > 0 && i >= keep as usize;
            let too_old = matches!((cutoff, v.stamp), (Some(c), Some(s)) if s < c);
            if too_many || too_old {
                let _ = store.delete(&join(DIR, &v.version));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_names() {
        let (o, t, s) = parse("docs/Report [2026-12-15 143005].docx").unwrap();
        assert_eq!(o, "docs/Report.docx");
        assert_eq!(t, "2026-12-15 14:30:05");
        assert!(s.is_some());
        let (o, _, _) = parse("Makefile [2026-12-15 143005-2]").unwrap();
        assert_eq!(o, "Makefile");
    }
}
