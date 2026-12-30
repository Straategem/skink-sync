//! SFTP (SSH file transfer) through libssh2.
//!
//! Sessions are pooled: the engine calls a store from several threads at once, and each operation
//! borrows one session for its duration. A pooled session that turns out to be dead (server
//! restart, idle timeout, network change) is replaced by a fresh one once, transparently.
//!
//! The pool, the TCP connect helper and the timeouts here are shared with `ftp.rs`.

use std::io::{BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::Duration;

use ssh2::{ErrorCode, FileStat, OpenFlags, OpenType, Session};

use super::{join, parent, part_rel, Connection, Item, Meta, Secret, Store};
use crate::engine::util::{is_internal, read_full, CANCELLED};

/// How long to wait for a server to accept a connection.
pub(super) const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);
/// How long any single network read or write may stall before the operation fails.
pub(super) const IO_TIMEOUT: Duration = Duration::from_secs(60);
/// Sessions kept open between operations (the engine uses up to ~4 threads, plus readers).
const MAX_IDLE: usize = 6;
/// Transfer buffer: large enough for libssh2 to pipeline several SFTP packets per call.
const BUF: usize = 256 * 1024;

// ---------------------------------------------------------------------------------------------
// Shared with ftp.rs: failure kinds, session pool, TCP connect.
// ---------------------------------------------------------------------------------------------

/// Why an operation on a session failed.
#[derive(Debug)]
pub(super) enum Fail {
    /// The connection itself broke (or its state is unknown): drop the session; the operation may
    /// be retried once on a fresh session if nothing irreversible happened yet.
    Conn(String),
    /// The server refused or the operation failed for another reason; the session is still fine.
    Op(String),
}

impl Fail {
    pub(super) fn text(self) -> String {
        match self {
            Fail::Conn(s) | Fail::Op(s) => s,
        }
    }
}

type Opener<S> = Box<dyn Fn() -> Result<S, String> + Send + Sync>;

/// A small pool of logged-in sessions.
pub(super) struct Pool<S> {
    idle: Mutex<Vec<S>>,
    open: Opener<S>,
}

impl<S: Send> Pool<S> {
    pub(super) fn new(open: Opener<S>) -> Self {
        Self { idle: Mutex::new(Vec::new()), open }
    }

    fn idle(&self) -> std::sync::MutexGuard<'_, Vec<S>> {
        self.idle.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// A pooled session (`true`) or a newly opened one (`false`).
    pub(super) fn take(&self) -> Result<(S, bool), String> {
        if let Some(s) = self.idle().pop() {
            return Ok((s, true));
        }
        Ok(((self.open)()?, false))
    }

    /// Return a healthy session to the pool.
    pub(super) fn give(&self, s: S) {
        let mut idle = self.idle();
        if idle.len() < MAX_IDLE {
            idle.push(s);
        }
    }

    /// Run `f` on a session and keep the session (e.g. for a reader that streams from it). If a
    /// pooled session turns out dead and `retry_ok()` allows it, the other idle sessions are
    /// dropped too (they are probably just as stale) and `f` runs once more on a fresh session.
    pub(super) fn take_with<T>(
        &self,
        retry_ok: &dyn Fn() -> bool,
        mut f: impl FnMut(&mut S) -> Result<T, Fail>,
    ) -> Result<(S, T), Fail> {
        let (mut s, pooled) = self.take().map_err(Fail::Conn)?;
        match f(&mut s) {
            Ok(v) => Ok((s, v)),
            Err(Fail::Op(e)) => {
                self.give(s);
                Err(Fail::Op(e))
            }
            Err(Fail::Conn(e)) => {
                drop(s);
                if !pooled || !retry_ok() {
                    return Err(Fail::Conn(e));
                }
                self.idle().clear();
                let mut s = (self.open)().map_err(Fail::Conn)?;
                match f(&mut s) {
                    Ok(v) => Ok((s, v)),
                    Err(Fail::Op(e)) => {
                        self.give(s);
                        Err(Fail::Op(e))
                    }
                    Err(e) => Err(e),
                }
            }
        }
    }

    /// Run `f` on a session, then return the session to the pool.
    pub(super) fn run<T>(&self, retry_ok: &dyn Fn() -> bool, f: impl FnMut(&mut S) -> Result<T, Fail>) -> Result<T, Fail> {
        let (s, v) = self.take_with(retry_ok, f)?;
        self.give(s);
        Ok(v)
    }
}

pub(super) fn always() -> bool {
    true
}

/// Open a TCP connection with a timeout, with error text a user understands.
pub(super) fn tcp_connect(host: &str, port: u16) -> Result<TcpStream, String> {
    let host = host.trim();
    if host.is_empty() {
        return Err("No server address is set for this connection".into());
    }
    let shown = if host.contains(':') { format!("[{host}]:{port}") } else { format!("{host}:{port}") };
    let addrs: Vec<SocketAddr> = (host, port)
        .to_socket_addrs()
        .map_err(|_| format!("Could not find the server \"{host}\" (check the address)"))?
        .collect();
    let mut last = None;
    for a in &addrs {
        match TcpStream::connect_timeout(a, CONNECT_TIMEOUT) {
            Ok(s) => {
                let _ = s.set_nodelay(true);
                return Ok(s);
            }
            Err(e) => last = Some(e),
        }
    }
    let why = match last {
        None => "no address found".to_string(),
        Some(e) => match e.kind() {
            std::io::ErrorKind::ConnectionRefused => "connection refused".into(),
            std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock => "no answer".into(),
            _ => e.to_string(),
        },
    };
    Err(format!("Could not reach {shown} ({why})"))
}

/// Reads from `inner` and counts the bytes, so a writer knows whether its source was touched
/// (an operation can only be retried while nothing has been consumed).
pub(super) struct Counted<'a> {
    pub inner: &'a mut dyn Read,
    pub count: &'a std::cell::Cell<u64>,
}

impl Read for Counted<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.count.set(self.count.get() + n as u64);
        Ok(n)
    }
}

// ---------------------------------------------------------------------------------------------
// SFTP
// ---------------------------------------------------------------------------------------------

struct Sess {
    // Field order matters: the SFTP channel must close before the SSH session.
    sftp: ssh2::Sftp,
    _ssh: Session,
}

impl Drop for Sess {
    fn drop(&mut self) {
        // Closing the SFTP channel waits for the server's reply; some servers are slow to send
        // it (or never do). Don't let a teardown hold up the caller for the full I/O timeout.
        self._ssh.set_timeout(2000);
        let _ = self._ssh.disconnect(None, "bye", None);
    }
}

struct Cfg {
    host: String,
    port: u16,
    user: String,
    password: String,
    key_file: String,
    /// Pinned server host-key fingerprint ("SHA256:…"). Empty = not pinned yet (trust on first use).
    host_key: String,
}

/// OpenSSH-style fingerprint of a server host key: `SHA256:` + base64 (no padding) of the key's
/// SHA-256. This is what you compare to pin a server and catch a key that has changed under you.
pub(super) fn fingerprint(key: &[u8]) -> String {
    use base64::Engine;
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(key);
    format!("SHA256:{}", base64::engine::general_purpose::STANDARD_NO_PAD.encode(digest))
}

/// Answers every keyboard-interactive prompt with the password (servers that only offer
/// "keyboard-interactive" instead of "password").
struct Answer<'a>(&'a str);

impl ssh2::KeyboardInteractivePrompt for Answer<'_> {
    fn prompt<'b>(&mut self, _user: &str, _instructions: &str, prompts: &[ssh2::Prompt<'b>]) -> Vec<String> {
        prompts.iter().map(|_| self.0.to_string()).collect()
    }
}

const KEY_UNSUPPORTED: &str = "This key file cannot be used on Windows yet. Use an RSA key in PEM format \
     without a passphrase (ssh-keygen -t rsa -m PEM), or sign in with a password.";

/// libssh2 with Windows' own crypto (WinCNG) only reads unencrypted RSA keys in PEM format:
/// OpenSSH-format, Ed25519, ECDSA and passphrase-protected keys all fail at sign-in.
fn windows_can_use_key(pem: &str) -> bool {
    pem.contains("-----BEGIN RSA PRIVATE KEY-----") && !pem.contains("ENCRYPTED")
}

fn connect(c: &Cfg) -> Result<Sess, String> {
    let tcp = tcp_connect(&c.host, c.port)?;
    let at = format!("{}:{}", c.host.trim(), c.port);
    let mut ssh = Session::new().map_err(|e| format!("Could not start SSH: {}", e.message()))?;
    ssh.set_tcp_stream(tcp);
    // libssh2 switches the socket to non-blocking and applies this to every blocking call.
    ssh.set_timeout(IO_TIMEOUT.as_millis() as u32);
    ssh.handshake().map_err(|e| format!("Could not start a secure session with {at} ({})", e.message()))?;

    // Host-key pinning (trust on first use): the server's key is remembered the first time the
    // connection is saved; if it ever differs, refuse — the server was reinstalled, or something is
    // impersonating it. We never sign in (never send the password or key) to a server we can't trust.
    if c.host_key.is_empty() {
        // Never send a password or key to a server whose identity has not been recorded first.
        return Err(format!(
            "Skink Sync has not recorded the identity of {at} yet, so it will not sign in. \
             It is recorded automatically when the server can be reached; open the connection in \
             Settings → Connections and save it again if this persists."
        ));
    }
    {
        let got = ssh.host_key().map(|(k, _)| fingerprint(k));
        if got.as_deref() != Some(c.host_key.as_str()) {
            return Err(format!(
                "The identity of {at} has changed since this connection was saved. Expected {}, got {}. \
                 If the server was deliberately rebuilt, remove and re-add the connection; otherwise do not continue.",
                c.host_key,
                got.as_deref().unwrap_or("no key")
            ));
        }
    }

    let user = c.user.as_str();
    if !c.key_file.is_empty() {
        let key = Path::new(&c.key_file);
        if !key.is_file() {
            return Err(format!("The key file \"{}\" was not found", c.key_file));
        }
        if cfg!(windows) && !windows_can_use_key(&std::fs::read_to_string(key).unwrap_or_default()) {
            return Err(KEY_UNSUPPORTED.into());
        }
        let pub_file = PathBuf::from(format!("{}.pub", c.key_file));
        let pub_key = pub_file.is_file().then_some(pub_file.as_path());
        let pass = (!c.password.is_empty()).then_some(c.password.as_str());
        ssh.userauth_pubkey_file(user, pub_key, key, pass).map_err(|e| match e.code() {
            ErrorCode::Session(-16) => {
                "The key file could not be used: wrong passphrase, or a key type this computer does not support".to_string()
            }
            ErrorCode::Session(-18) | ErrorCode::Session(-19) => "The server rejected the user name or key".to_string(),
            _ => format!("Signing in to {at} failed ({})", e.message()),
        })?;
    } else {
        let res = ssh.userauth_password(user, &c.password);
        if res.is_err() && !ssh.authenticated() {
            let methods = ssh.auth_methods(user).unwrap_or("").to_string();
            if methods.contains("keyboard-interactive") {
                let _ = ssh.userauth_keyboard_interactive(user, &mut Answer(&c.password));
            }
        }
        if !ssh.authenticated() {
            return Err(match res {
                Err(e) if !matches!(e.code(), ErrorCode::Session(-18) | ErrorCode::Session(-33)) => {
                    format!("Signing in to {at} failed ({})", e.message())
                }
                _ => "The server rejected the user name or password".to_string(),
            });
        }
    }
    if !ssh.authenticated() {
        return Err("The server rejected the user name or password".into());
    }
    let sftp = ssh.sftp().map_err(|e| format!("The server does not offer SFTP ({})", e.message()))?;
    Ok(Sess { sftp, _ssh: ssh })
}

fn cfg_of(c: &Connection, s: &Secret) -> Cfg {
    Cfg {
        host: c.host.clone(),
        port: if c.port == 0 { 22 } else { c.port },
        user: c.username.clone(),
        password: s.password.clone(),
        key_file: c.opt("key_file").trim().to_string(),
        host_key: c.opt("host_key").trim().to_string(),
    }
}

/// Connect far enough to read the server's host-key fingerprint, for pinning a new connection.
/// No sign-in happens, so it works before any password/key is confirmed.
pub fn server_fingerprint(c: &Connection, s: &Secret) -> Result<String, String> {
    let cfg = cfg_of(c, s);
    let tcp = tcp_connect(&cfg.host, cfg.port)?;
    let mut ssh = Session::new().map_err(|e| format!("Could not start SSH: {}", e.message()))?;
    ssh.set_tcp_stream(tcp);
    ssh.set_timeout(IO_TIMEOUT.as_millis() as u32);
    ssh.handshake().map_err(|e| format!("Could not reach {}:{} ({})", cfg.host, cfg.port, e.message()))?;
    ssh.host_key().map(|(k, _)| fingerprint(k)).ok_or_else(|| "The server did not present a host key".to_string())
}

pub fn open(c: &Connection, s: &Secret, path: &str) -> Result<Box<dyn Store>, String> {
    let cfg = cfg_of(c, s);
    Ok(Box::new(Sftp {
        label: format!("{} (SFTP) /{}", c.name, path.trim_matches('/')),
        root: path.trim_matches('/').to_string(),
        pool: Pool::new(Box::new(move || connect(&cfg))),
    }))
}

pub struct Sftp {
    // Only read by `Store::describe`, which the app does not call yet.
    #[allow(dead_code)]
    label: String,
    root: String,
    pool: Pool<Sess>,
}

fn sftp_code(e: &ssh2::Error) -> Option<i32> {
    match e.code() {
        ErrorCode::SFTP(n) => Some(n),
        _ => None,
    }
}

fn missing(e: &ssh2::Error) -> bool {
    // NO_SUCH_FILE, NO_SUCH_PATH
    matches!(sftp_code(e), Some(2) | Some(10))
}

/// Classify an ssh2 error. SFTP status codes come from the server (session still usable);
/// libssh2 session errors mean the connection is broken or in an unknown state.
fn fail(e: ssh2::Error, what: &str) -> Fail {
    match sftp_code(&e) {
        Some(2) | Some(10) => Fail::Op(format!("{what}: not found")),
        Some(3) => Fail::Op(format!("{what}: permission denied")),
        Some(_) => Fail::Op(format!("{what}: {}", e.message())),
        None => Fail::Conn(format!("{what}: connection lost ({})", e.message())),
    }
}

fn io_fail(e: std::io::Error, what: &str) -> Fail {
    Fail::Conn(format!("{what}: {e}"))
}

fn meta(st: &FileStat) -> Meta {
    Meta { size: st.size.unwrap_or(0), mtime: st.mtime.unwrap_or(0) as i64 * 1_000_000_000 }
}

/// A regular file. Servers that send no permissions get the benefit of the doubt.
fn is_file(st: &FileStat) -> bool {
    st.perm.is_none() || st.is_file()
}

fn is_dir(st: &FileStat) -> bool {
    st.perm.is_some() && st.is_dir()
}

/// `mkdir -p` for a full (server-side) path.
fn mkdirs(s: &Sess, full: &str) -> Result<(), Fail> {
    if full.is_empty() || full == "." || full == "/" {
        return Ok(());
    }
    match s.sftp.stat(Path::new(full)) {
        Ok(st) if is_dir(&st) => return Ok(()),
        Ok(_) => return Err(Fail::Op(format!("cannot create folder {full}: a file has that name"))),
        Err(e) if missing(&e) => {}
        Err(e) => return Err(fail(e, full)),
    }
    mkdirs(s, parent(full))?;
    match s.sftp.mkdir(Path::new(full), 0o755) {
        Ok(()) => Ok(()),
        Err(e) => match s.sftp.stat(Path::new(full)) {
            // Created meanwhile by another thread.
            Ok(st) if is_dir(&st) => Ok(()),
            _ => Err(fail(e, &format!("cannot create folder {full}"))),
        },
    }
}

/// Streams a file; holds its session until dropped, then returns it to the pool if healthy.
struct Reader<'a> {
    file: Option<BufReader<ssh2::File>>,
    sess: Option<Sess>,
    pool: &'a Pool<Sess>,
    broken: bool,
}

impl Read for Reader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let r = self.file.as_mut().map(|f| f.read(buf)).unwrap_or(Ok(0));
        if r.is_err() {
            self.broken = true;
        }
        r
    }
}

impl Drop for Reader<'_> {
    fn drop(&mut self) {
        drop(self.file.take());
        if let Some(s) = self.sess.take() {
            if !self.broken {
                self.pool.give(s);
            }
        }
    }
}

impl Sftp {
    /// Server-side path of `rel` (relative to the login's home folder).
    fn full(&self, rel: &str) -> String {
        let p = join(&self.root, rel.trim_matches('/'));
        if p.is_empty() {
            ".".into()
        } else {
            p
        }
    }

    fn stat_in(&self, s: &Sess, rel: &str) -> Result<Option<Meta>, Fail> {
        match s.sftp.stat(Path::new(&self.full(rel))) {
            Ok(st) if is_file(&st) && !is_dir(&st) => Ok(Some(meta(&st))),
            Ok(_) => Ok(None),
            Err(e) if missing(&e) => Ok(None),
            Err(e) => Err(fail(e, rel)),
        }
    }

    fn write_in(&self, s: &Sess, rel: &str, src: &mut dyn Read, size: u64, mtime: i64) -> Result<Meta, Fail> {
        let (dst, part) = (self.full(rel), self.full(&part_rel(rel)));
        let flags = OpenFlags::WRITE | OpenFlags::CREATE | OpenFlags::TRUNCATE;
        let create = || s.sftp.open_mode(Path::new(&part), flags, 0o644, OpenType::File);
        let mut f = match create() {
            Ok(f) => f,
            Err(e) if missing(&e) || sftp_code(&e) == Some(4) => {
                mkdirs(s, parent(&dst))?;
                create().map_err(|e| fail(e, rel))?
            }
            Err(e) => return Err(fail(e, rel)),
        };
        let mut buf = vec![0u8; BUF];
        let mut n = 0u64;
        loop {
            let k = match read_full(&mut &mut *src, &mut buf) {
                Ok(k) => k,
                Err(e) => {
                    drop(f);
                    let _ = s.sftp.unlink(Path::new(&part));
                    return Err(Fail::Op(e.to_string()));
                }
            };
            if k == 0 {
                break;
            }
            f.write_all(&buf[..k]).map_err(|e| io_fail(e, rel))?;
            n += k as u64;
        }
        if n != size {
            drop(f);
            let _ = s.sftp.unlink(Path::new(&part));
            return Err(Fail::Op(format!("{rel}: expected {size} bytes, got {n}")));
        }
        if mtime >= 0 {
            let secs = (mtime / 1_000_000_000) as u64;
            let st = FileStat { size: None, uid: None, gid: None, perm: None, atime: Some(secs), mtime: Some(secs) };
            // Not fatal: `write` reports whatever time the server ends up with.
            let _ = f.setstat(st);
        }
        f.close().map_err(|e| fail(e, rel))?;
        drop(f);
        // SFTP v3 rename (OpenSSH) refuses to overwrite: remove the old file first.
        if let Err(e) = s.sftp.rename(Path::new(&part), Path::new(&dst), None) {
            let _ = s.sftp.unlink(Path::new(&dst));
            if s.sftp.rename(Path::new(&part), Path::new(&dst), None).is_err() {
                let _ = s.sftp.unlink(Path::new(&part));
                return Err(fail(e, &format!("cannot replace {rel}")));
            }
        }
        self.stat_in(s, rel)?.ok_or_else(|| Fail::Op(format!("{rel}: not found after writing")))
    }
}

impl Store for Sftp {
    fn describe(&self) -> String {
        self.label.clone()
    }

    fn check_root(&self) -> Result<(), String> {
        let root = self.root.clone();
        self.pool
            .run(&always, |s| {
                if root.is_empty() {
                    return Ok(());
                }
                match s.sftp.stat(Path::new(&root)) {
                    Ok(st) if is_dir(&st) => Ok(()),
                    Ok(_) => Err(Fail::Op(format!("\"{root}\" on the server is not a folder"))),
                    Err(e) if missing(&e) => Err(Fail::Op(format!("Folder \"{root}\" does not exist on the server"))),
                    Err(e) => Err(fail(e, &format!("Folder \"{root}\""))),
                }
            })
            .map_err(Fail::text)
    }

    fn walk(&self, prefix: &str, cancel: &AtomicBool, skip_dir: &dyn Fn(&str, &str) -> bool, out: &mut dyn FnMut(Item)) -> Result<(), String> {
        let start = prefix.trim_matches('/').to_string();
        let mut stack = vec![start.clone()];
        while let Some(dir) = stack.pop() {
            if cancel.load(Ordering::Relaxed) {
                return Err(CANCELLED.into());
            }
            let full = self.full(&dir);
            // Ok(Err(missing)) = the server refused the listing; Err = the connection failed.
            let listed = self.pool.run(&always, |s| match s.sftp.readdir(Path::new(&full)) {
                Ok(v) => Ok(Ok(v)),
                Err(e) => {
                    let gone = missing(&e);
                    match fail(e, &dir) {
                        Fail::Conn(c) => Err(Fail::Conn(c)),
                        Fail::Op(_) => Ok(Err(gone)),
                    }
                }
            });
            let mut entries = match listed {
                Ok(Ok(v)) => v,
                // A missing starting point is simply empty (like a local folder that is not there).
                Ok(Err(true)) if dir == start => return Ok(()),
                Err(e) => return Err(e.text()),
                Ok(Err(_)) => {
                    out(Item::Unreadable(dir));
                    continue;
                }
            };
            entries.sort_by(|a, b| b.0.cmp(&a.0));
            for (path, st) in entries {
                let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                if name.is_empty() || name == "." || name == ".." || is_internal(&name) {
                    continue;
                }
                let rel = join(&dir, &name);
                if is_dir(&st) {
                    if !skip_dir(&rel, &name) {
                        stack.push(rel);
                    }
                } else if is_file(&st) {
                    let m = meta(&st);
                    out(Item::File { rel, size: m.size, mtime: m.mtime });
                }
            }
        }
        Ok(())
    }

    fn stat(&self, rel: &str) -> Result<Option<Meta>, String> {
        self.pool.run(&always, |s| self.stat_in(s, rel)).map_err(Fail::text)
    }

    fn open_read(&self, rel: &str) -> Result<Box<dyn Read + Send + '_>, String> {
        let full = self.full(rel);
        let (sess, file) = self
            .pool
            .take_with(&always, |s| s.sftp.open(Path::new(&full)).map_err(|e| fail(e, &format!("cannot read {rel}"))))
            .map_err(Fail::text)?;
        Ok(Box::new(Reader { file: Some(BufReader::with_capacity(BUF, file)), sess: Some(sess), pool: &self.pool, broken: false }))
    }

    fn write(&self, rel: &str, src: &mut dyn Read, size: u64, mtime: i64) -> Result<Meta, String> {
        let used = std::cell::Cell::new(0u64);
        let mut src = Counted { inner: src, count: &used };
        // Retry on a fresh session only while the source is untouched.
        let retry_ok = || used.get() == 0;
        self.pool.run(&retry_ok, |s| self.write_in(s, rel, &mut src, size, mtime)).map_err(Fail::text)
    }

    fn delete(&self, rel: &str) -> Result<(), String> {
        let full = self.full(rel);
        self.pool
            .run(&always, |s| match s.sftp.unlink(Path::new(&full)) {
                Ok(()) => Ok(()),
                Err(e) if missing(&e) => Ok(()),
                Err(e) => match self.stat_in(s, rel)? {
                    None => Ok(()), // gone, or a folder
                    Some(_) => Err(fail(e, &format!("cannot delete {rel}"))),
                },
            })
            .map_err(Fail::text)
    }

    fn rename(&self, from: &str, to: &str) -> Result<(), String> {
        let (a, b) = (self.full(from), self.full(to));
        self.pool
            .run(&always, |s| {
                if s.sftp.rename(Path::new(&a), Path::new(&b), None).is_ok() {
                    return Ok(());
                }
                mkdirs(s, parent(&b))?;
                s.sftp.rename(Path::new(&a), Path::new(&b), None).map_err(|e| fail(e, &format!("cannot move {from} to {to}")))
            })
            .map_err(Fail::text)
    }

    fn dir_exists(&self, rel: &str) -> bool {
        let full = self.full(rel);
        self.pool.run(&always, |s| Ok(s.sftp.stat(Path::new(&full)).map(|st| is_dir(&st)).unwrap_or(false))).unwrap_or(false)
    }

    fn remove_empty_dir(&self, rel: &str) -> Result<bool, String> {
        if rel.trim_matches('/').is_empty() {
            return Ok(false);
        }
        let full = self.full(rel);
        self.pool
            .run(&always, |s| match s.sftp.readdir(Path::new(&full)) {
                Ok(v) if v.is_empty() => Ok(s.sftp.rmdir(Path::new(&full)).is_ok()),
                Ok(_) => Ok(false),
                Err(e) if missing(&e) => Ok(false),
                Err(e) => Err(fail(e, rel)),
            })
            .map_err(Fail::text)
    }

    fn list_dirs(&self, rel: &str) -> Result<Vec<String>, String> {
        let full = self.full(rel);
        let mut v: Vec<String> = self
            .pool
            .run(&always, |s| s.sftp.readdir(Path::new(&full)).map_err(|e| fail(e, &format!("Folder \"{full}\""))))
            .map_err(Fail::text)?
            .into_iter()
            .filter(|(_, st)| is_dir(st))
            .filter_map(|(p, _)| p.file_name().map(|n| n.to_string_lossy().into_owned()))
            .filter(|n| n != "." && n != ".." && !is_internal(n))
            .collect();
        v.sort_by_key(|s| s.to_lowercase());
        Ok(v)
    }

    fn create_dir(&self, rel: &str) -> Result<(), String> {
        let full = self.full(rel);
        self.pool.run(&always, |s| mkdirs(s, &full)).map_err(Fail::text)
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::engine::config::{Job, SyncMode};
    use crate::engine::store::local::Local;
    use crate::engine::sync::{run, Ctx};
    use crate::engine::throttle::Throttle;
    use std::sync::atomic::AtomicUsize;

    // --- Pool -------------------------------------------------------------------------------

    struct Fake {
        dead: bool,
    }

    #[test]
    fn pool_replaces_a_dead_session_once() {
        let opened = std::sync::Arc::new(AtomicUsize::new(0));
        let o = opened.clone();
        let pool: Pool<Fake> = Pool::new(Box::new(move || {
            o.fetch_add(1, Ordering::SeqCst);
            Ok(Fake { dead: false })
        }));
        // Seed the pool with two stale sessions.
        pool.give(Fake { dead: true });
        pool.give(Fake { dead: true });
        let op = |s: &mut Fake| if s.dead { Err(Fail::Conn("gone".into())) } else { Ok(7) };
        assert_eq!(pool.run(&always, op).unwrap(), 7);
        assert_eq!(opened.load(Ordering::SeqCst), 1);
        // The other stale session was dropped with it; the fresh one went back to the pool.
        assert_eq!(pool.idle().len(), 1);
        assert!(!pool.idle()[0].dead);

        // No retry when the operation says so (e.g. its source was already consumed).
        pool.give(Fake { dead: true });
        assert!(matches!(pool.run(&|| false, op), Err(Fail::Conn(_))));
        // A fresh session that fails is not retried either.
        let fresh: Pool<Fake> = Pool::new(Box::new(|| Ok(Fake { dead: true })));
        assert!(matches!(fresh.run(&always, op), Err(Fail::Conn(_))));
        // Refusals keep the session.
        let p2: Pool<Fake> = Pool::new(Box::new(|| Ok(Fake { dead: false })));
        assert!(matches!(p2.run(&always, |_| Err::<(), _>(Fail::Op("no".into()))), Err(Fail::Op(_))));
        assert_eq!(p2.idle().len(), 1);
    }

    #[test]
    fn paths_and_errors() {
        let s = Sftp { label: String::new(), root: "backup/docs".into(), pool: Pool::new(Box::new(|| Err("offline".into()))) };
        assert_eq!(s.full(""), "backup/docs");
        assert_eq!(s.full("a/b.txt"), "backup/docs/a/b.txt");
        let s = Sftp { label: String::new(), root: String::new(), pool: Pool::new(Box::new(|| Err("offline".into()))) };
        assert_eq!(s.full(""), ".");
        assert_eq!(s.full("x"), "x");
        assert_eq!(s.stat("x").unwrap_err(), "offline");
        let e = tcp_connect("127.0.0.1", 1).unwrap_err();
        assert!(e.starts_with("Could not reach 127.0.0.1:1 ("), "{e}");
        assert!(tcp_connect(" ", 22).unwrap_err().contains("No server address"));
    }

    // --- Integration (needs a server; see `server_from_env`) ---------------------------------

    /// Parse `host:port:user:password:rootdir[:k=v,k=v]` from an environment variable.
    pub(in crate::engine::store) fn server_from_env(var: &str, kind: &str) -> Option<(Connection, Secret, String)> {
        let v = std::env::var(var).ok()?;
        let parts: Vec<&str> = v.splitn(6, ':').collect();
        if parts.len() < 5 {
            panic!("{var} must be host:port:user:password:rootdir[:k=v,k=v]");
        }
        let mut c = Connection {
            id: "test".into(),
            name: "Test".into(),
            kind: kind.into(),
            host: parts[0].into(),
            port: parts[1].parse().unwrap(),
            username: parts[2].into(),
            ..Default::default()
        };
        if let Some(opts) = parts.get(5) {
            for kv in opts.split(',').filter(|s| !s.is_empty()) {
                let (k, v) = kv.split_once('=').unwrap_or((kv, "1"));
                c.options.insert(k.into(), v.into());
            }
        }
        let s = Secret { password: parts[3].into(), ..Default::default() };
        // Like the app: pin the test server's identity first (sign-in is refused without it).
        if kind == "sftp" && c.opt("host_key").is_empty() {
            let fp = super::server_fingerprint(&c, &Secret::default()).expect("test SFTP server reachable");
            c.options.insert("host_key".into(), fp);
        }
        Some((c, s, parts[4].trim_matches('/').into()))
    }

    fn data(len: usize, seed: u64) -> Vec<u8> {
        let mut x = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        (0..len)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                x as u8
            })
            .collect()
    }

    fn read_all(s: &dyn Store, rel: &str) -> Vec<u8> {
        let mut v = vec![];
        s.open_read(rel).unwrap().read_to_end(&mut v).unwrap();
        v
    }

    fn files(s: &dyn Store, prefix: &str) -> Vec<(String, u64, i64)> {
        let mut v = vec![];
        s.walk(prefix, &AtomicBool::new(false), &|_, _| false, &mut |i| match i {
            Item::File { rel, size, mtime } => v.push((rel, size, mtime)),
            Item::Unreadable(r) => panic!("unreadable {r}"),
        })
        .unwrap();
        v.sort();
        v
    }

    /// Remove everything below `rel` (test clean-up).
    fn wipe(s: &dyn Store, rel: &str) {
        for d in s.list_dirs(rel).unwrap_or_default() {
            wipe(s, &join(rel, &d));
        }
        let mut names = vec![];
        s.walk(rel, &AtomicBool::new(false), &|_, _| true, &mut |i| {
            if let Item::File { rel, .. } = i {
                names.push(rel)
            }
        })
        .unwrap();
        for n in names {
            s.delete(&n).unwrap();
        }
        let _ = s.remove_empty_dir(rel);
    }

    /// The full Store contract against a live server, plus an engine round trip.
    /// `exact_mtime`: the server can set modification times (SFTP; FTP with MFMT).
    pub(in crate::engine::store) fn exercise(
        open: &dyn Fn(&str) -> Result<Box<dyn Store>, String>,
        base: &str,
        exact_mtime: bool,
    ) {
        let t0 = std::time::Instant::now();
        let lap = |what: &str| eprintln!("[{:>8.2?}] {what}", t0.elapsed());
        let tag = format!("skink-it-{}-{}", std::process::id(), crate::engine::util::now_ms());
        let top = open(base).unwrap();
        top.check_root().unwrap();
        top.create_dir(&tag).unwrap();
        let root = join(base, &tag);
        let s = open(&root).unwrap();
        s.check_root().unwrap();
        let err = open(&join(&root, "nope")).unwrap().check_root().unwrap_err();
        assert!(err.contains("does not exist"), "{err}");
        assert!(s.describe().contains(&format!("/{root}")), "{}", s.describe());

        // Small file with a known time.
        lap("Small file with a known time.");
        let t = 1_700_000_000_000_000_000i64;
        let m = s.write("a.txt", &mut &b"hello"[..], 5, t).unwrap();
        assert_eq!(m.size, 5);
        if exact_mtime {
            assert_eq!(m.mtime / 1_000_000_000, t / 1_000_000_000);
        }
        assert_eq!(s.stat("a.txt").unwrap(), Some(m));
        assert_eq!(read_all(&*s, "a.txt"), b"hello");
        // Replace it (rename over an existing file).
        lap("Replace it (rename over an existing file).");
        let m = s.write("a.txt", &mut &b"hello again"[..], 11, t + 5_000_000_000).unwrap();
        assert_eq!(s.stat("a.txt").unwrap(), Some(m));
        assert_eq!(read_all(&*s, "a.txt"), b"hello again");
        // A short source is refused and leaves the old file alone.
        lap("A short source is refused and leaves the old file alone.");
        assert!(s.write("a.txt", &mut &b"abc"[..], 10, t).is_err());
        assert_eq!(read_all(&*s, "a.txt"), b"hello again");

        // Multi-MB file in new nested folders, streamed both ways.
        lap("Multi-MB file in new nested folders, streamed both ways.");
        let big = data(5 * 1024 * 1024 + 123, 1);
        let mb = s.write("dir1/sub/big.bin", &mut &big[..], big.len() as u64, t).unwrap();
        assert_eq!(mb.size, big.len() as u64);
        assert!(read_all(&*s, "dir1/sub/big.bin") == big);
        // A reader dropped half-way gives its session back cleanly (or drops it).
        lap("A reader dropped half-way gives its session back cleanly (or drops it).");
        {
            let mut r = s.open_read("dir1/sub/big.bin").unwrap();
            let mut buf = vec![0u8; 100_000];
            r.read_exact(&mut buf).unwrap();
            assert!(buf[..] == big[..100_000]);
        }
        assert_eq!(read_all(&*s, "a.txt"), b"hello again");

        // Odd names, internal files.
        lap("Odd names, internal files.");
        s.write("dir 2/naïve file.txt", &mut &b"x"[..], 1, t).unwrap();
        s.write(".skink-versions/a.txt~1", &mut &b"v"[..], 1, t).unwrap();
        s.write("dir1/.leftover.skinkpart", &mut &b"p"[..], 1, t).unwrap();
        s.write("dir1/.skinkstate", &mut &b"p"[..], 1, t).unwrap();
        s.write(".hidden", &mut &b"h"[..], 1, t).unwrap();

        let all = files(&*s, "");
        let names: Vec<&str> = all.iter().map(|f| f.0.as_str()).collect();
        assert_eq!(names, vec![".hidden", "a.txt", "dir 2/naïve file.txt", "dir1/sub/big.bin"]);
        // walk agrees with stat (what `write` returned) on size and time.
        lap("walk agrees with stat (what `write` returned) on size and time.");
        for (rel, size, mtime) in &all {
            assert_eq!(s.stat(rel).unwrap(), Some(Meta { size: *size, mtime: *mtime }), "{rel}");
        }
        assert_eq!(all[3].1, big.len() as u64);
        assert_eq!((all[3].1, all[3].2), (mb.size, mb.mtime));
        // An explicitly requested internal prefix is walked.
        lap("An explicitly requested internal prefix is walked.");
        let v = files(&*s, ".skink-versions");
        assert_eq!(v.iter().map(|f| f.0.as_str()).collect::<Vec<_>>(), vec![".skink-versions/a.txt~1"]);
        assert!(files(&*s, "missing-folder").is_empty());
        // skip_dir prunes; cancel stops.
        lap("skip_dir prunes; cancel stops.");
        let mut seen = vec![];
        s.walk("", &AtomicBool::new(false), &|rel, name| rel == "dir1" && name == "dir1", &mut |i| seen.push(i)).unwrap();
        assert!(!seen.iter().any(|i| matches!(i, Item::File { rel, .. } if rel.starts_with("dir1/"))));
        assert_eq!(s.walk("", &AtomicBool::new(true), &|_, _| false, &mut |_| {}).unwrap_err(), CANCELLED);

        // stat of folders and missing files.
        lap("stat of folders and missing files.");
        assert_eq!(s.stat("dir1").unwrap(), None);
        assert_eq!(s.stat("nope.txt").unwrap(), None);
        assert_eq!(s.stat("nope/nope.txt").unwrap(), None);

        // rename into new folders, delete twice.
        lap("rename into new folders, delete twice.");
        s.rename("a.txt", "moved/deeper/a2.txt").unwrap();
        assert_eq!(s.stat("a.txt").unwrap(), None);
        assert_eq!(read_all(&*s, "moved/deeper/a2.txt"), b"hello again");
        s.delete("moved/deeper/a2.txt").unwrap();
        s.delete("moved/deeper/a2.txt").unwrap();
        s.delete("never/was.txt").unwrap();
        assert_eq!(s.stat("moved/deeper/a2.txt").unwrap(), None);

        // Folder operations.
        lap("Folder operations.");
        s.create_dir("x/y/z").unwrap();
        s.create_dir("x/y/z").unwrap();
        s.create_dir("Alpha").unwrap();
        assert!(s.dir_exists("x/y/z"));
        assert!(!s.dir_exists("x/y/q"));
        assert!(!s.dir_exists("dir 2/naïve file.txt"));
        assert_eq!(s.list_dirs("").unwrap(), vec!["Alpha", "dir 2", "dir1", "moved", "x"]);
        assert_eq!(s.list_dirs("x").unwrap(), vec!["y"]);
        assert!(!s.remove_empty_dir("x").unwrap());
        assert!(s.remove_empty_dir("x/y/z").unwrap());
        assert!(!s.dir_exists("x/y/z"));
        assert!(!s.remove_empty_dir("x/y/z").unwrap());
        assert!(!s.remove_empty_dir("dir1/sub").unwrap());

        // Several threads at once share the pool.
        lap("Several threads at once share the pool.");
        std::thread::scope(|sc| {
            for i in 0..4u64 {
                let s = &*s;
                sc.spawn(move || {
                    for j in 0..3u64 {
                        let d = data(300_000 + (i * 7 + j) as usize, i * 10 + j);
                        let rel = format!("par/t{i}/f{j}.bin");
                        let m = s.write(&rel, &mut &d[..], d.len() as u64, t).unwrap();
                        assert_eq!(s.stat(&rel).unwrap(), Some(m));
                        assert!(read_all(s, &rel) == d);
                    }
                });
            }
        });
        assert_eq!(files(&*s, "par").len(), 12);

        // Engine round trip: two-way sync between a local folder and the server.
        lap("Engine round trip: two-way sync between a local folder and the server.");
        let d = tempfile::tempdir().unwrap();
        let (l, st) = (d.path().join("L"), d.path().join("state.json"));
        let put = |rel: &str, bytes: &[u8]| {
            let p = crate::engine::util::abs(&l, rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, bytes).unwrap();
        };
        put("one.txt", b"one");
        put("nested/deep/two.txt", b"two");
        put("nested/big.bin", &data(2 * 1024 * 1024, 9));
        let sync_root = join(&root, "sync");
        let r = open(&sync_root).unwrap();
        r.create_dir("").unwrap();
        r.write("from-remote/three.txt", &mut &b"three"[..], 5, t).unwrap();
        let job = Job {
            id: "it".into(),
            left: l.display().to_string(),
            right: format!("remote://test/{sync_root}"),
            mode: SyncMode::TwoWay,
            ..Default::default()
        };
        let th = Throttle::new(0);
        let c = AtomicBool::new(false);
        let ctx = Ctx { throttle: &th, cancel: &c, parallel: 4, progress: &|_| {}, wrote: &|_| {} };
        let local = Local::new(&l);
        let vdir = tempfile::tempdir().unwrap();
        let (vl, vr) = (Local::new(vdir.path().join("vl")), Local::new(vdir.path().join("vr")));
        let rep = run(&job, &local, &*r, &st, &ctx, &vl, &vr).unwrap();
        assert!(rep.errors.is_empty(), "{:?}", rep.errors);
        assert_eq!(rep.copied, 4);
        assert_eq!(std::fs::read(l.join("from-remote").join("three.txt")).unwrap(), b"three");
        assert_eq!(read_all(&*r, "nested/deep/two.txt"), b"two");
        let rep = run(&job, &local, &*r, &st, &ctx, &vl, &vr).unwrap();
        assert!(rep.errors.is_empty(), "{:?}", rep.errors);
        assert_eq!(rep.copied, 0, "second run must copy nothing");
        // A local edit travels; a remote deletion travels.
        lap("A local edit travels; a remote deletion travels.");
        std::thread::sleep(Duration::from_millis(1100));
        put("one.txt", b"one, edited");
        r.delete("nested/deep/two.txt").unwrap();
        let rep = run(&job, &local, &*r, &st, &ctx, &vl, &vr).unwrap();
        assert!(rep.errors.is_empty(), "{:?}", rep.errors);
        assert_eq!((rep.copied, rep.deleted), (1, 1));
        assert_eq!(read_all(&*r, "one.txt"), b"one, edited");
        assert!(!l.join("nested").join("deep").join("two.txt").exists());
        assert_eq!(run(&job, &local, &*r, &st, &ctx, &vl, &vr).unwrap().copied, 0);

        // Clean up.
        lap("Clean up.");
        drop(r);
        // Internal files are hidden from walk/list_dirs, so remove those by name.
        wipe(&*s, ".skink-versions");
        wipe(&*s, "sync/.skink-versions");
        s.delete("dir1/.leftover.skinkpart").unwrap();
        s.delete("dir1/.skinkstate").unwrap();
        wipe(&*s, "");
        drop(s);
        lap("Done.");
        assert!(top.remove_empty_dir(&tag).unwrap(), "test folder left behind");
    }

    /// `SKINK_TEST_SFTP=host:port:user:password:rootdir` runs this against a real server.
    /// `SKINK_TEST_SFTP_KEY=keyfile:passphrase` adds a key sign-in check.
    #[test]
    fn sftp_live() {
        let Some((c, sec, base)) = server_from_env("SKINK_TEST_SFTP", "sftp") else {
            return;
        };
        exercise(&|p| open(&c, &sec, p), &base, true);

        // Wrong password: a clear message without the password in it.
        let bad = Secret { password: "definitely-wrong".into(), ..Default::default() };
        let e = open(&c, &bad, &base).unwrap().check_root().unwrap_err();
        assert_eq!(e, "The server rejected the user name or password");
        // Nothing listening.
        let mut off = c.clone();
        off.port = 1;
        let e = open(&off, &sec, &base).unwrap().check_root().unwrap_err();
        assert!(e.starts_with(&format!("Could not reach {}:1 (", c.host)), "{e}");

        if let Ok(k) = std::env::var("SKINK_TEST_SFTP_KEY") {
            let (file, pass) = k.rsplit_once(':').unwrap_or((&k, ""));
            let mut kc = c.clone();
            kc.options.insert("key_file".into(), file.into());
            let ks = Secret { password: pass.into(), ..Default::default() };
            open(&kc, &ks, &base).unwrap().check_root().unwrap();
            if !pass.is_empty() {
                let wrong = Secret { password: "wrong passphrase".into(), ..Default::default() };
                let e = open(&kc, &wrong, &base).unwrap().check_root().unwrap_err();
                assert!(e.contains("key"), "{e}");
            }
        }
        // `SKINK_TEST_SFTP_BADKEY=keyfile`: a key this platform cannot use gives a clear message.
        if let Ok(k) = std::env::var("SKINK_TEST_SFTP_BADKEY") {
            let mut kc = c.clone();
            kc.options.insert("key_file".into(), k);
            let e = open(&kc, &sec, &base).unwrap().check_root().unwrap_err();
            assert!(e.contains("key"), "{e}");
        }
        let mut missing = c.clone();
        missing.options.insert("key_file".into(), "C:/no/such/key".into());
        assert!(open(&missing, &sec, &base).unwrap().check_root().unwrap_err().contains("was not found"));
    }

    /// `SKINK_TEST_RECONNECT=sftp|ftp` (with `SKINK_TEST_SFTP`/`SKINK_TEST_FTP` set): pools
    /// sessions, waits 10 s while the server is restarted by hand, then must carry on.
    #[test]
    fn reconnect_live() {
        let Ok(kind) = std::env::var("SKINK_TEST_RECONNECT") else {
            return;
        };
        let var = if kind == "sftp" { "SKINK_TEST_SFTP" } else { "SKINK_TEST_FTP" };
        let (c, sec, base) = server_from_env(var, &kind).unwrap();
        let s = if kind == "sftp" { open(&c, &sec, &base) } else { super::super::ftp::open(&c, &sec, &base) }.unwrap();
        std::thread::scope(|sc| {
            for _ in 0..3 {
                sc.spawn(|| s.check_root().unwrap());
            }
        });
        eprintln!("RESTART THE SERVER NOW");
        std::thread::sleep(Duration::from_secs(10));
        s.check_root().unwrap();
        let m = s.write("reconnect.txt", &mut &b"ok"[..], 2, 0).unwrap();
        assert_eq!(s.stat("reconnect.txt").unwrap(), Some(m));
        s.delete("reconnect.txt").unwrap();
    }

    #[test]
    fn windows_key_formats() {
        assert!(windows_can_use_key("-----BEGIN RSA PRIVATE KEY-----\nMIIE...\n"));
        assert!(!windows_can_use_key("-----BEGIN RSA PRIVATE KEY-----\nProc-Type: 4,ENCRYPTED\n"));
        assert!(!windows_can_use_key("-----BEGIN OPENSSH PRIVATE KEY-----\nb3Bl...\n"));
        assert!(!windows_can_use_key("-----BEGIN EC PRIVATE KEY-----\n"));
        assert!(!windows_can_use_key(""));
    }
}
