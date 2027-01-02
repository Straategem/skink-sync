//! Copying one file: block-level delta, resume, throttling and checksum verification.
//!
//! The destination is updated block by block: a block is only written when its
//! content differs from what is already there. This gives
//!  * delta sync for large files that already exist at the destination (updated in place),
//!  * resume of interrupted transfers (the partial `.skinkpart` file is reused),
//!  * atomic replacement for new / small files (written to `.skinkpart`, then renamed).

use std::fs::{self, File, OpenOptions};
use std::io::{Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use super::store::{self, Store, Tap};
use super::throttle::Throttle;
use super::util::{ensure_local, hash_file, make_writable, mtime_of, read_full, CANCELLED};

pub const BLOCK: usize = 1 << 20;
const SLICE: usize = 64 << 10;
/// Files at least this large are updated in place (delta) when they already exist.
pub const DELTA_MIN: u64 = 4 << 20;

pub const VERIFY_FAILED: &str = "verification failed";

#[derive(Debug, Clone)]
pub struct Outcome {
    pub hash: String,
    pub size: u64,
    /// Bytes actually written to the destination (what crossed the wire).
    pub written: u64,
    pub src_mtime: i64,
    pub dst_mtime: i64,
    pub verified: bool,
}

pub fn part_path(dst: &Path) -> PathBuf {
    let name = dst.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    dst.with_file_name(format!(".{name}.skinkpart"))
}

pub fn will_delta(dst: &Path, src_size: u64, delta: bool) -> bool {
    delta && src_size >= DELTA_MIN && fs::metadata(dst).map(|m| m.is_file() && m.len() >= DELTA_MIN).unwrap_or(false)
}

pub struct Opts<'a> {
    pub delta: bool,
    pub verify: bool,
    pub throttle: &'a Throttle,
    pub cancel: &'a AtomicBool,
    pub progress: &'a (dyn Fn(u64) + Sync),
}

pub fn copy_file(src: &Path, dst: &Path, o: &Opts) -> Result<Outcome, String> {
    // Never open an online-only cloud file: that would make OneDrive/iCloud download it first.
    ensure_local(src)?;
    let io = |e: std::io::Error| format!("{e}");
    let m0 = fs::metadata(src).map_err(|e| format!("cannot read source: {e}"))?;
    let size = m0.len();
    let src_mtime = mtime_of(&m0);
    if let Some(p) = dst.parent() {
        fs::create_dir_all(p).map_err(io)?;
    }

    let in_place = will_delta(dst, size, o.delta);
    let work = if in_place { dst.to_path_buf() } else { part_path(dst) };
    if in_place {
        make_writable(dst);
    }

    let mut s = File::open(src).map_err(io)?;
    let mut w = OpenOptions::new().read(true).write(true).create(true).truncate(false).open(&work).map_err(io)?;
    let wlen = w.metadata().map_err(io)?.len();

    let mut hasher = blake3::Hasher::new();
    let mut sb = vec![0u8; BLOCK];
    let mut wb = if wlen > 0 { vec![0u8; BLOCK] } else { vec![] };
    let mut off: u64 = 0;
    let mut written: u64 = 0;
    loop {
        if o.cancel.load(Ordering::Relaxed) {
            return Err(CANCELLED.into());
        }
        let n = read_full(&mut s, &mut sb).map_err(io)?;
        if n == 0 {
            break;
        }
        hasher.update(&sb[..n]);
        let same = off + n as u64 <= wlen && {
            w.seek(SeekFrom::Start(off)).map_err(io)?;
            read_full(&mut w, &mut wb[..n]).map_err(io)? == n && wb[..n] == sb[..n]
        };
        if !same {
            w.seek(SeekFrom::Start(off)).map_err(io)?;
            for chunk in sb[..n].chunks(SLICE) {
                o.throttle.consume(chunk.len() as u64, o.cancel);
                if o.cancel.load(Ordering::Relaxed) {
                    return Err(CANCELLED.into());
                }
                w.write_all(chunk).map_err(io)?;
                written += chunk.len() as u64;
            }
        }
        off += n as u64;
        (o.progress)(n as u64);
    }
    w.set_len(off).map_err(io)?;
    w.sync_all().map_err(io)?;
    drop(w);
    drop(s);

    // The source must not have changed while we read it.
    let m1 = fs::metadata(src).map_err(|e| format!("source vanished during transfer: {e}"))?;
    if m1.len() != size || mtime_of(&m1) != src_mtime || off != size {
        return Err("source changed during transfer; it will be retried".into());
    }

    if let Ok(t) = m0.modified() {
        // filetime marks this deprecated only on toolchains newer than our MSRV (1.94), where std::fs::set_times
        // exists; keep filetime (it sets times without needing write access) until the MSRV moves up.
        #[allow(deprecated)]
        let _ = filetime::set_file_mtime(&work, filetime::FileTime::from_system_time(t));
    }
    #[cfg(unix)]
    {
        let _ = fs::set_permissions(&work, m0.permissions());
    }

    if !in_place {
        if dst.exists() {
            make_writable(dst);
        }
        fs::rename(&work, dst).map_err(|e| format!("cannot replace destination: {e}"))?;
    }

    let hash = hasher.finalize().to_hex().to_string();
    if o.verify {
        let check = hash_file(dst, o.cancel, None)?;
        if check != hash {
            return Err(format!("{VERIFY_FAILED}: checksum of the copy does not match the source"));
        }
    }
    let dst_mtime = fs::metadata(dst).map(|m| mtime_of(&m)).map_err(io)?;
    Ok(Outcome { hash, size, written, src_mtime, dst_mtime, verified: o.verify })
}

/// Copy with one retry from scratch if verification fails.
pub fn copy_verified(src: &Path, dst: &Path, o: &Opts) -> Result<Outcome, String> {
    match copy_file(src, dst, o) {
        Err(e) if e.starts_with(VERIFY_FAILED) => {
            let _ = fs::remove_file(part_path(dst));
            let retry = Opts { delta: false, ..*o };
            copy_file(src, dst, &retry)
        }
        r => r,
    }
}

/// Copy between any two stores (at least one remote): streamed, throttled and hashed on the way,
/// then optionally verified by reading the destination back. No delta or resume: remote services
/// replace whole files.
pub fn copy_stores(src: &dyn Store, sp: &str, dst: &dyn Store, dp: &str, o: &Opts) -> Result<Outcome, String> {
    let m0 = src.stat(sp)?.ok_or("the source file disappeared")?;
    let reader = src.open_read(sp)?;
    let mut tap = Tap { inner: reader, hasher: blake3::Hasher::new(), count: 0, throttle: o.throttle, cancel: o.cancel, progress: o.progress };
    let res = dst.write(dp, &mut tap, m0.size, m0.mtime);
    if o.cancel.load(Ordering::Relaxed) {
        return Err(CANCELLED.into());
    }
    let dm = res?;
    if tap.count != m0.size {
        return Err("source changed during transfer; it will be retried".into());
    }
    let hash = tap.hasher.finalize().to_hex().to_string();
    drop(tap);
    if src.stat(sp)? != Some(m0) {
        return Err("source changed during transfer; it will be retried".into());
    }
    if o.verify {
        let check = store::hash(dst, dp, o.cancel, Some(o.throttle))?;
        if check != hash {
            return Err(format!("{VERIFY_FAILED}: checksum of the copy does not match the source"));
        }
    }
    Ok(Outcome { hash, size: m0.size, written: m0.size, src_mtime: m0.mtime, dst_mtime: dm.mtime, verified: o.verify })
}

/// `copy_stores` with one retry if verification fails.
pub fn copy_stores_verified(src: &dyn Store, sp: &str, dst: &dyn Store, dp: &str, o: &Opts) -> Result<Outcome, String> {
    match copy_stores(src, sp, dst, dp, o) {
        Err(e) if e.starts_with(VERIFY_FAILED) => copy_stores(src, sp, dst, dp, o),
        r => r,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn opts<'a>(t: &'a Throttle, c: &'a AtomicBool) -> Opts<'a> {
        Opts { delta: true, verify: true, throttle: t, cancel: c, progress: &|_| {} }
    }

    #[test]
    fn ordinary_files_are_never_treated_as_online_only() {
        // A false positive here would block every sync, so pin the common case down.
        use crate::engine::util::{ensure_local, online_only};
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("plain.txt");
        fs::write(&f, b"hello").unwrap();
        assert!(!online_only(&f));
        assert!(ensure_local(&f).is_ok());
        assert!(!online_only(d.path()));
        // A missing file isn't "online-only" either; the normal open error reports it.
        assert!(!online_only(&d.path().join("missing")));
    }

    #[test]
    fn delta_writes_only_changed_blocks() {
        let d = tempfile::tempdir().unwrap();
        let (a, b) = (d.path().join("a.bin"), d.path().join("b.bin"));
        let mut data: Vec<u8> = (0..10 * BLOCK).map(|i| (i * 31 % 251) as u8).collect();
        fs::write(&a, &data).unwrap();
        let (t, c) = (Throttle::new(0), AtomicBool::new(false));
        let first = copy_verified(&a, &b, &opts(&t, &c)).unwrap();
        assert_eq!(first.written, data.len() as u64);
        // Change one byte in block 7.
        data[7 * BLOCK + 10] ^= 0xFF;
        fs::write(&a, &data).unwrap();
        let second = copy_verified(&a, &b, &opts(&t, &c)).unwrap();
        assert_eq!(second.written, BLOCK as u64);
        assert_eq!(fs::read(&b).unwrap(), data);
        assert!(second.verified);
    }

    #[test]
    fn resumes_partial() {
        let d = tempfile::tempdir().unwrap();
        let (a, b) = (d.path().join("a.bin"), d.path().join("b.bin"));
        let data: Vec<u8> = (0..3 * BLOCK + 5).map(|i| (i % 7) as u8).collect();
        fs::write(&a, &data).unwrap();
        fs::write(part_path(&b), &data[..2 * BLOCK]).unwrap(); // interrupted earlier
        let (t, c) = (Throttle::new(0), AtomicBool::new(false));
        let r = copy_verified(&a, &b, &opts(&t, &c)).unwrap();
        assert_eq!(r.written, (BLOCK + 5) as u64);
        assert_eq!(fs::read(&b).unwrap(), data);
        assert!(!part_path(&b).exists());
    }
}
