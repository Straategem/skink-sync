//! Storage locations. A job syncs two `Store`s: a folder on this computer (`local`) or a remote
//! service reached through a saved `Connection` (SFTP, FTP/FTPS, WebDAV, S3, Google Drive, Dropbox,
//! OneDrive).
//!
//! Paths given to a store are *relative* to its root and always use `/` (e.g. `docs/a.txt`; `""` is
//! the root itself). Names that start with `.skink` or end with `.skinkpart` are Skink Sync's own
//! files: `walk` never reports them, except inside an explicitly requested prefix such as
//! `.skink-versions`.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use serde::{Deserialize, Serialize};

use super::throttle::Throttle;
use super::util::{read_full, CANCELLED};

pub mod local;
pub mod secrets;
pub mod sftp;
pub mod ftp;
pub mod webdav;
pub mod s3;
pub mod imap;
pub mod pop3;
pub mod oauth;
pub mod gdrive;
pub mod dropbox;
pub mod onedrive;

/// Locations on a connection are written `remote://<connection id>/<path>`.
pub const REMOTE_PREFIX: &str = "remote://";

/// Size and modification time of a file. `mtime` is nanoseconds since the Unix epoch; a store that
/// only knows seconds (or milliseconds) multiplies up. It only has to be *stable*: the engine
/// compares it with the value it recorded after its own write.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Meta {
    pub size: u64,
    pub mtime: i64,
}

/// One result of `Store::walk`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Item {
    File { rel: String, size: u64, mtime: i64 },
    /// A folder that could not be listed. Its contents are left alone (never treated as deleted).
    Unreadable(String),
}

pub trait Store: Send + Sync {
    /// Human description for messages, e.g. `"C:\Users\Kim\Docs"` or `"My NAS (SFTP) /backup"`.
    fn describe(&self) -> String;

    /// The root as a local path, for stores that are folders on this computer. Enables the
    /// watcher, block-level (delta) copies and resume.
    fn local_root(&self) -> Option<&Path> {
        None
    }

    /// Check that the root exists and is a folder (create nothing). Error text is shown to the user.
    fn check_root(&self) -> Result<(), String>;

    /// List every file below `prefix` (`""` = whole store), depth first. Children whose name is
    /// internal (`.skink*`, `*.skinkpart`) are skipped. `skip_dir(rel, name)` returning true prunes
    /// a folder. Must poll `cancel` and return `Err(CANCELLED)` when it is set.
    fn walk(
        &self,
        prefix: &str,
        cancel: &AtomicBool,
        skip_dir: &dyn Fn(&str, &str) -> bool,
        out: &mut dyn FnMut(Item),
    ) -> Result<(), String>;

    /// Metadata of a file, `Ok(None)` if it does not exist (or is a folder).
    fn stat(&self, rel: &str) -> Result<Option<Meta>, String>;

    /// Whether sizes from `walk` are exact byte counts. IMAP servers only estimate them (an
    /// e-mail store reports the exact size from `stat`), so comparisons must not trust them.
    fn sizes_exact(&self) -> bool {
        true
    }

    /// Stream a file's contents.
    fn open_read(&self, rel: &str) -> Result<Box<dyn Read + Send + '_>, String>;

    /// Create or replace a file with exactly `size` bytes from `src`, creating parent folders.
    /// Should be atomic where the service allows (write a temporary `.name.skinkpart` then
    /// rename); object stores (S3, cloud drives) are atomic per upload anyway. Set the file's
    /// modification time to `mtime` when the service supports it. Returns the metadata as the
    /// store now reports it (what `walk`/`stat` will return next time).
    fn write(&self, rel: &str, src: &mut dyn Read, size: u64, mtime: i64) -> Result<Meta, String>;

    /// Delete a file. Deleting a missing file is not an error.
    fn delete(&self, rel: &str) -> Result<(), String>;

    /// Move/rename a file within the store, creating the target's parent folders. The target does
    /// not exist (callers check).
    fn rename(&self, from: &str, to: &str) -> Result<(), String>;

    /// Whether a folder exists. Object stores without real folders return whether any file has
    /// this prefix.
    fn dir_exists(&self, rel: &str) -> bool;

    /// Remove a folder if it is empty. `Ok(false)` if it was not removed (not empty, or the store
    /// has no real folders).
    fn remove_empty_dir(&self, rel: &str) -> Result<bool, String>;

    /// Names of the sub-folders of `rel` (one level), for the folder browser in the UI.
    fn list_dirs(&self, rel: &str) -> Result<Vec<String>, String>;

    /// Create a folder (and parents). Used by the folder browser's "New folder".
    fn create_dir(&self, rel: &str) -> Result<(), String>;
}

/// Keeps the root relative path `"a/b"` + child name joined with `/`.
pub fn join(rel: &str, name: &str) -> String {
    if rel.is_empty() {
        name.to_string()
    } else if name.is_empty() {
        rel.to_string()
    } else {
        format!("{}/{}", rel.trim_end_matches('/'), name)
    }
}

/// Parent folder of a relative path (`""` for top-level files).
pub fn parent(rel: &str) -> &str {
    rel.rfind('/').map(|i| &rel[..i]).unwrap_or("")
}

/// Name of the temporary file used while writing `rel`.
pub fn part_rel(rel: &str) -> String {
    let (dir, name) = match rel.rfind('/') {
        Some(i) => (&rel[..i], &rel[i + 1..]),
        None => ("", rel),
    };
    join(dir, &format!(".{name}.skinkpart"))
}

/// BLAKE3 of a file in any store.
pub fn hash(store: &dyn Store, rel: &str, cancel: &AtomicBool, throttle: Option<&Throttle>) -> Result<String, String> {
    if let Some(root) = store.local_root() {
        return super::util::hash_file(&super::util::abs(root, rel), cancel, throttle);
    }
    let mut r = store.open_read(rel)?;
    let mut h = blake3::Hasher::new();
    let mut buf = vec![0u8; 256 * 1024];
    loop {
        if cancel.load(Ordering::Relaxed) {
            return Err(CANCELLED.into());
        }
        let n = read_full(&mut r, &mut buf).map_err(|e| format!("{rel}: {e}"))?;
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

/// A reader that hashes, counts, throttles and reports what passes through it.
pub struct Tap<'a, R: Read> {
    pub inner: R,
    pub hasher: blake3::Hasher,
    pub count: u64,
    pub throttle: &'a Throttle,
    pub cancel: &'a AtomicBool,
    pub progress: &'a (dyn Fn(u64) + Sync),
}

impl<R: Read> Read for Tap<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.cancel.load(Ordering::Relaxed) {
            // Not ErrorKind::Interrupted: io::copy would retry forever.
            return Err(std::io::Error::other(CANCELLED));
        }
        // Keep each read small so the bandwidth limit stays smooth.
        let len = buf.len().min(64 * 1024);
        let n = self.inner.read(&mut buf[..len])?;
        if n > 0 {
            self.throttle.consume(n as u64, self.cancel);
            self.hasher.update(&buf[..n]);
            self.count += n as u64;
            (self.progress)(n as u64);
        }
        Ok(n)
    }
}

// ---------------------------------------------------------------------------------------------
// Connections (saved remote services)
// ---------------------------------------------------------------------------------------------

/// A saved remote service. Secrets (passwords, keys, tokens) are not stored here but in the
/// system keychain under the connection's id (see `secrets`).
#[derive(Clone, Debug, Serialize, Deserialize, Default, PartialEq)]
#[serde(default)]
pub struct Connection {
    pub id: String,
    pub name: String,
    /// sftp | ftp | ftps | webdav | s3 | gdrive | dropbox | onedrive
    pub kind: String,
    /// Host name (sftp/ftp/ftps), full base URL (webdav), endpoint URL (s3, empty = AWS).
    pub host: String,
    /// 0 = the protocol's default.
    pub port: u16,
    pub username: String,
    /// Kind-specific settings, e.g. s3: `bucket`, `region`, `path_style` ("1");
    /// sftp: `key_file`; ftps: `implicit` ("1"); gdrive/dropbox/onedrive: `account` (shown name).
    pub options: std::collections::BTreeMap<String, String>,
}

impl Connection {
    pub fn opt(&self, k: &str) -> &str {
        self.options.get(k).map(|s| s.as_str()).unwrap_or("")
    }
    pub fn kind_label(&self) -> &'static str {
        match self.kind.as_str() {
            "sftp" => "SFTP",
            "ftp" => "FTP",
            "ftps" => "FTPS",
            "webdav" => "WebDAV",
            "s3" => "S3",
            "imap" => "IMAP",
            "pop3" => "POP3",
            "gdrive" => "Google Drive",
            "dropbox" => "Dropbox",
            "onedrive" => "OneDrive",
            _ => "Remote",
        }
    }
}

/// Secrets of a connection, kept in the system keychain as JSON. Only the fields a kind needs
/// are set.
#[derive(Clone, Debug, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct Secret {
    /// sftp/ftp/ftps/webdav password, or sftp key passphrase.
    pub password: String,
    /// s3 secret access key.
    pub secret_key: String,
    /// OAuth refresh token (gdrive/dropbox/onedrive).
    pub refresh_token: String,
}

/// Where a job side points.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Location {
    Local(PathBuf),
    Remote { conn: String, path: String },
}

impl Location {
    pub fn parse(s: &str) -> Location {
        let s = s.trim();
        if let Some(rest) = s.strip_prefix(REMOTE_PREFIX) {
            let (conn, path) = rest.split_once('/').unwrap_or((rest, ""));
            Location::Remote { conn: conn.to_string(), path: path.trim_matches('/').to_string() }
        } else {
            Location::Local(PathBuf::from(s))
        }
    }
    pub fn format(conn: &str, path: &str) -> String {
        format!("{REMOTE_PREFIX}{conn}/{}", path.trim_matches('/'))
    }
}

/// Open a store for a connection at `path` (relative to the service's top level).
pub fn open_remote(c: &Connection, path: &str) -> Result<Box<dyn Store>, String> {
    let secret = secrets::load(&c.id);
    let path = path.trim_matches('/').to_string();
    match c.kind.as_str() {
        "sftp" => sftp::open(c, &secret, &path),
        "ftp" | "ftps" => ftp::open(c, &secret, &path),
        "webdav" => webdav::open(c, &secret, &path),
        "s3" => s3::open(c, &secret, &path),
        "imap" => imap::open(c, &secret, &path),
        "pop3" => pop3::open(c, &secret, &path),
        "gdrive" => gdrive::open(c, &secret, &path),
        "dropbox" => dropbox::open(c, &secret, &path),
        "onedrive" => onedrive::open(c, &secret, &path),
        k => Err(format!("Unknown connection type \"{k}\"")),
    }
}

/// Open the store a job side points to.
pub fn open(location: &str, connections: &[Connection]) -> Result<Box<dyn Store>, String> {
    match Location::parse(location) {
        Location::Local(p) => Ok(Box::new(local::Local::new(p))),
        Location::Remote { conn, path } => {
            let c = connections
                .iter()
                .find(|c| c.id == conn)
                .ok_or("This job uses a connection that no longer exists. Edit the job and pick a location again.")?;
            open_remote(c, &path)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn locations() {
        assert_eq!(
            Location::parse("remote://abc/Backups/Docs/"),
            Location::Remote { conn: "abc".into(), path: "Backups/Docs".into() }
        );
        assert_eq!(Location::parse("remote://abc"), Location::Remote { conn: "abc".into(), path: "".into() });
        assert_eq!(Location::parse("C:\\Users\\Kim"), Location::Local(PathBuf::from("C:\\Users\\Kim")));
        assert_eq!(Location::format("abc", "/x/y/"), "remote://abc/x/y");
        assert_eq!(part_rel("a/b.txt"), "a/.b.txt.skinkpart");
        assert_eq!(part_rel("b.txt"), ".b.txt.skinkpart");
        assert_eq!(parent("a/b/c.txt"), "a/b");
        assert_eq!(join("", "x"), "x");
    }
}
