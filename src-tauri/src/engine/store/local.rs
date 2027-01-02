//! A folder on this computer (local disk, external drive, network share, cloud-drive folder).

use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use walkdir::WalkDir;

use super::{Item, Meta, Store};
use crate::engine::util::{abs, ensure_local, is_internal, make_writable, mtime_of, rel_of, CANCELLED};

pub struct Local {
    root: PathBuf,
}

impl Local {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }
    fn p(&self, rel: &str) -> PathBuf {
        abs(&self.root, rel)
    }
}

fn set_mtime(p: &Path, mtime: i64) {
    let ft = filetime::FileTime::from_unix_time(mtime.div_euclid(1_000_000_000), mtime.rem_euclid(1_000_000_000) as u32);
    // filetime marks this deprecated only on toolchains newer than our MSRV (1.94), where std::fs::set_times
    // exists; keep filetime (it sets times without needing write access) until the MSRV moves up.
    #[allow(deprecated)]
    let _ = filetime::set_file_mtime(p, ft);
}

impl Store for Local {
    fn describe(&self) -> String {
        self.root.display().to_string()
    }

    fn local_root(&self) -> Option<&Path> {
        Some(&self.root)
    }

    fn check_root(&self) -> Result<(), String> {
        let md = fs::metadata(&self.root).map_err(|e| format!("\"{}\" is not reachable ({e})", self.root.display()))?;
        if !md.is_dir() {
            return Err(format!("\"{}\" is not a folder", self.root.display()));
        }
        Ok(())
    }

    fn walk(&self, prefix: &str, cancel: &AtomicBool, skip_dir: &dyn Fn(&str, &str) -> bool, out: &mut dyn FnMut(Item)) -> Result<(), String> {
        let start = self.p(prefix);
        if !start.is_dir() {
            return Ok(());
        }
        let root = &self.root;
        let walker = WalkDir::new(&start).follow_links(false).into_iter().filter_entry(|e| {
            if e.depth() == 0 {
                return true;
            }
            let name = e.file_name().to_string_lossy();
            if is_internal(&name) {
                return false;
            }
            if e.file_type().is_dir() {
                return !skip_dir(&rel_of(root, e.path()), &name);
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
                    out(Item::Unreadable(err.path().map(|p| rel_of(root, p)).unwrap_or_default()));
                    continue;
                }
            };
            if !e.file_type().is_file() {
                continue;
            }
            let rel = rel_of(root, e.path());
            match e.metadata() {
                Ok(md) => out(Item::File { rel, size: md.len(), mtime: mtime_of(&md) }),
                Err(_) => out(Item::Unreadable(rel)),
            }
        }
        Ok(())
    }

    fn stat(&self, rel: &str) -> Result<Option<Meta>, String> {
        match fs::metadata(self.p(rel)) {
            Ok(m) if m.is_file() => Ok(Some(Meta { size: m.len(), mtime: mtime_of(&m) })),
            Ok(_) => Ok(None),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.to_string()),
        }
    }

    fn open_read(&self, rel: &str) -> Result<Box<dyn Read + Send + '_>, String> {
        let p = self.p(rel);
        ensure_local(&p)?;
        Ok(Box::new(File::open(p).map_err(|e| format!("cannot read {rel}: {e}"))?))
    }

    fn write(&self, rel: &str, src: &mut dyn Read, size: u64, mtime: i64) -> Result<Meta, String> {
        let dst = self.p(rel);
        let work = self.p(&super::part_rel(rel));
        if let Some(p) = dst.parent() {
            fs::create_dir_all(p).map_err(|e| e.to_string())?;
        }
        let res = (|| -> Result<(), String> {
            let mut f = File::create(&work).map_err(|e| e.to_string())?;
            let n = std::io::copy(src, &mut f).map_err(|e| e.to_string())?;
            if n != size {
                return Err(format!("expected {size} bytes, got {n}"));
            }
            f.flush().map_err(|e| e.to_string())?;
            f.sync_all().map_err(|e| e.to_string())?;
            Ok(())
        })();
        if let Err(e) = res {
            let _ = fs::remove_file(&work);
            return Err(e);
        }
        set_mtime(&work, mtime);
        if dst.exists() {
            make_writable(&dst);
        }
        fs::rename(&work, &dst).map_err(|e| format!("cannot replace destination: {e}"))?;
        let m = fs::metadata(&dst).map_err(|e| e.to_string())?;
        Ok(Meta { size: m.len(), mtime: mtime_of(&m) })
    }

    fn delete(&self, rel: &str) -> Result<(), String> {
        let p = self.p(rel);
        if !p.is_file() {
            return Ok(());
        }
        make_writable(&p);
        fs::remove_file(&p).map_err(|e| e.to_string())
    }

    fn rename(&self, from: &str, to: &str) -> Result<(), String> {
        let (a, b) = (self.p(from), self.p(to));
        if let Some(p) = b.parent() {
            fs::create_dir_all(p).map_err(|e| e.to_string())?;
        }
        make_writable(&a);
        if fs::rename(&a, &b).is_err() {
            // Different volume (e.g. a junction): copy then remove.
            fs::copy(&a, &b).map_err(|e| e.to_string())?;
            fs::remove_file(&a).map_err(|e| e.to_string())?;
        }
        Ok(())
    }

    fn dir_exists(&self, rel: &str) -> bool {
        self.p(rel).is_dir()
    }

    fn remove_empty_dir(&self, rel: &str) -> Result<bool, String> {
        let p = self.p(rel);
        let empty = fs::read_dir(&p).map(|mut d| d.next().is_none()).unwrap_or(false);
        Ok(empty && fs::remove_dir(&p).is_ok())
    }

    fn list_dirs(&self, rel: &str) -> Result<Vec<String>, String> {
        let mut v: Vec<String> = fs::read_dir(self.p(rel))
            .map_err(|e| e.to_string())?
            .flatten()
            .filter(|e| e.file_type().map(|t| t.is_dir()).unwrap_or(false))
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| !is_internal(n))
            .collect();
        v.sort_by_key(|s| s.to_lowercase());
        Ok(v)
    }

    fn create_dir(&self, rel: &str) -> Result<(), String> {
        fs::create_dir_all(self.p(rel)).map_err(|e| e.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_store_roundtrip() {
        let d = tempfile::tempdir().unwrap();
        let s = Local::new(d.path());
        let m = s.write("a/b.txt", &mut &b"hello"[..], 5, 1_700_000_000_000_000_000).unwrap();
        assert_eq!(m.size, 5);
        assert_eq!(m.mtime / 1_000_000_000, 1_700_000_000);
        assert_eq!(s.stat("a/b.txt").unwrap(), Some(m));
        assert!(s.stat("nope").unwrap().is_none());
        let mut items = vec![];
        s.walk("", &AtomicBool::new(false), &|_, _| false, &mut |i| items.push(i)).unwrap();
        assert_eq!(items, vec![Item::File { rel: "a/b.txt".into(), size: 5, mtime: m.mtime }]);
        s.rename("a/b.txt", "c/d.txt").unwrap();
        assert!(s.remove_empty_dir("a").unwrap());
        assert_eq!(s.list_dirs("").unwrap(), vec!["c".to_string()]);
        let mut buf = String::new();
        s.open_read("c/d.txt").unwrap().read_to_string(&mut buf).unwrap();
        assert_eq!(buf, "hello");
        s.delete("c/d.txt").unwrap();
        s.delete("c/d.txt").unwrap();
        assert!(!s.dir_exists("a"));
    }
}
