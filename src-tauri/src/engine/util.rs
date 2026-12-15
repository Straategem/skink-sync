use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use super::throttle::Throttle;

/// Join a '/'-separated relative path onto a root.
pub fn abs(root: &Path, rel: &str) -> PathBuf {
    let mut p = root.to_path_buf();
    for c in rel.split('/') {
        if !c.is_empty() {
            p.push(c);
        }
    }
    p
}

/// '/'-separated path of `path` relative to `root`.
pub fn rel_of(root: &Path, path: &Path) -> String {
    let r = path.strip_prefix(root).unwrap_or(path);
    r.components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join("/")
}

pub fn to_nanos(t: SystemTime) -> i64 {
    match t.duration_since(UNIX_EPOCH) {
        Ok(d) => d.as_nanos() as i64,
        Err(e) => -(e.duration().as_nanos() as i64),
    }
}

pub fn mtime_of(md: &fs::Metadata) -> i64 {
    md.modified().map(to_nanos).unwrap_or(0)
}

pub fn now_ms() -> i64 {
    to_nanos(SystemTime::now()) / 1_000_000
}

/// Files and folders Skink Sync itself creates; never synchronised or watched.
pub fn is_internal(name: &str) -> bool {
    name.starts_with(".skink") || name.ends_with(".skinkpart")
}

pub fn path_is_internal(p: &Path) -> bool {
    p.components().any(|c| is_internal(&c.as_os_str().to_string_lossy()))
}

/// Read until the buffer is full or EOF.
pub fn read_full(r: &mut impl Read, buf: &mut [u8]) -> io::Result<usize> {
    let mut n = 0;
    while n < buf.len() {
        match r.read(&mut buf[n..]) {
            Ok(0) => break,
            Ok(k) => n += k,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(n)
}

pub const CANCELLED: &str = "cancelled";

/// BLAKE3 checksum of a file, as hex. Optionally throttled (counts bytes read).
pub fn hash_file(path: &Path, cancel: &AtomicBool, throttle: Option<&Throttle>) -> Result<String, String> {
    let mut f = File::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut h = blake3::Hasher::new();
    let mut buf = vec![0u8; 256 * 1024];
    loop {
        if cancel.load(Ordering::Relaxed) {
            return Err(CANCELLED.into());
        }
        let n = read_full(&mut f, &mut buf).map_err(|e| format!("{}: {e}", path.display()))?;
        if n == 0 {
            break;
        }
        if let Some(t) = throttle {
            t.consume(n as u64, cancel);
        }
        h.update(&buf[..n]);
    }
    Ok(h.finalize().to_hex().to_string())
}

/// Clear the read-only flag so the file can be replaced or removed.
pub fn make_writable(p: &Path) {
    if let Ok(md) = fs::metadata(p) {
        let mut perm = md.permissions();
        if perm.readonly() {
            #[allow(clippy::permissions_set_readonly_false)]
            perm.set_readonly(false);
            let _ = fs::set_permissions(p, perm);
        }
    }
}

pub fn fmt_bytes(b: u64) -> String {
    const U: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut v = b as f64;
    let mut i = 0;
    while v >= 1024.0 && i < U.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 { format!("{b} B") } else { format!("{v:.1} {}", U[i]) }
}
