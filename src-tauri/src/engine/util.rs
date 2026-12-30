use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use super::throttle::Throttle;

/// Why a '/'-separated relative path is unsafe to use on this computer, or `None` if it is safe.
///
/// File names come from servers and cloud services we do not control. A name must never be able
/// to leave the job's folder: `..` climbs out, and on Windows a `\\` inside a name is a
/// separator, `C:x` or `\\?\\` replaces the whole path, `:` opens an NTFS alternate data
/// stream, and `CON`/`NUL`/… are devices. Such names are skipped (and reported), never synced.
pub fn unsafe_rel(rel: &str) -> Option<&'static str> {
    if rel.starts_with('/') {
        return Some("absolute path");
    }
    for seg in rel.split('/') {
        if seg.is_empty() {
            continue;
        }
        if seg == "." || seg == ".." {
            return Some("contains . or ..");
        }
        if seg.chars().any(|c| c.is_control()) {
            return Some("contains control characters");
        }
        if cfg!(windows) {
            if seg.chars().any(|c| matches!(c, '\\' | ':' | '<' | '>' | '"' | '|' | '?' | '*')) {
                return Some("contains characters Windows does not allow in file names");
            }
            if seg.ends_with('.') || seg.ends_with(' ') {
                return Some("ends with a dot or space (not allowed on Windows)");
            }
            let stem = seg.split('.').next().unwrap_or("").trim_end().to_ascii_uppercase();
            let reserved = matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
                || ((stem.starts_with("COM") || stem.starts_with("LPT")) && stem.len() == 4 && stem.as_bytes()[3].is_ascii_digit());
            if reserved {
                return Some("is a reserved Windows device name");
            }
        }
    }
    None
}

/// Join a '/'-separated relative path onto a root.
///
/// Defence in depth: callers only pass names that passed [`unsafe_rel`] at scan time, but this
/// still guarantees the result stays inside `root` — `.`/`..` segments are dropped and any
/// segment that would be interpreted specially is replaced by a harmless name.
pub fn abs(root: &Path, rel: &str) -> PathBuf {
    let mut p = root.to_path_buf();
    for c in rel.split('/') {
        if c.is_empty() || c == "." || c == ".." {
            continue;
        }
        if unsafe_rel(c).is_some() {
            p.push(format!("_unsafe_{}", &blake3::hash(c.as_bytes()).to_hex()[..12]));
        } else {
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

/// Error text for a cloud placeholder whose contents aren't on this computer. The UI recognises
/// the `online-only` prefix and offers "Keep on this device".
pub const ONLINE_ONLY: &str = "online-only: stored in the cloud, not on this computer";

/// True when `path` is a cloud placeholder whose contents aren't on this computer: OneDrive
/// "Files On-Demand" online-only files on Windows, iCloud "dataless" files on macOS. Opening one
/// makes the cloud provider download it first — possibly many GB, outside Skink Sync's bandwidth
/// limit, on every run — so Skink Sync reports it instead. Reading attributes downloads nothing.
pub fn online_only(path: &Path) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const RECALL_ON_OPEN: u32 = 0x0004_0000;
        const RECALL_ON_DATA_ACCESS: u32 = 0x0040_0000;
        fs::symlink_metadata(path).map(|m| m.file_attributes() & (RECALL_ON_OPEN | RECALL_ON_DATA_ACCESS) != 0).unwrap_or(false)
    }
    #[cfg(target_os = "macos")]
    {
        use std::os::macos::fs::MetadataExt;
        const SF_DATALESS: u32 = 0x4000_0000;
        fs::symlink_metadata(path).map(|m| m.st_flags() & SF_DATALESS != 0).unwrap_or(false)
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        let _ = path;
        false
    }
}

/// Refuse to open an online-only file (see [`online_only`]) instead of triggering a download.
pub fn ensure_local(path: &Path) -> Result<(), String> {
    if online_only(path) {
        Err(ONLINE_ONLY.into())
    } else {
        Ok(())
    }
}

/// BLAKE3 checksum of a file, as hex. Optionally throttled (counts bytes read).
pub fn hash_file(path: &Path, cancel: &AtomicBool, throttle: Option<&Throttle>) -> Result<String, String> {
    ensure_local(path)?;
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

#[cfg(test)]
mod unsafe_rel_tests {
    use super::*;

    #[test]
    fn hostile_names_are_refused() {
        for bad in ["../x", "a/../../x", "./a", "/etc/passwd", "a/\u{0}b", "a/b\nc"] {
            assert!(unsafe_rel(bad).is_some(), "{bad:?} should be refused");
        }
        for ok in ["a.txt", "Docs/Report 2024.pdf", "Ünïcødé/日本.txt", "a/.hidden", "INBOX/x@y.eml"] {
            assert!(unsafe_rel(ok).is_none(), "{ok:?} should be fine");
        }
        if cfg!(windows) {
            for bad in ["..\\..\\x", "C:x", "a/b:stream", "CON", "nul.txt", "a/com1.log", "trailing.", "x/space "] {
                assert!(unsafe_rel(bad).is_some(), "{bad:?} should be refused on Windows");
            }
        }
    }

    #[test]
    fn abs_never_leaves_the_root() {
        let root = Path::new("/r");
        for rel in ["../x", "a/../../x", "..\\..\\x", "C:x", "a/b"] {
            let p = abs(root, rel);
            assert!(p.starts_with(root), "{rel:?} escaped to {p:?}");
            assert!(!p.components().any(|c| matches!(c, std::path::Component::ParentDir)));
        }
    }
}
