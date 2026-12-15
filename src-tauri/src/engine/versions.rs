//! File versioning: replaced and deleted files are kept in `<root>/.skink-versions`.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::Path;

use chrono::{Local, NaiveDateTime};
use serde::Serialize;
use walkdir::WalkDir;

use super::util::{abs, make_writable, rel_of};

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
pub fn preserve(root: &Path, rel: &str, copy: bool) -> io::Result<()> {
    let src = abs(root, rel);
    if !src.is_file() {
        return Ok(());
    }
    let (dir, name) = split_rel(rel);
    let (stem, ext) = split_name(name);
    let vdir = abs(&root.join(DIR), dir);
    fs::create_dir_all(&vdir)?;
    let ts = Local::now().format(TS).to_string();
    let mut target = vdir.join(format!("{stem} [{ts}]{ext}"));
    let mut n = 2;
    while target.exists() {
        target = vdir.join(format!("{stem} [{ts}-{n}]{ext}"));
        n += 1;
    }
    if copy {
        fs::copy(&src, &target)?;
    } else {
        make_writable(&src);
        if fs::rename(&src, &target).is_err() {
            fs::copy(&src, &target)?;
            fs::remove_file(&src)?;
        }
    }
    Ok(())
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

pub fn list(root: &Path, side: &str) -> Vec<VersionItem> {
    let vroot = root.join(DIR);
    let mut out = vec![];
    for e in WalkDir::new(&vroot).into_iter().flatten() {
        if !e.file_type().is_file() {
            continue;
        }
        let vrel = rel_of(&vroot, e.path());
        if let Some((path, time, stamp)) = parse(&vrel) {
            let size = e.metadata().map(|m| m.len()).unwrap_or(0);
            out.push(VersionItem { side: side.into(), path, version: vrel, time, size, stamp });
        }
    }
    out.sort_by(|a, b| a.path.cmp(&b.path).then(b.stamp.cmp(&a.stamp)));
    out
}

/// Put a stored version back in place. The file currently there becomes a version itself.
pub fn restore(root: &Path, version_rel: &str) -> Result<String, String> {
    let (orig, _, _) = parse(version_rel).ok_or("Not a version file")?;
    let src = abs(&root.join(DIR), version_rel);
    if !src.is_file() {
        return Err("That version no longer exists".into());
    }
    preserve(root, &orig, false).map_err(|e| e.to_string())?;
    let dst = abs(root, &orig);
    if let Some(p) = dst.parent() {
        fs::create_dir_all(p).map_err(|e| e.to_string())?;
    }
    fs::copy(&src, &dst).map_err(|e| e.to_string())?;
    // Newer timestamp so the next sync propagates the restored content.
    let _ = filetime::set_file_mtime(&dst, filetime::FileTime::now());
    Ok(orig)
}

/// Apply the retention rules.
pub fn prune(root: &Path, keep: u32, max_age_days: u32) {
    let mut groups: BTreeMap<String, Vec<VersionItem>> = BTreeMap::new();
    for v in list(root, "") {
        groups.entry(v.path.clone()).or_default().push(v);
    }
    let cutoff = (max_age_days > 0).then(|| Local::now().naive_local() - chrono::Duration::days(max_age_days as i64));
    for (_, items) in groups {
        for (i, v) in items.iter().enumerate() {
            let too_many = keep > 0 && i >= keep as usize;
            let too_old = matches!((cutoff, v.stamp), (Some(c), Some(s)) if s < c);
            if too_many || too_old {
                let p = abs(&root.join(DIR), &v.version);
                make_writable(&p);
                let _ = fs::remove_file(p);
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
