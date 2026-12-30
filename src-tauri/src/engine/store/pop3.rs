//! POP3 e-mail backup: a mailbox's inbox as a read-only folder of `.eml` files.
//!
//! POP3 only gives access to the inbox, so every message appears as `INBOX/<id>.eml` — the same
//! names an IMAP connection uses (Message-ID, or a hash of date/subject/sender when there is
//! none), so a POP3 backup and an IMAP backup of the same account look the same.
//!
//! The store is read-only: Skink Sync never deletes or changes mail on a POP3 server. It can be
//! the source of a Backup or Mirror job (`save_job` refuses anything else).
//!
//! Always encrypted: TLS from the first byte (port 995), or STLS on port 110; there is no plaintext
//! fallback. Messages are capped at 256 MB. A POP3 server allows one session per mailbox, so the
//! store keeps a single connection and reconnects (re-listing by UIDL) after an error.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Cursor, Read, Write};
use std::net::TcpStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::Duration;

use native_tls::{TlsConnector, TlsStream};

use super::imap::{envelope_key, file_id, message_id_in, message_rel, split_rel};
use super::sftp::tcp_connect;
use super::{Connection, Item, Meta, Secret, Store};
use crate::engine::util::CANCELLED;

const IO_TIMEOUT: Duration = Duration::from_secs(60);
/// The one folder a POP3 mailbox has.
pub const INBOX: &str = "INBOX";
const MAX_MESSAGE_BYTES: u64 = 256 * 1024 * 1024;
/// Most bytes of one reply line, and of a TOP header block.
const MAX_LINE: usize = 64 * 1024;
const MAX_HEADERS: usize = 1024 * 1024;
const READ_ONLY: &str = "POP3 connections are read-only: Skink Sync never changes or deletes mail on a POP3 server. Use it as the source of a Backup or Mirror job.";

struct Cfg {
    host: String,
    port: u16,
    user: String,
    password: String,
    insecure: bool,
    /// Upgrade a plain connection with STLS (port 110) instead of TLS from the first byte.
    starttls: bool,
}

/// One listed message.
#[derive(Clone)]
struct Msg {
    uidl: String,
    size: u64,
    mtime: i64,
}

struct Sess {
    io: BufReader<TlsStream<TcpStream>>,
    /// Message number in this session, by UIDL.
    num: HashMap<String, u32>,
}

pub struct Pop3 {
    label: String,
    /// Folder the messages appear in: "INBOX" when the job points at the whole mailbox, "" when
    /// it points at INBOX itself.
    dir: String,
    cfg: Cfg,
    sess: Mutex<Option<Sess>>,
    /// rel → message, filled by `walk` (or on demand).
    index: Mutex<HashMap<String, Msg>>,
    /// Header details by UIDL, so a re-walk in the same run does not fetch them again.
    known: Mutex<HashMap<String, (String, i64)>>,
    /// Last downloaded message (stat is followed by open_read of the same file).
    body: Mutex<Option<(String, Vec<u8>)>>,
}

// ---------------------------------------------------------------------------------------------
// Protocol
// ---------------------------------------------------------------------------------------------

fn tls(cfg: &Cfg) -> Result<TlsConnector, String> {
    let mut b = TlsConnector::builder();
    if cfg.insecure {
        b.danger_accept_invalid_certs(true);
        b.danger_accept_invalid_hostnames(true);
    }
    b.build().map_err(|e| format!("Could not set up TLS: {e}"))
}

fn read_line<R: BufRead>(r: &mut R) -> Result<Vec<u8>, String> {
    let mut line = Vec::new();
    let n = r.by_ref().take(MAX_LINE as u64).read_until(b'\n', &mut line).map_err(|e| format!("connection error ({e})"))?;
    if n == 0 {
        return Err("the server closed the connection".into());
    }
    if !line.ends_with(b"\n") {
        return Err("the server sent an over-long line".into());
    }
    Ok(line)
}

/// A single-line reply: `Ok(text after +OK)` or `Err(server text)`.
fn status<R: BufRead>(r: &mut R) -> Result<String, String> {
    let line = read_line(r)?;
    let s = String::from_utf8_lossy(&line).trim_end().to_string();
    if let Some(rest) = s.strip_prefix("+OK") {
        Ok(rest.trim().to_string())
    } else {
        Err(s.strip_prefix("-ERR").unwrap_or(&s).trim().to_string())
    }
}

/// Read a multi-line body after +OK up to the terminating ".", undoing dot-stuffing. Lines keep
/// their own line endings, so a message comes back byte for byte as the server stores it.
fn read_multiline<R: BufRead>(r: &mut R, limit: u64) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    loop {
        let mut line = Vec::new();
        let n = r.by_ref().take(MAX_LINE as u64 * 16).read_until(b'\n', &mut line).map_err(|e| format!("connection error ({e})"))?;
        if n == 0 {
            return Err("the server closed the connection".into());
        }
        if line == b".\r\n" || line == b".\n" {
            return Ok(out);
        }
        let l = if line.starts_with(b"..") { &line[1..] } else { &line[..] };
        out.extend_from_slice(l);
        if out.len() as u64 > limit {
            return Err(format!("reply larger than {} MB", limit / 1_048_576));
        }
    }
}

impl Sess {
    fn cmd(&mut self, c: &str) -> Result<String, String> {
        let s = self.io.get_mut();
        s.write_all(format!("{c}\r\n").as_bytes()).and_then(|_| s.flush()).map_err(|e| format!("connection error ({e})"))?;
        status(&mut self.io)
    }

    fn multi(&mut self, c: &str, limit: u64) -> Result<Vec<u8>, String> {
        self.cmd(c)?;
        read_multiline(&mut self.io, limit)
    }
}

fn connect(cfg: &Cfg) -> Result<Sess, String> {
    let at = format!("{}:{}", cfg.host.trim(), cfg.port);
    let tcp = tcp_connect(&cfg.host, cfg.port)?;
    let _ = tcp.set_read_timeout(Some(IO_TIMEOUT));
    let _ = tcp.set_write_timeout(Some(IO_TIMEOUT));
    let connector = tls(cfg)?;
    let host = cfg.host.trim();
    let tls_err = |e: &dyn std::fmt::Display| {
        format!("Could not start a secure session with {at} ({e}). If this is a self-signed server, allow self-signed certificates.")
    };
    let stream = if !cfg.starttls {
        connector.connect(host, tcp).map_err(|e| tls_err(&e))?
    } else {
        // Plain greeting, then upgrade with STLS. Without STLS we stop: no password in the clear.
        let mut plain = BufReader::new(tcp);
        status(&mut plain).map_err(|e| format!("{at} is not answering as a POP3 server ({e})"))?;
        plain.get_mut().write_all(b"STLS\r\n").map_err(|e| format!("connection error ({e})"))?;
        status(&mut plain).map_err(|_| {
            format!("{at} does not offer encryption (STLS). Skink Sync will not send your password unencrypted; use port 995 if the server supports it.")
        })?;
        connector.connect(host, plain.into_inner()).map_err(|e| tls_err(&e))?
    };
    let mut s = Sess { io: BufReader::new(stream), num: HashMap::new() };
    if !cfg.starttls {
        status(&mut s.io).map_err(|e| format!("{at} is not answering as a POP3 server ({e})"))?;
    }
    s.cmd(&format!("USER {}", cfg.user))
        .and_then(|_| s.cmd(&format!("PASS {}", cfg.password)))
        .map_err(|e| format!("Sign-in to {} failed ({e}). Many providers need an app password for POP3.", cfg.host.trim()))?;
    Ok(s)
}

/// `n uid` / `n size` lines of a UIDL or LIST reply.
fn pairs(body: &[u8]) -> Vec<(u32, String)> {
    String::from_utf8_lossy(body)
        .lines()
        .filter_map(|l| {
            let mut it = l.split_whitespace();
            Some((it.next()?.parse().ok()?, it.next()?.to_string()))
        })
        .collect()
}

/// Header fields needed for the file name and date: (Message-ID, Date, Subject, From address).
fn header_fields(head: &[u8]) -> (Option<String>, Option<String>, Option<String>, String) {
    let text = String::from_utf8_lossy(head);
    // Unfold: a line starting with whitespace continues the previous one.
    let mut fields: Vec<String> = vec![];
    for line in text.lines() {
        if line.is_empty() {
            break;
        }
        if line.starts_with(' ') || line.starts_with('\t') {
            if let Some(last) = fields.last_mut() {
                last.push(' ');
                last.push_str(line.trim());
            }
        } else {
            fields.push(line.to_string());
        }
    }
    let get = |name: &str| {
        fields.iter().find_map(|f| {
            let (k, v) = f.split_once(':')?;
            k.trim().eq_ignore_ascii_case(name).then(|| v.trim().to_string())
        })
    };
    let from = get("From")
        .map(|f| match (f.rfind('<'), f.rfind('>')) {
            (Some(a), Some(b)) if a < b => f[a + 1..b].trim().to_string(),
            _ => f.trim().to_string(),
        })
        .unwrap_or_default();
    (message_id_in(head), get("Date"), get("Subject"), from)
}

fn date_ns(date: Option<&str>) -> i64 {
    date.and_then(|d| chrono::DateTime::parse_from_rfc2822(d.trim()).ok())
        .map(|t| t.timestamp() * 1_000_000_000)
        .unwrap_or(0)
}

// ---------------------------------------------------------------------------------------------
// Store
// ---------------------------------------------------------------------------------------------

impl Pop3 {
    /// Run `f` on the session, connecting first; one reconnect after a connection error.
    fn with<T>(&self, f: impl Fn(&mut Sess) -> Result<T, String>) -> Result<T, String> {
        let mut guard = self.sess.lock().unwrap();
        for attempt in 0..2 {
            if guard.is_none() {
                let mut s = connect(&self.cfg)?;
                let body = s.multi("UIDL", 64 * 1024 * 1024).map_err(|e| format!("The server cannot list messages by id (UIDL): {e}"))?;
                s.num = pairs(&body).into_iter().map(|(n, u)| (u, n)).collect();
                *guard = Some(s);
            }
            match f(guard.as_mut().unwrap()) {
                Err(e) if attempt == 0 && (e.starts_with("connection error") || e.contains("closed the connection")) => *guard = None,
                r => return r,
            }
        }
        unreachable!()
    }

    /// List the mailbox: every message with its file name, size and date. Header details are
    /// fetched once per message (TOP n 0) and remembered.
    fn list(&self, cancel: &AtomicBool) -> Result<Vec<(String, Msg)>, String> {
        // A POP3 session sees the mailbox as it was when the session began: start a fresh one so
        // mail that arrived since is listed.
        if let Some(mut old) = self.sess.lock().unwrap().take() {
            let _ = old.cmd("QUIT");
        }
        let known = self.known.lock().unwrap().clone();
        let (listed, fresh) = self.with(|s| {
            let sizes: HashMap<u32, u64> =
                pairs(&s.multi("LIST", 64 * 1024 * 1024)?).into_iter().filter_map(|(n, sz)| Some((n, sz.parse().ok()?))).collect();
            let mut by_num: Vec<(u32, String)> = s.num.iter().map(|(u, n)| (*n, u.clone())).collect();
            by_num.sort();
            let mut out = vec![];
            let mut fresh = vec![];
            for (n, uidl) in by_num {
                if cancel.load(Ordering::Relaxed) {
                    return Err(CANCELLED.into());
                }
                let (id, mtime) = match known.get(&uidl) {
                    Some(k) => k.clone(),
                    None => {
                        let head = s.multi(&format!("TOP {n} 0"), MAX_HEADERS as u64)?;
                        let (mid, date, subject, from) = header_fields(&head);
                        let key = envelope_key(date.as_deref().map(str::as_bytes), subject.as_deref().map(str::as_bytes), &from);
                        let v = (file_id(mid.as_deref().map(str::as_bytes), &key), date_ns(date.as_deref()));
                        fresh.push((uidl.clone(), v.clone()));
                        v
                    }
                };
                out.push((id, Msg { uidl, size: sizes.get(&n).copied().unwrap_or(0), mtime }));
            }
            Ok((out, fresh))
        })?;
        self.known.lock().unwrap().extend(fresh);
        // Unique names: a second message with the same id gets its UIDL appended.
        let mut seen = std::collections::HashSet::new();
        let mut index = HashMap::new();
        let mut out = vec![];
        for (id, m) in listed {
            let name = if seen.insert(id.clone()) {
                id
            } else {
                let u: String = m.uidl.chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '_' }).collect();
                format!("{id}~{u}")
            };
            let rel = message_rel(&self.dir, &name);
            index.insert(rel.clone(), m.clone());
            out.push((rel, m));
        }
        *self.index.lock().unwrap() = index;
        Ok(out)
    }

    fn find(&self, rel: &str) -> Result<Option<Msg>, String> {
        let rel = rel.trim_matches('/');
        if let Some(m) = self.index.lock().unwrap().get(rel) {
            return Ok(Some(m.clone()));
        }
        let never = AtomicBool::new(false);
        Ok(self.list(&never)?.into_iter().find(|(r, _)| r == rel).map(|(_, m)| m))
    }

    /// The message bytes, downloaded once (the last one is kept for the read that follows `stat`).
    fn fetch(&self, rel: &str) -> Result<Option<(Vec<u8>, i64)>, String> {
        let Some(m) = self.find(rel)? else { return Ok(None) };
        if let Some((u, b)) = self.body.lock().unwrap().as_ref() {
            if *u == m.uidl {
                return Ok(Some((b.clone(), m.mtime)));
            }
        }
        if m.size > MAX_MESSAGE_BYTES {
            return Err(format!("message is {} MB, over the {} MB limit for e-mail backup", m.size / 1_048_576, MAX_MESSAGE_BYTES / 1_048_576));
        }
        let bytes = self.with(|s| match s.num.get(&m.uidl).copied() {
            Some(n) => s.multi(&format!("RETR {n}"), MAX_MESSAGE_BYTES).map(Some),
            None => Ok(None), // gone from the server since it was listed
        })?;
        Ok(bytes.map(|b| {
            *self.body.lock().unwrap() = Some((m.uidl.clone(), b.clone()));
            (b, m.mtime)
        }))
    }
}

impl Store for Pop3 {
    fn describe(&self) -> String {
        self.label.clone()
    }

    fn check_root(&self) -> Result<(), String> {
        self.with(|_| Ok(()))
    }

    fn walk(&self, prefix: &str, cancel: &AtomicBool, skip_dir: &dyn Fn(&str, &str) -> bool, out: &mut dyn FnMut(Item)) -> Result<(), String> {
        let prefix = prefix.trim_matches('/');
        if !(prefix.is_empty() || prefix == self.dir) || (!self.dir.is_empty() && skip_dir(INBOX, INBOX)) {
            return Ok(());
        }
        for (rel, m) in self.list(cancel)? {
            out(Item::File { rel, size: m.size, mtime: m.mtime });
        }
        Ok(())
    }

    fn stat(&self, rel: &str) -> Result<Option<Meta>, String> {
        Ok(self.fetch(rel)?.map(|(b, t)| Meta { size: b.len() as u64, mtime: t }))
    }

    fn sizes_exact(&self) -> bool {
        false
    }

    fn open_read(&self, rel: &str) -> Result<Box<dyn Read + Send + '_>, String> {
        let (b, _) = self.fetch(rel)?.ok_or_else(|| format!("message {} is no longer on the server", split_rel(rel).1))?;
        Ok(Box::new(Cursor::new(b)))
    }

    fn write(&self, _: &str, _: &mut dyn Read, _: u64, _: i64) -> Result<Meta, String> {
        Err(READ_ONLY.into())
    }

    fn delete(&self, _: &str) -> Result<(), String> {
        Err(READ_ONLY.into())
    }

    fn rename(&self, _: &str, _: &str) -> Result<(), String> {
        Err(READ_ONLY.into())
    }

    fn dir_exists(&self, rel: &str) -> bool {
        let r = rel.trim_matches('/');
        r.is_empty() || r == self.dir
    }

    fn remove_empty_dir(&self, _: &str) -> Result<bool, String> {
        Ok(false)
    }

    fn list_dirs(&self, rel: &str) -> Result<Vec<String>, String> {
        self.check_root()?;
        Ok(if rel.trim_matches('/').is_empty() && !self.dir.is_empty() { vec![INBOX.to_string()] } else { vec![] })
    }

    fn create_dir(&self, _: &str) -> Result<(), String> {
        Err(READ_ONLY.into())
    }
}

impl Drop for Pop3 {
    fn drop(&mut self) {
        // QUIT ends the session cleanly (no messages are marked for deletion, so none are removed).
        if let Ok(mut g) = self.sess.lock() {
            if let Some(s) = g.as_mut() {
                let _ = s.cmd("QUIT");
            }
        }
    }
}

pub fn open(c: &Connection, s: &Secret, path: &str) -> Result<Box<dyn Store>, String> {
    let path = path.trim_matches('/');
    let dir = match path {
        "" => INBOX.to_string(),
        p if p.eq_ignore_ascii_case(INBOX) => String::new(),
        p => return Err(format!("A POP3 mailbox only has an inbox; \"{p}\" does not exist")),
    };
    let port = if c.port == 0 { 995 } else { c.port };
    Ok(Box::new(Pop3 {
        label: format!("{} (POP3)", c.name),
        dir,
        cfg: Cfg { host: c.host.trim().to_string(), port, user: c.username.clone(), password: s.password.clone(), insecure: c.opt("insecure") == "1", starttls: port == 110 || c.opt("starttls") == "1" },
        sess: Mutex::new(None),
        index: Mutex::new(HashMap::new()),
        known: Mutex::new(HashMap::new()),
        body: Mutex::new(None),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn multiline_undoes_dot_stuffing_and_keeps_bytes() {
        let wire = b"Subject: x\r\n\r\n..leading dot\r\nplain\r\n.\r\nAFTER";
        let mut r = BufReader::new(&wire[..]);
        let body = read_multiline(&mut r, 1024).unwrap();
        assert_eq!(body, b"Subject: x\r\n\r\n.leading dot\r\nplain\r\n");
    }

    #[test]
    fn multiline_respects_the_limit() {
        let wire = b"aaaaaaaaaa\r\nbbbbbbbbbb\r\n.\r\n";
        assert!(read_multiline(&mut BufReader::new(&wire[..]), 8).is_err());
    }

    #[test]
    fn headers_are_unfolded_and_parsed() {
        let head = b"Message-ID:\r\n <abc@x.org>\r\nSubject: Hello\r\n there\r\nFrom: \"Alex\" <Alex@Test.Local>\r\nDate: Mon, 2 Dec 2024 10:00:00 +0000\r\n\r\nbody";
        let (mid, date, subject, from) = header_fields(head);
        assert_eq!(mid.as_deref(), Some("<abc@x.org>"));
        assert_eq!(subject.as_deref(), Some("Hello there"));
        assert_eq!(from, "Alex@Test.Local");
        assert_eq!(date_ns(date.as_deref()), 1733133600 * 1_000_000_000);
    }

    #[test]
    fn uidl_pairs() {
        assert_eq!(pairs(b"1 abc\r\n2 def\r\nbad\r\n"), vec![(1, "abc".into()), (2, "def".into())]);
    }
}
