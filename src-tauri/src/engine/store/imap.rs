//! IMAP e-mail sync.
//!
//! The engine's model of "folders of files" maps onto a mailbox surprisingly well:
//!
//! * a **mailbox** (INBOX, Archive, Archive/2024, …) is a **folder**;
//! * a **message** is a **file**: its raw RFC822 bytes, named `<id>.eml`;
//! * the **id** is the message's `Message-ID` header (filesystem-sanitised), or a hash of its
//!   envelope when it has none — so *the same e-mail gets the same name on every server*, and the
//!   generic sync engine then treats "present on A, absent on B" as a copy, exactly as for files.
//!
//! Messages are immutable once delivered, so there are no partial writes or edits to worry about.
//! The two things that make e-mail sync safe rather than a duplicate factory are handled here:
//!
//! 1. **Identity by Message-ID**, so a message already on the far side is recognised and skipped.
//! 2. **Idempotent [`write`]**: before appending, it reads the real `Message-ID` out of the bytes
//!    and searches the target mailbox; if the message is already there it does nothing. So even if
//!    the engine re-runs an operation, a message is never duplicated.
//!
//! Appends carry the source `INTERNALDATE`, and [`write`] returns the server's own view of the
//! stored message, so the recorded size/date match what the next scan sees and jobs settle instead
//! of copying in a loop.
//!
//! Transport is implicit TLS (port 993 by default) via native-tls. Option `insecure` = "1" accepts
//! a self-signed certificate (a mail server on a NAS). Gmail/Outlook now require OAuth for IMAP, so
//! this works today with providers that still allow an app password (Fastmail, iCloud, Yahoo,
//! self-hosted, most independent hosts); OAuth sign-in rides on the later cloud-drive work.

//! Finding a message again (to download or delete it) goes through an **index** built while
//! listing a mailbox: file name → server UID, tied to the mailbox's UIDVALIDITY. Searching by
//! Message-ID alone is not enough: mail without a Message-ID gets a hashed name, and odd
//! characters in an id are replaced in the file name, so neither can be searched for.
//!
//! **Sizes:** a server's RFC822.SIZE is only a hint (Exchange/Outlook estimate it, some servers
//! count only the body). Listings use it — it is stable, so it is fine for spotting changes — but
//! [`Store::stat`] downloads the message and reports its exact byte count, which is what copies
//! are checked against. The downloaded bytes are kept briefly so a copy fetches a message once.

use std::collections::{HashMap, HashSet};
use std::io::{Cursor, Read};
use std::net::TcpStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

use chrono::{DateTime, FixedOffset, TimeZone, Utc};
use native_tls::{TlsConnector, TlsStream};

use super::{Connection, Item, Meta, Secret, Store};
use crate::engine::util::CANCELLED;

type ImapSession = imap::Session<TlsStream<TcpStream>>;

struct Cfg {
    host: String,
    port: u16,
    user: String,
    password: String,
    insecure: bool,
}

struct Sess {
    s: ImapSession,
    /// Mailbox hierarchy separator reported by the server (often `/` or `.`).
    delim: char,
}

pub struct Imap {
    #[allow(dead_code)]
    label: String,
    cfg: Cfg,
    /// Root mailbox subtree (root-relative paths hang off this); "" = the whole account.
    root: String,
    sess: Mutex<Option<Sess>>,
    /// Root-relative message path → its UID, from the last listing of its mailbox.
    index: Mutex<HashMap<String, Loc>>,
    /// Server mailbox name → the UIDVALIDITY it was indexed at.
    indexed: Mutex<HashMap<String, u32>>,
    /// Recently downloaded messages (rel, bytes, internal date), newest last, so stat → copy →
    /// re-check fetches each message once. Bounded by [`BODY_CACHE_BYTES`].
    bodies: Mutex<Vec<(String, Vec<u8>, i64)>>,
}

#[derive(Clone, Copy)]
struct Loc {
    uid: u32,
    validity: u32,
}

/// Largest message Skink Sync will download (mail servers usually cap at 25–150 MB).
const MAX_MESSAGE_BYTES: u64 = 256 * 1024 * 1024;
const BODY_CACHE_BYTES: usize = 64 * 1024 * 1024;

// ---------------------------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------------------------

/// An operational failure leaves the session usable; a connection failure means we reconnect once.
enum Fail {
    Op(String),
    Conn(String),
}

fn classify(e: imap::Error, what: &str) -> Fail {
    match e {
        imap::Error::Io(io) => Fail::Conn(format!("{what}: connection error ({io})")),
        imap::Error::ConnectionLost => Fail::Conn(format!("{what}: the server closed the connection")),
        imap::Error::No(r) => Fail::Op(format!("{what}: {r}")),
        imap::Error::Bad(r) => Fail::Op(format!("{what}: {r}")),
        e => Fail::Op(format!("{what}: {e}")),
    }
}

// ---------------------------------------------------------------------------------------------
// Connecting
// ---------------------------------------------------------------------------------------------

fn connect(cfg: &Cfg) -> Result<Sess, String> {
    let mut b = TlsConnector::builder();
    if cfg.insecure {
        b.danger_accept_invalid_certs(true);
        b.danger_accept_invalid_hostnames(true);
    }
    let tls = b.build().map_err(|e| format!("Could not set up TLS: {e}"))?;
    let client = imap::connect((cfg.host.as_str(), cfg.port), cfg.host.as_str(), &tls).map_err(|e| match e {
        imap::Error::Io(io) => format!("Could not reach {}:{} ({io})", cfg.host, cfg.port),
        e => format!("Could not start a secure session with {} ({e}). If this is a self-signed server, allow self-signed certificates.", cfg.host),
    })?;
    let mut s = client
        .login(&cfg.user, &cfg.password)
        .map_err(|(e, _)| format!("Sign-in to {} failed ({e}). Gmail and Outlook now need an app password or OAuth, not your normal password.", cfg.host))?;
    // Discover the hierarchy separator; the reference "" with an empty mailbox returns just it.
    // Not every server answers that (GreenMail, some older ones), so fall back to the separator
    // reported with any real mailbox.
    let from_list = |s: &mut ImapSession, pattern: &str| {
        s.list(Some(""), Some(pattern))
            .ok()
            .and_then(|names| names.iter().find_map(|n| n.delimiter().and_then(|d| d.chars().next())))
    };
    let delim = from_list(&mut s, "").or_else(|| from_list(&mut s, "*")).unwrap_or('/');
    Ok(Sess { s, delim })
}

impl Imap {
    /// Run `f` with a live session, reconnecting once if the connection was lost.
    fn with<R>(&self, mut f: impl FnMut(&mut Sess) -> Result<R, Fail>) -> Result<R, String> {
        let mut guard = self.sess.lock().unwrap();
        let mut last = String::new();
        for attempt in 0..2 {
            if guard.is_none() {
                *guard = Some(connect(&self.cfg)?);
            }
            match f(guard.as_mut().unwrap()) {
                Ok(r) => return Ok(r),
                Err(Fail::Op(m)) => return Err(m),
                Err(Fail::Conn(m)) => {
                    *guard = None; // drop the broken session and try a fresh one
                    last = m;
                    if attempt == 1 {
                        break;
                    }
                }
            }
        }
        Err(last)
    }

    /// Server mailbox name for a root-relative folder path (`""` = the root itself).
    fn mailbox(&self, delim: char, rel_dir: &str) -> String {
        let full = join_rel(&self.root, rel_dir);
        if delim == '/' || full.is_empty() {
            full
        } else {
            full.replace('/', &delim.to_string())
        }
    }

    /// Root-relative folder path for a server mailbox name.
    fn rel_dir(&self, delim: char, server: &str) -> String {
        let as_rel = if delim == '/' { server.to_string() } else { server.replace(delim, "/") };
        strip_prefix_dir(&as_rel, &self.root)
    }
}

// ---------------------------------------------------------------------------------------------
// Pure helpers (unit-tested)
// ---------------------------------------------------------------------------------------------

/// Join two root-relative path parts with `/`, dropping empties.
fn join_rel(a: &str, b: &str) -> String {
    let (a, b) = (a.trim_matches('/'), b.trim_matches('/'));
    match (a.is_empty(), b.is_empty()) {
        (true, true) => String::new(),
        (true, false) => b.to_string(),
        (false, true) => a.to_string(),
        (false, false) => format!("{a}/{b}"),
    }
}

/// `path` with a leading `prefix/` removed (used to make mailbox names root-relative).
fn strip_prefix_dir(path: &str, prefix: &str) -> String {
    let prefix = prefix.trim_matches('/');
    if prefix.is_empty() {
        return path.trim_matches('/').to_string();
    }
    let path = path.trim_matches('/');
    if path == prefix {
        String::new()
    } else if let Some(rest) = path.strip_prefix(&format!("{prefix}/")) {
        rest.to_string()
    } else {
        path.to_string()
    }
}

/// Split a message rel path `mailbox/dir/<id>.eml` into (`mailbox/dir`, `id`).
pub(super) fn split_rel(rel: &str) -> (String, String) {
    let rel = rel.trim_matches('/');
    let (dir, file) = match rel.rsplit_once('/') {
        Some((d, f)) => (d.to_string(), f),
        None => (String::new(), rel),
    };
    (dir, file.strip_suffix(".eml").unwrap_or(file).to_string())
}

/// Characters allowed in a message-id filename; others become `_` so the name is safe on every
/// filesystem (an IMAP ↔ local-folder job writes these as real files).
fn sanitise_id(s: &str) -> String {
    let s = s.trim().trim_start_matches('<').trim_end_matches('>').trim();
    let clean: String = s
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || "._-+@=".contains(c) { c } else { '_' })
        .collect();
    // Keep names to a sane length for filesystems.
    if clean.len() > 180 {
        format!("{}-{}", &clean[..140], &blake3::hash(clean.as_bytes()).to_hex()[..16])
    } else {
        clean
    }
}

/// A stable filename for a message: its Message-ID, or a hash of its envelope when it has none, so
/// the same message resolves to the same name on every server.
pub(super) fn file_id(message_id: Option<&[u8]>, envelope_key: &str) -> String {
    if let Some(mid) = message_id {
        let s = String::from_utf8_lossy(mid);
        let clean = sanitise_id(&s);
        if !clean.is_empty() {
            return clean;
        }
    }
    format!("nomsgid-{}", &blake3::hash(envelope_key.as_bytes()).to_hex()[..32])
}

/// Extract the `Message-ID` header value (with its angle brackets) from raw message bytes.
pub(super) fn message_id_in(raw: &[u8]) -> Option<String> {
    // Headers run to the first blank line.
    let end = find(raw, b"\r\n\r\n").map(|i| i).or_else(|| find(raw, b"\n\n")).unwrap_or(raw.len());
    let head = String::from_utf8_lossy(&raw[..end]);
    let mut lines = head.lines().peekable();
    while let Some(line) = lines.next() {
        if let Some(rest) = line.get(..11).map(|p| p.eq_ignore_ascii_case("message-id:")).and_then(|m| if m { line.get(11..) } else { None }) {
            // Unfold continuation lines (start with whitespace).
            let mut val = rest.to_string();
            while let Some(next) = lines.peek() {
                if next.starts_with(' ') || next.starts_with('\t') {
                    val.push(' ');
                    val.push_str(next.trim());
                    lines.next();
                } else {
                    break;
                }
            }
            let val = val.trim();
            if let (Some(a), Some(b)) = (val.find('<'), val.rfind('>')) {
                if a < b {
                    return Some(val[a..=b].to_string());
                }
            }
            let v = val.trim();
            return if v.is_empty() { None } else { Some(v.to_string()) };
        }
    }
    None
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

fn ns_to_dt(ns: i64) -> DateTime<FixedOffset> {
    let secs = ns.div_euclid(1_000_000_000);
    let nsec = ns.rem_euclid(1_000_000_000) as u32;
    Utc.timestamp_opt(secs, nsec).single().unwrap_or_else(|| Utc.timestamp_opt(0, 0).unwrap()).fixed_offset()
}

fn dt_to_ns(dt: DateTime<FixedOffset>) -> i64 {
    dt.timestamp_nanos_opt().unwrap_or_else(|| dt.timestamp().saturating_mul(1_000_000_000))
}

/// A key identifying a message when it has no Message-ID: its Date header, subject and sender.
/// Deliberately not its size: servers report sizes differently, and the key must give the same
/// name on every server or a backup would copy the message again on every run.
pub(super) fn envelope_key(date: Option<&[u8]>, subject: Option<&[u8]>, from: &str) -> String {
    let field = |f: Option<&[u8]>| f.map(|c| String::from_utf8_lossy(c).trim().to_string()).unwrap_or_default();
    // The date as a moment in time, not as text: servers re-format the Date header in IMAP
    // envelopes (time zone, a trailing "(AEDT)"), and POP3 sees the original.
    let raw = field(date);
    let when = chrono::DateTime::parse_from_rfc2822(raw.split(" (").next().unwrap_or(&raw).trim())
        .map(|t| t.timestamp().to_string())
        .unwrap_or(raw);
    format!("{}|{}|{}", when, field(subject), from.to_ascii_lowercase())
}

/// `mailbox@host` of the first From address of a fetched message, or "".
fn from_of(f: &imap::types::Fetch) -> String {
    f.envelope()
        .and_then(|e| e.from.as_ref())
        .and_then(|v| v.first())
        .map(|a| {
            let part = |p: Option<&[u8]>| p.map(|b| String::from_utf8_lossy(b).into_owned()).unwrap_or_default();
            format!("{}@{}", part(a.mailbox), part(a.host))
        })
        .unwrap_or_default()
}

/// The file name a listed message gets, before de-duplication.
fn message_name(f: &imap::types::Fetch) -> String {
    let env = f.envelope();
    let mid = env.and_then(|e| e.message_id);
    file_id(mid, &envelope_key(env.and_then(|e| e.date), env.and_then(|e| e.subject), &from_of(f)))
}

/// Root-relative path of a message `id` in folder `rel_dir`.
pub(super) fn message_rel(rel_dir: &str, id: &str) -> String {
    if rel_dir.is_empty() {
        format!("{id}.eml")
    } else {
        format!("{rel_dir}/{id}.eml")
    }
}

/// An IMAP search token for a Message-ID (the inner text; IMAP matches it as a substring).
fn search_token(file_id: &str) -> String {
    file_id.trim_start_matches('<').trim_end_matches('>').to_string()
}

// ---------------------------------------------------------------------------------------------
// Store
// ---------------------------------------------------------------------------------------------

impl Imap {
    /// Find the UID of the message whose Message-ID matches `id` in the currently selected mailbox.
    fn uid_of(s: &mut Sess, id: &str) -> Result<Option<u32>, Fail> {
        let q = format!("HEADER MESSAGE-ID \"{}\"", search_token(id).replace('"', ""));
        let uids = s.s.uid_search(&q).map_err(|e| classify(e, "search"))?;
        Ok(uids.into_iter().min())
    }

    fn meta_of_uid(s: &mut Sess, uid: u32) -> Result<Option<Meta>, Fail> {
        let fetches = s.s.uid_fetch(uid.to_string(), "(RFC822.SIZE INTERNALDATE)").map_err(|e| classify(e, "read message"))?;
        Ok(fetches.iter().next().map(|f| Meta {
            size: f.size.unwrap_or(0) as u64,
            mtime: f.internal_date().map(dt_to_ns).unwrap_or(0),
        }))
    }

    /// Make sure `mbox` exists, creating its parents first (some servers refuse to create
    /// `Archive.2024` before `Archive`).
    fn ensure_mailbox(s: &mut Sess, mbox: &str) -> Result<(), Fail> {
        if s.s.examine(mbox).is_ok() {
            return Ok(());
        }
        let delim = s.delim.to_string();
        let parts: Vec<&str> = mbox.split(delim.as_str()).collect();
        for i in 1..=parts.len() {
            let m = parts[..i].join(&delim);
            if s.s.examine(&m).is_err() {
                if let Err(e) = s.s.create(&m) {
                    if s.s.examine(&m).is_err() {
                        let _ = e;
                        return Err(Fail::Op(format!(
                            "mailbox {m} exists on the server but cannot hold messages (a folder-only mailbox); create it as a normal mailbox in your mail app"
                        )));
                    }
                }
            }
        }
        Ok(())
    }

    /// List the currently examined/selected mailbox `server_mbox` (folder `rel_dir`), record every
    /// message in the index, and hand each to `out`. Two messages that would get the same name
    /// (the same Message-ID delivered twice, or two id-less messages with the same envelope) get
    /// `~<uid>` on the later one, so neither is hidden.
    fn index_mailbox(&self, s: &mut Sess, server_mbox: &str, rel_dir: &str, validity: u32, exists: u32, out: &mut dyn FnMut(Item)) -> Result<(), Fail> {
        let mut found: HashMap<String, Loc> = HashMap::new();
        if exists > 0 {
            let fetches = s.s.fetch("1:*", "(UID RFC822.SIZE INTERNALDATE ENVELOPE)").map_err(|e| classify(e, &format!("read {server_mbox}")))?;
            let mut seen: HashSet<String> = HashSet::new();
            let mut list: Vec<&imap::types::Fetch> = fetches.iter().filter(|f| f.uid.is_some()).collect();
            list.sort_by_key(|f| f.uid);
            for f in list {
                let uid = f.uid.unwrap();
                let mut id = message_name(f);
                if !seen.insert(id.clone()) {
                    id = format!("{id}~{uid}");
                    seen.insert(id.clone());
                }
                let rel = message_rel(rel_dir, &id);
                found.insert(rel.clone(), Loc { uid, validity });
                out(Item::File { rel, size: f.size.unwrap_or(0) as u64, mtime: f.internal_date().map(dt_to_ns).unwrap_or(0) });
            }
        }
        let mut index = self.index.lock().unwrap();
        index.retain(|k, _| split_rel(k).0 != rel_dir);
        index.extend(found);
        self.indexed.lock().unwrap().insert(server_mbox.to_string(), validity);
        Ok(())
    }

    /// Open the mailbox holding `rel` (read-only unless `select`) and find the message's UID:
    /// from the index (listing the mailbox first if it has not been listed under its current
    /// UIDVALIDITY), else by Message-ID search for mail that arrived after the listing.
    fn locate(&self, s: &mut Sess, rel: &str, select: bool) -> Result<Option<u32>, Fail> {
        let rel = rel.trim_matches('/');
        let (dir, id) = split_rel(rel);
        let mbox = self.mailbox(s.delim, &dir);
        let opened = if select { s.s.select(&mbox) } else { s.s.examine(&mbox) };
        let mb = match opened {
            Ok(mb) => mb,
            Err(imap::Error::Io(e)) => return Err(Fail::Conn(format!("open {mbox}: connection error ({e})"))),
            Err(imap::Error::ConnectionLost) => return Err(Fail::Conn(format!("open {mbox}: the server closed the connection"))),
            Err(_) => return Ok(None), // no such mailbox => no such message
        };
        let validity = mb.uid_validity.unwrap_or(0);
        if self.indexed.lock().unwrap().get(&mbox) != Some(&validity) {
            self.index_mailbox(s, &mbox, &dir, validity, mb.exists, &mut |_| {})?;
        }
        if let Some(l) = self.index.lock().unwrap().get(rel) {
            if l.validity == validity {
                return Ok(Some(l.uid));
            }
        }
        if id.starts_with("nomsgid-") || id.contains('~') {
            return Ok(None);
        }
        // Arrived since the listing (or written by this run): find it by Message-ID, and make
        // sure the match really has this name (IMAP search matches substrings).
        let q = format!("HEADER MESSAGE-ID \"{}\"", search_token(&id).replace('"', ""));
        let uids = s.s.uid_search(&q).map_err(|e| classify(e, "search"))?;
        let mut uids: Vec<u32> = uids.into_iter().collect();
        uids.sort();
        for uid in uids {
            let fetches = s.s.uid_fetch(uid.to_string(), "(UID ENVELOPE)").map_err(|e| classify(e, "read message"))?;
            if fetches.iter().next().map(|f| message_name(f) == id).unwrap_or(false) {
                self.index.lock().unwrap().insert(rel.to_string(), Loc { uid, validity });
                return Ok(Some(uid));
            }
        }
        Ok(None)
    }

    /// Download a message: bytes and internal date. Uses the recent-download cache.
    fn fetch_body(&self, rel: &str) -> Result<Option<(Vec<u8>, i64)>, String> {
        let rel = rel.trim_matches('/').to_string();
        if let Some((_, b, t)) = self.bodies.lock().unwrap().iter().find(|(r, _, _)| *r == rel) {
            return Ok(Some((b.clone(), *t)));
        }
        let got = self.with(|s| {
            let Some(uid) = self.locate(s, &rel, false)? else { return Ok(None) };
            // Refuse absurd sizes before downloading: the whole message is held in memory.
            let sz = s.s.uid_fetch(uid.to_string(), "RFC822.SIZE").map_err(|e| classify(e, "read message"))?;
            if let Some(n) = sz.iter().find_map(|f| f.size) {
                if n as u64 > MAX_MESSAGE_BYTES {
                    return Err(Fail::Op(format!("message is {} MB, over the {} MB limit for e-mail sync", n as u64 / 1_048_576, MAX_MESSAGE_BYTES / 1_048_576)));
                }
            }
            let fetches = s.s.uid_fetch(uid.to_string(), "(INTERNALDATE BODY.PEEK[])").map_err(|e| classify(e, "download message"))?;
            let Some(f) = fetches.iter().next() else { return Ok(None) };
            let body = f.body().or_else(|| f.text()).ok_or_else(|| Fail::Op("the server returned an empty message".into()))?.to_vec();
            Ok(Some((body, f.internal_date().map(dt_to_ns).unwrap_or(0))))
        })?;
        if let Some((ref b, t)) = got {
            let mut cache = self.bodies.lock().unwrap();
            cache.retain(|(r, _, _)| *r != rel);
            cache.push((rel, b.clone(), t));
            // Keep the newest; drop the oldest until under the cap.
            while cache.len() > 1 && cache.iter().map(|(_, b, _)| b.len()).sum::<usize>() > BODY_CACHE_BYTES {
                cache.remove(0);
            }
        }
        Ok(got)
    }

    fn forget(&self, rel: &str) {
        let rel = rel.trim_matches('/');
        self.index.lock().unwrap().remove(rel);
        self.bodies.lock().unwrap().retain(|(r, _, _)| r != rel);
    }
}

impl Store for Imap {
    fn describe(&self) -> String {
        let base = format!("{}@{} (IMAP)", self.cfg.user, self.cfg.host);
        if self.root.is_empty() {
            base
        } else {
            format!("{base} {}", self.root)
        }
    }

    fn check_root(&self) -> Result<(), String> {
        self.with(|s| {
            if !self.root.is_empty() {
                let mbox = self.mailbox(s.delim, "");
                s.s.examine(&mbox).map_err(|e| classify(e, &format!("cannot open mailbox {mbox}")))?;
            }
            Ok(())
        })
    }

    fn walk(&self, prefix: &str, cancel: &AtomicBool, skip_dir: &dyn Fn(&str, &str) -> bool, out: &mut dyn FnMut(Item)) -> Result<(), String> {
        self.with(|s| {
            let delim = s.delim;
            let base = self.mailbox(delim, prefix);
            // List the base mailbox and everything beneath it.
            let pattern = if base.is_empty() { "*".to_string() } else { format!("{base}{delim}*") };
            let mut mailboxes: Vec<(String, bool)> = Vec::new();
            if !base.is_empty() {
                if let Ok(here) = s.s.list(Some(""), Some(&base)) {
                    for n in here.iter() {
                        mailboxes.push((n.name().to_string(), n.attributes().iter().any(|a| matches!(a, imap::types::NameAttribute::NoSelect))));
                    }
                }
            }
            let listed = s.s.list(Some(""), Some(&pattern)).map_err(|e| classify(e, "list mailboxes"))?;
            for n in listed.iter() {
                mailboxes.push((n.name().to_string(), n.attributes().iter().any(|a| matches!(a, imap::types::NameAttribute::NoSelect))));
            }
            mailboxes.sort();
            mailboxes.dedup();

            for (server_mbox, no_select) in mailboxes {
                if cancel.load(Ordering::Relaxed) {
                    return Err(Fail::Op(CANCELLED.into()));
                }
                if no_select {
                    continue;
                }
                let rel_dir = self.rel_dir(delim, &server_mbox);
                let name = rel_dir.rsplit('/').next().unwrap_or(&rel_dir);
                if skip_dir(&rel_dir, name) {
                    continue;
                }
                let mb = match s.s.examine(&server_mbox) {
                    Ok(mb) => mb,
                    Err(_) => {
                        out(Item::Unreadable(rel_dir));
                        continue;
                    }
                };
                self.index_mailbox(s, &server_mbox, &rel_dir, mb.uid_validity.unwrap_or(0), mb.exists, &mut *out)?;
            }
            Ok(())
        })
    }

    fn stat(&self, rel: &str) -> Result<Option<Meta>, String> {
        // Exact size, from the message itself (see the module notes on RFC822.SIZE).
        Ok(self.fetch_body(rel)?.map(|(b, t)| Meta { size: b.len() as u64, mtime: t }))
    }

    fn sizes_exact(&self) -> bool {
        false
    }

    fn open_read(&self, rel: &str) -> Result<Box<dyn Read + Send + '_>, String> {
        let (_, id) = split_rel(rel);
        let (bytes, _) = self.fetch_body(rel)?.ok_or_else(|| format!("message {id} is no longer on the server"))?;
        Ok(Box::new(Cursor::new(bytes)))
    }

    fn write(&self, rel: &str, src: &mut dyn Read, size: u64, mtime: i64) -> Result<Meta, String> {
        let rel = rel.trim_matches('/').to_string();
        let (dir, id) = split_rel(&rel);
        let mut raw = Vec::with_capacity(size.min(16 * 1024 * 1024) as usize);
        src.take(size).read_to_end(&mut raw).map_err(|e| format!("cannot read message: {e}"))?;
        let mid = message_id_in(&raw);
        self.with(|s| {
            let mbox = self.mailbox(s.delim, &dir);
            Self::ensure_mailbox(s, &mbox)?;
            // Idempotent: if this message is already here, do nothing (never duplicate). By name
            // first (covers mail without a Message-ID), then by its real Message-ID.
            let existing = match self.locate(s, &rel, true)? {
                Some(uid) => Some(uid),
                None => match mid {
                    Some(ref m) => Self::uid_of(s, m)?,
                    None => None,
                },
            };
            if let Some(uid) = existing {
                if let Some(m) = Self::meta_of_uid(s, uid)? {
                    return Ok(m);
                }
            }
            let next = s.s.select(&mbox).map_err(|e| classify(e, &format!("cannot open mailbox {mbox}")))?.uid_next.unwrap_or(1);
            s.s
                .append_with_flags_and_date(&mbox, &raw, &[], Some(ns_to_dt(mtime)))
                .map_err(|e| classify(e, &format!("cannot store message in {mbox}")))?;
            // Return the server's own view so the recorded size/date match the next listing.
            let validity = s.s.select(&mbox).map_err(|e| classify(e, &format!("cannot open mailbox {mbox}")))?.uid_validity.unwrap_or(0);
            let fetches = s.s.uid_fetch(format!("{next}:*"), "(UID RFC822.SIZE INTERNALDATE ENVELOPE)").map_err(|e| classify(e, "read message"))?;
            let mut new: Vec<&imap::types::Fetch> = fetches.iter().filter(|f| f.uid.map_or(false, |u| u >= next)).collect();
            new.sort_by_key(|f| f.uid);
            let pick = new.iter().find(|f| message_name(f) == id).or(new.last());
            if let Some(f) = pick {
                self.index.lock().unwrap().insert(rel.clone(), Loc { uid: f.uid.unwrap(), validity });
                return Ok(Meta { size: f.size.unwrap_or(raw.len() as u32) as u64, mtime: f.internal_date().map(dt_to_ns).unwrap_or(mtime) });
            }
            Ok(Meta { size: raw.len() as u64, mtime })
        })
    }

    fn delete(&self, rel: &str) -> Result<(), String> {
        let r = self.with(|s| {
            let uid = match self.locate(s, rel, true)? {
                Some(u) => u,
                None => return Ok(()), // already gone
            };
            s.s.uid_store(uid.to_string(), "+FLAGS (\\Deleted)").map_err(|e| classify(e, "delete message"))?;
            // UID EXPUNGE where supported, else a plain EXPUNGE (only our \Deleted message is flagged).
            if s.s.uid_expunge(uid.to_string()).is_err() {
                let _ = s.s.expunge();
            }
            Ok(())
        });
        self.forget(rel);
        r
    }

    fn rename(&self, from: &str, to: &str) -> Result<(), String> {
        // Messages are immutable and matched by Message-ID, so a true rename is rare; do it as a
        // copy-then-delete through the trait (handles a move between mailboxes too).
        let meta = self.stat(from)?.ok_or("the message to move is no longer on the server")?;
        let mut r = self.open_read(from)?;
        self.write(to, &mut r, meta.size, meta.mtime)?;
        drop(r);
        self.delete(from)
    }

    fn dir_exists(&self, rel: &str) -> bool {
        self.with(|s| {
            let mbox = self.mailbox(s.delim, rel);
            Ok(s.s.list(Some(""), Some(&mbox)).map(|n| n.iter().any(|x| x.name() == mbox)).unwrap_or(false))
        })
        .unwrap_or(false)
    }

    fn remove_empty_dir(&self, rel: &str) -> Result<bool, String> {
        if rel.trim_matches('/').is_empty() {
            return Ok(false);
        }
        self.with(|s| {
            let mbox = self.mailbox(s.delim, rel);
            if mbox.eq_ignore_ascii_case("INBOX") {
                return Ok(false);
            }
            match s.s.examine(&mbox) {
                Ok(mb) if mb.exists == 0 => {
                    s.s.delete(&mbox).map_err(|e| classify(e, "remove mailbox"))?;
                    Ok(true)
                }
                _ => Ok(false),
            }
        })
    }

    fn list_dirs(&self, rel: &str) -> Result<Vec<String>, String> {
        self.with(|s| {
            let delim = s.delim;
            let base = self.mailbox(delim, rel);
            let pattern = if base.is_empty() { "%".to_string() } else { format!("{base}{delim}%") };
            let names = s.s.list(Some(""), Some(&pattern)).map_err(|e| classify(e, "list mailboxes"))?;
            let mut out = Vec::new();
            for n in names.iter() {
                let child = self.rel_dir(delim, n.name());
                let short = child.rsplit('/').next().unwrap_or(&child);
                if !short.is_empty() {
                    out.push(short.to_string());
                }
            }
            out.sort();
            out.dedup();
            Ok(out)
        })
    }

    fn create_dir(&self, rel: &str) -> Result<(), String> {
        if rel.trim_matches('/').is_empty() {
            return Ok(());
        }
        self.with(|s| {
            let mbox = self.mailbox(s.delim, rel);
            match s.s.create(&mbox) {
                Ok(()) => Ok(()),
                // Already exists is fine.
                Err(_) if s.s.examine(&mbox).is_ok() => Ok(()),
                Err(e) => Err(classify(e, &format!("cannot create mailbox {mbox}"))),
            }
        })
    }
}

pub fn open(c: &Connection, s: &Secret, path: &str) -> Result<Box<dyn Store>, String> {
    if c.host.trim().is_empty() {
        return Err("Enter the IMAP server (for example imap.fastmail.com).".into());
    }
    if c.username.trim().is_empty() {
        return Err("Enter your e-mail address / username.".into());
    }
    let cfg = Cfg {
        host: c.host.trim().to_string(),
        port: if c.port != 0 { c.port } else { 993 },
        user: c.username.clone(),
        password: s.password.clone(),
        insecure: c.opt("insecure") == "1",
    };
    Ok(Box::new(Imap {
        label: c.name.clone(),
        cfg,
        root: path.trim_matches('/').to_string(),
        sess: Mutex::new(None),
        index: Mutex::new(HashMap::new()),
        indexed: Mutex::new(HashMap::new()),
        bodies: Mutex::new(Vec::new()),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rel_paths() {
        assert_eq!(split_rel("INBOX/abc@x.eml"), ("INBOX".into(), "abc@x".into()));
        assert_eq!(split_rel("Archive/2024/m1.eml"), ("Archive/2024".into(), "m1".into()));
        assert_eq!(split_rel("m1.eml"), (String::new(), "m1".into()));
        assert_eq!(join_rel("", "INBOX"), "INBOX");
        assert_eq!(join_rel("Work", "Archive/2024"), "Work/Archive/2024");
        assert_eq!(strip_prefix_dir("Work/Archive", "Work"), "Archive");
        assert_eq!(strip_prefix_dir("Work", "Work"), "");
        assert_eq!(strip_prefix_dir("INBOX", ""), "INBOX");
    }

    #[test]
    fn ids_are_stable_and_safe() {
        // A normal message-id round-trips to a safe, identical name.
        assert_eq!(file_id(Some(b"<abc.123@mail.example.com>"), "k"), "abc.123@mail.example.com");
        // Odd characters are replaced so the name is filesystem-safe.
        assert_eq!(file_id(Some(b"<a/b:c?d>"), "k"), "a_b_c_d");
        // No message-id => a deterministic hash of the envelope key.
        let a = file_id(None, &envelope_key(Some(b"Mon, 2 Dec 2024"), Some(b"Hello"), "A@B.com"));
        let b = file_id(None, &envelope_key(Some(b"Mon, 2 Dec 2024"), Some(b"Hello"), "a@b.com"));
        assert_eq!(a, b);
        assert!(a.starts_with("nomsgid-"));
        assert_ne!(a, file_id(None, &envelope_key(Some(b"Mon, 2 Dec 2024"), Some(b"Other"), "a@b.com")));
        // The same moment written differently (as servers do in IMAP envelopes) gives the same key.
        assert_eq!(
            envelope_key(Some(b"Mon, 02 Dec 2024 13:00:00 +1000"), Some(b"x"), "a@b.c"),
            envelope_key(Some(b"Mon, 2 Dec 2024 14:00:00 +1100 (AEDT)"), Some(b"x"), "a@b.c")
        );
    }

    #[test]
    fn parses_message_id_from_bytes() {
        let raw = b"From: a@b.com\r\nMessage-ID: <keep.this@host>\r\nSubject: hi\r\n\r\nbody <nope@x>";
        assert_eq!(message_id_in(raw).as_deref(), Some("<keep.this@host>"));
        // Folded header.
        let folded = b"Subject: x\r\nMessage-Id:\r\n <folded@host>\r\n\r\nbody";
        assert_eq!(message_id_in(folded).as_deref(), Some("<folded@host>"));
        // LF-only separators, case-insensitive key.
        let lf = b"message-id: <lower@host>\n\nbody";
        assert_eq!(message_id_in(lf).as_deref(), Some("<lower@host>"));
        assert_eq!(message_id_in(b"Subject: none\r\n\r\nbody"), None);
    }

    #[test]
    fn time_round_trips() {
        let ns = 1_765_800_000_i64 * 1_000_000_000 + 250_000_000;
        assert_eq!(dt_to_ns(ns_to_dt(ns)), ns);
    }
}
