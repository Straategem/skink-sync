//! FTP and FTPS (explicit `AUTH TLS` on port 21, or implicit TLS on port 990 with option
//! `implicit` = "1"). Passive mode. TLS through rustls with the ring provider; option `insecure`
//! = "1" accepts any certificate (self-signed NAS certificates), default off.
//!
//! Listings use MLSD when the server offers MLST (exact size and UTC modification time), else
//! `LIST -a`/`LIST`, with times from MDTM when available so they are stable and match `stat`.
//! Modification times are set with MFMT when the server supports it.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::collections::HashSet;
use std::sync::{Arc, Mutex};

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::CryptoProvider;
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{ClientConfig, DigitallySignedStruct, RootCertStore, SignatureScheme};
use suppaftp::types::FileType;
use suppaftp::{FtpError, Mode, RustlsConnector, RustlsFtpStream, Status, TransferStream};

use super::sftp::{always, tcp_connect, Counted, Fail, Pool, CONNECT_TIMEOUT, IO_TIMEOUT};
use super::{join, parent, part_rel, Connection, Item, Meta, Secret, Store};
use crate::engine::util::{is_internal, read_full, CANCELLED};

const BUF: usize = 256 * 1024;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tls {
    None,
    Explicit,
    Implicit,
}

struct Cfg {
    host: String,
    port: u16,
    user: String,
    password: String,
    tls: Tls,
    tls_config: Option<Arc<ClientConfig>>,
}

struct Sess {
    ftp: RustlsFtpStream,
    /// Login folder from PWD, without trailing slash ("" for "/").
    home: String,
    mlst: bool,
    mdtm: bool,
    mfmt: bool,
    /// Whether `LIST -a` is honoured (None = not tried yet).
    list_a: Option<bool>,
}

// ---------------------------------------------------------------------------------------------
// TLS
// ---------------------------------------------------------------------------------------------

/// Accepts any certificate but still checks the handshake signatures (option `insecure`).
#[derive(Debug)]
struct AcceptAny(Arc<CryptoProvider>);

impl ServerCertVerifier for AcceptAny {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }
    fn verify_tls12_signature(&self, message: &[u8], cert: &CertificateDer<'_>, dss: &DigitallySignedStruct) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(message, cert, dss, &self.0.signature_verification_algorithms)
    }
    fn verify_tls13_signature(&self, message: &[u8], cert: &CertificateDer<'_>, dss: &DigitallySignedStruct) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.0.signature_verification_algorithms)
    }
    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}

// ring is the provider already in the binary (via ureq); the alternative, aws-lc-rs, needs
// cmake/nasm to build on Windows. ring's provider is deprecated only for lacking post-quantum
// key exchange.
#[allow(deprecated)]
fn tls_config(insecure: bool) -> Result<Arc<ClientConfig>, String> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let b = ClientConfig::builder_with_provider(provider.clone()).with_safe_default_protocol_versions().map_err(|e| e.to_string())?;
    let cfg = if insecure {
        b.dangerous().with_custom_certificate_verifier(Arc::new(AcceptAny(provider))).with_no_client_auth()
    } else {
        let roots = RootCertStore { roots: webpki_roots::TLS_SERVER_ROOTS.to_vec() };
        b.with_root_certificates(roots).with_no_client_auth()
    };
    // Data connections resume the control connection's TLS session (rustls' default cache),
    // which servers such as vsftpd (require_ssl_reuse) insist on.
    Ok(Arc::new(cfg))
}

fn tls_error(e: &FtpError, at: &str) -> String {
    let s = e.to_string();
    if s.contains("certificate") || s.contains("Certificate") {
        format!("The server's certificate for {at} could not be verified ({s}). If you trust this server, allow self-signed certificates for this connection.")
    } else {
        format!("Could not start a secure (TLS) session with {at} ({s})")
    }
}

// ---------------------------------------------------------------------------------------------
// Connecting
// ---------------------------------------------------------------------------------------------

fn code(e: &FtpError) -> Option<u32> {
    match e {
        FtpError::UnexpectedResponse(r) => Some(r.status.code()),
        _ => None,
    }
}

/// The text of a reply without its leading code, e.g. "No such file".
fn reply_text(r: &suppaftp::types::Response) -> String {
    let s = r.as_string().unwrap_or_default();
    let s = s.lines().last().unwrap_or("").trim();
    s.get(4..).unwrap_or(s).trim().to_string()
}

/// Classify an FTP error. Negative replies (4xx/5xx except 421) leave the session usable.
fn fail(e: FtpError, what: &str) -> Fail {
    match e {
        FtpError::UnexpectedResponse(r) if r.status.code() != 421 => Fail::Op(format!("{what}: {}", reply_text(&r))),
        FtpError::UnexpectedResponse(r) => Fail::Conn(format!("{what}: {}", reply_text(&r))),
        FtpError::ConnectionError(io) => Fail::Conn(format!("{what}: connection lost ({io})")),
        e => Fail::Conn(format!("{what}: {e}")),
    }
}

/// 550 (and friends): the file or folder is not there (or not accessible).
fn is_missing(e: &FtpError) -> bool {
    matches!(code(e), Some(450) | Some(550) | Some(553))
}

fn connect(c: &Cfg) -> Result<Sess, String> {
    let tcp = tcp_connect(&c.host, c.port)?;
    let at = format!("{}:{}", c.host.trim(), c.port);
    let _ = tcp.set_read_timeout(Some(IO_TIMEOUT));
    let _ = tcp.set_write_timeout(Some(IO_TIMEOUT));
    let ipv6 = tcp.peer_addr().map(|a| a.is_ipv6()).unwrap_or(false);
    let host = c.host.trim().to_string();
    let mut ftp = match (c.tls, &c.tls_config) {
        (Tls::Implicit, Some(cfg)) => RustlsFtpStream::connect_secure_implicit_with_stream(tcp, RustlsConnector::from(cfg.clone()), &host)
            .map_err(|e| tls_error(&e, &at))?,
        _ => RustlsFtpStream::connect_with_stream(tcp).map_err(|e| format!("{at} did not answer as an FTP server ({e})"))?,
    };
    ftp = ftp.passive_stream_builder(|addr: SocketAddr| {
        let s = TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT).map_err(FtpError::ConnectionError)?;
        let _ = s.set_read_timeout(Some(IO_TIMEOUT));
        let _ = s.set_write_timeout(Some(IO_TIMEOUT));
        let _ = s.set_nodelay(true);
        Ok(s)
    });
    if c.tls == Tls::Explicit {
        if let Some(cfg) = &c.tls_config {
            ftp = ftp.into_secure(RustlsConnector::from(cfg.clone()), &host).map_err(|e| match code(&e) {
                Some(_) => format!("{at} does not support FTPS (AUTH TLS). Use plain FTP or implicit TLS."),
                None => tls_error(&e, &at),
            })?;
        }
    }
    // Passive mode; servers behind NAT often announce a private address, so connect to the
    // control connection's address instead. IPv6 needs EPSV.
    if ipv6 {
        ftp.set_mode(Mode::ExtendedPassive);
    } else {
        ftp.set_mode(Mode::Passive);
        ftp.set_passive_nat_workaround(true);
    }
    let user = if c.user.is_empty() { "anonymous" } else { c.user.as_str() };
    ftp.login(user, c.password.as_str()).map_err(|e| match code(&e) {
        Some(530) | Some(430) | Some(331) | Some(332) => "The server rejected the user name or password".to_string(),
        _ => format!("Signing in to {at} failed ({})", fail(e, "login").text()),
    })?;
    ftp.transfer_type(FileType::Binary).map_err(|e| format!("{at}: {}", fail(e, "binary mode").text()))?;
    let feats: Vec<String> = ftp.feat().map(|f| f.keys().map(|k| k.to_ascii_uppercase()).collect()).unwrap_or_default();
    let has = |f: &str| feats.iter().any(|k| k == f);
    if has("UTF8") {
        let _ = ftp.opts("UTF8", Some("ON"));
    }
    let home = ftp.pwd().map_err(|e| format!("{at}: {}", fail(e, "PWD").text()))?;
    Ok(Sess {
        home: home.trim_end_matches('/').to_string(),
        mlst: has("MLST"),
        mdtm: has("MDTM"),
        mfmt: has("MFMT"),
        list_a: None,
        ftp,
    })
}

pub fn open(c: &Connection, s: &Secret, path: &str) -> Result<Box<dyn Store>, String> {
    Ok(Box::new(open_ftp(c, s, path)?))
}

fn open_ftp(c: &Connection, s: &Secret, path: &str) -> Result<Ftp, String> {
    let tls = match (c.kind.as_str(), c.opt("implicit") == "1") {
        ("ftps", true) => Tls::Implicit,
        ("ftps", false) => Tls::Explicit,
        _ => Tls::None,
    };
    let cfg = Cfg {
        host: c.host.clone(),
        port: match (c.port, tls) {
            (0, Tls::Implicit) => 990,
            (0, _) => 21,
            (p, _) => p,
        },
        user: c.username.clone(),
        password: s.password.clone(),
        tls,
        tls_config: if tls == Tls::None { None } else { Some(tls_config(c.opt("insecure") == "1")?) },
    };
    Ok(Ftp {
        label: format!("{} ({}) /{}", c.name, c.kind_label(), path.trim_matches('/')),
        root: path.trim_matches('/').to_string(),
        pool: Pool::new(Box::new(move || connect(&cfg))),
        dirs: Mutex::new(HashSet::new()),
    })
}

// ---------------------------------------------------------------------------------------------
// Listings
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
struct Entry {
    name: String,
    dir: bool,
    file: bool,
    size: u64,
    /// Nanoseconds; exact from MLSD/MLST, approximate from LIST.
    mtime: i64,
    /// Whether `mtime` came from a machine listing (exact) rather than LIST.
    exact: bool,
}

/// `YYYYMMDDHHMMSS[.sss]` (UTC) → nanoseconds since the epoch.
fn parse_time(s: &str) -> Option<i64> {
    let s = s.trim();
    let (main, frac) = s.split_once('.').unwrap_or((s, ""));
    if main.len() != 14 || !main.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let n = |a: usize, b: usize| main[a..b].parse::<u32>().ok();
    let dt = chrono::NaiveDate::from_ymd_opt(n(0, 4)? as i32, n(4, 6)?, n(6, 8)?)?.and_hms_opt(n(8, 10)?, n(10, 12)?, n(12, 14)?)?;
    let mut nanos = 0i64;
    if !frac.is_empty() {
        let digits: String = frac.chars().take_while(|c| c.is_ascii_digit()).take(9).collect();
        nanos = format!("{digits:0<9}").parse().ok()?;
    }
    Some(dt.and_utc().timestamp() * 1_000_000_000 + nanos)
}

/// Nanoseconds → `YYYYMMDDHHMMSS` (UTC), for MFMT.
fn format_time(nanos: i64) -> Option<String> {
    let dt = chrono::DateTime::from_timestamp(nanos.div_euclid(1_000_000_000), 0)?;
    Some(dt.format("%Y%m%d%H%M%S").to_string())
}

/// One MLSD line (or the MLST fact line): `type=file;size=12;modify=20240101120000; name`.
fn parse_mlsd(line: &str) -> Option<Entry> {
    let line = line.trim_start_matches(' ').trim_end_matches(['\r', '\n']);
    let (facts, name) = line.split_once(' ')?;
    let mut e = Entry { name: name.to_string(), dir: false, file: false, size: 0, mtime: 0, exact: false };
    for f in facts.split(';') {
        let Some((k, v)) = f.split_once('=') else { continue };
        match k.to_ascii_lowercase().as_str() {
            "type" => match v.to_ascii_lowercase().as_str() {
                "file" => e.file = true,
                "dir" => e.dir = true,
                _ => {} // cdir, pdir, links, devices
            },
            "size" | "sizd" => e.size = v.parse().unwrap_or(0),
            "modify" => {
                if let Some(t) = parse_time(v) {
                    e.mtime = t;
                    e.exact = true;
                }
            }
            _ => {}
        }
    }
    (e.dir || e.file).then_some(e)
}

const MONTHS: [&str; 12] = ["jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec"];

/// Split off the first whitespace-separated token: (token, rest after the following spaces).
fn token(s: &str) -> Option<(&str, &str)> {
    let s = s.trim_start();
    if s.is_empty() {
        return None;
    }
    let end = s.find(char::is_whitespace).unwrap_or(s.len());
    Some((&s[..end], &s[end..]))
}

/// One LIST line, Unix (`ls -l`) or DOS/IIS style. `now` (seconds) resolves year-less dates.
fn parse_list(line: &str, now: i64) -> Option<Entry> {
    let line = line.trim_end_matches(['\r', '\n']);
    let first = line.chars().next()?;
    if first.is_ascii_digit() {
        return parse_dos(line);
    }
    let kind = first;
    if !matches!(kind, '-' | 'd') {
        return None; // links, devices, "total 12"
    }
    // Tokens up to the date: perms links owner [group] size month day time|year name.
    let mut rest = line;
    let mut toks: Vec<&str> = vec![];
    loop {
        let (t, r) = token(rest)?;
        toks.push(t);
        rest = r;
        let n = toks.len();
        if n >= 4 {
            // toks[n-3] = month, toks[n-2] = day, toks[n-1] = time or year
            let month = MONTHS.iter().position(|m| toks[n - 3].eq_ignore_ascii_case(m));
            let day = toks[n - 2].parse::<u32>().ok().filter(|d| (1..=31).contains(d));
            let tail = toks[n - 1];
            let time_or_year = tail.contains(':') || (tail.len() == 4 && tail.parse::<u32>().is_ok());
            if let (Some(m), Some(d), true) = (month, day, time_or_year) {
                let size = toks[n - 4].parse::<u64>().ok()?;
                let name = rest.strip_prefix(' ').unwrap_or(rest.trim_start());
                if name.is_empty() {
                    return None;
                }
                let mtime = unix_list_time(m as u32 + 1, d, tail, now)?;
                return Some(Entry { name: name.to_string(), dir: kind == 'd', file: kind == '-', size, mtime, exact: false });
            }
        }
        if n > 12 {
            return None;
        }
    }
}

fn unix_list_time(month: u32, day: u32, tail: &str, now: i64) -> Option<i64> {
    let at = |y: i32, h: u32, mi: u32| chrono::NaiveDate::from_ymd_opt(y, month, day)?.and_hms_opt(h, mi, 0).map(|d| d.and_utc().timestamp());
    let secs = if let Some((h, mi)) = tail.split_once(':') {
        let (h, mi) = (h.parse().ok()?, mi.parse().ok()?);
        let year = chrono::DateTime::from_timestamp(now, 0)?.format("%Y").to_string().parse::<i32>().ok()?;
        // No year: the most recent such date that is not (much) in the future.
        match at(year, h, mi) {
            Some(t) if t <= now + 86_400 => t,
            _ => at(year - 1, h, mi)?,
        }
    } else {
        at(tail.parse().ok()?, 0, 0)?
    };
    Some(secs * 1_000_000_000)
}

/// `12-15-26  09:03PM       <DIR>          name` / `12-15-2026  21:03  1234 name`.
fn parse_dos(line: &str) -> Option<Entry> {
    let (date, rest) = token(line)?;
    let (time, rest) = token(rest)?;
    let (what, rest) = token(rest)?;
    let name = rest.trim_start().to_string();
    if name.is_empty() {
        return None;
    }
    let d: Vec<u32> = date.split(['-', '/']).map(|p| p.parse().ok()).collect::<Option<_>>()?;
    if d.len() != 3 {
        return None;
    }
    let year = if d[2] < 70 { 2000 + d[2] } else if d[2] < 100 { 1900 + d[2] } else { d[2] };
    let upper = time.to_ascii_uppercase();
    let pm = upper.ends_with("PM");
    let clock = upper.trim_end_matches("AM").trim_end_matches("PM");
    let (h, mi) = clock.split_once(':')?;
    let (mut h, mi): (u32, u32) = (h.parse().ok()?, mi.parse().ok()?);
    if upper.ends_with("AM") && h == 12 {
        h = 0;
    } else if pm && h < 12 {
        h += 12;
    }
    let t = chrono::NaiveDate::from_ymd_opt(year as i32, d[0], d[1])?.and_hms_opt(h, mi, 0)?.and_utc().timestamp();
    let dir = what.eq_ignore_ascii_case("<DIR>");
    let size = if dir { 0 } else { what.parse().ok()? };
    Some(Entry { name, dir, file: !dir, size, mtime: t * 1_000_000_000, exact: false })
}

fn now_secs() -> i64 {
    crate::engine::util::now_ms() / 1000
}

// ---------------------------------------------------------------------------------------------
// Store
// ---------------------------------------------------------------------------------------------

pub struct Ftp {
    // Only read by `Store::describe`, which the app does not call yet.
    #[allow(dead_code)]
    label: String,
    root: String,
    pool: Pool<Sess>,
    /// Folders known to exist (root-relative), so uploads need not check every time.
    dirs: Mutex<HashSet<String>>,
}

/// Absolute server path of `full` (root-relative path already joined) under the login folder.
fn abs_path(home: &str, full: &str) -> String {
    let full = full.trim_matches('/');
    match (home.is_empty(), full.is_empty()) {
        (_, true) if home.is_empty() => "/".into(),
        (_, true) => home.to_string(),
        _ => format!("{home}/{full}"),
    }
}

fn name_of(rel: &str) -> &str {
    rel.rsplit('/').next().unwrap_or(rel)
}

/// A download in progress (suppaftp does not export its rustls stream type by name).
trait Download: Read + Send {
    /// Close the data connection and read the server's verdict.
    fn done(self: Box<Self>) -> bool;
}

impl<T: suppaftp::TlsStream> Download for TransferStream<T>
where
    TransferStream<T>: Send,
{
    fn done(self: Box<Self>) -> bool {
        (*self).finish().is_ok()
    }
}

/// Streams a download; returns its session to the pool when finished cleanly.
struct Reader<'a> {
    stream: Option<Box<dyn Download>>,
    sess: Option<Sess>,
    pool: &'a Pool<Sess>,
    broken: bool,
    /// The whole file was read.
    eof: bool,
}

impl Read for Reader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let r = self.stream.as_mut().map(|s| s.read(buf)).unwrap_or(Ok(0));
        match r {
            Err(_) => self.broken = true,
            Ok(0) if !buf.is_empty() => self.eof = true,
            Ok(_) => {}
        }
        r
    }
}

impl Drop for Reader<'_> {
    fn drop(&mut self) {
        if let Some(st) = self.stream.take() {
            if self.eof && !self.broken {
                // Read the server's "226 transfer complete"; keep the session if all is well.
                if !st.done() {
                    self.broken = true;
                }
            } else {
                // Abandoned mid-transfer: servers answer that inconsistently (426, 226, or not at
                // all), so don't wait for the reply; discard the session instead.
                if let Some(s) = &self.sess {
                    let _ = s.ftp.get_ref().set_read_timeout(Some(std::time::Duration::from_millis(500)));
                }
                drop(st);
                self.broken = true;
            }
        }
        if let Some(s) = self.sess.take() {
            if !self.broken {
                self.pool.give(s);
            }
        }
    }
}

impl Ftp {
    fn full(&self, rel: &str) -> String {
        join(&self.root, rel.trim_matches('/'))
    }

    fn abs(&self, s: &Sess, rel: &str) -> String {
        abs_path(&s.home, &self.full(rel))
    }

    /// Entries of folder `rel` (no "." / ".."). `Err((missing, fail))`.
    fn list(&self, s: &mut Sess, rel: &str) -> Result<Vec<Entry>, (bool, Fail)> {
        let dir = self.abs(s, rel);
        let what = format!("Folder \"{}\"", self.full(rel));
        let err = |e: FtpError| (is_missing(&e), fail(e, &what));
        let entries: Vec<Entry> = if s.mlst {
            s.ftp.mlsd(Some(&dir)).map_err(err)?.iter().filter_map(|l| parse_mlsd(l)).collect()
        } else {
            // CWD then a bare LIST: paths with spaces or a leading "-" are not mistaken for options.
            s.ftp.cwd(&dir).map_err(err)?;
            let now = now_secs();
            let parse = |lines: Vec<String>| -> Vec<Entry> { lines.iter().filter_map(|l| parse_list(l, now)).collect() };
            let mut got = None;
            if s.list_a != Some(false) {
                // Accept "LIST -a" only if it visibly honoured -a (shows "."): a server that took
                // "-a" as a file name could otherwise report an empty folder.
                match s.ftp.list(Some("-a")) {
                    Ok(lines) if lines.iter().any(|l| parse_list(l, now).map(|e| e.name == ".").unwrap_or(false)) => {
                        s.list_a = Some(true);
                        got = Some(parse(lines));
                    }
                    Ok(_) => s.list_a = Some(false),
                    Err(e @ FtpError::UnexpectedResponse(_)) if code(&e) != Some(421) => s.list_a = Some(false),
                    Err(e) => return Err(err(e)),
                }
            }
            match got {
                Some(v) => v,
                None => parse(s.ftp.list(None).map_err(err)?),
            }
        };
        Ok(entries.into_iter().filter(|e| e.name != "." && e.name != ".." && !e.name.contains('/')).collect())
    }

    /// Size and time of a listed file, from the same source `stat` uses.
    fn entry_meta(&self, s: &mut Sess, rel: &str, e: &Entry) -> Result<Meta, Fail> {
        if e.exact || !s.mdtm {
            return Ok(Meta { size: e.size, mtime: e.mtime });
        }
        Ok(Meta { size: e.size, mtime: self.mdtm(s, rel)?.unwrap_or(e.mtime) })
    }

    fn mdtm(&self, s: &mut Sess, rel: &str) -> Result<Option<i64>, Fail> {
        let p = self.abs(s, rel);
        match s.ftp.custom_command(format!("MDTM {p}"), &[Status::File]) {
            Ok(r) => Ok(parse_time(&reply_text(&r))),
            Err(e) if is_missing(&e) => Ok(None),
            Err(e) => Err(fail(e, rel)),
        }
    }

    fn stat_in(&self, s: &mut Sess, rel: &str) -> Result<Option<Meta>, Fail> {
        let p = self.abs(s, rel);
        if s.mlst {
            return match s.ftp.mlst(Some(&p)) {
                Ok(line) => match parse_mlsd(&line) {
                    Some(e) if e.file => self.entry_meta(s, rel, &e).map(Some),
                    _ => Ok(None),
                },
                Err(e) if is_missing(&e) => Ok(None),
                Err(e) => Err(fail(e, rel)),
            };
        }
        // As walk sees it: the parent's listing (+ MDTM).
        let name = name_of(rel);
        match self.list(s, parent(rel)) {
            Ok(v) => match v.into_iter().find(|e| e.name == name) {
                Some(e) if e.file => self.entry_meta(s, rel, &e).map(Some),
                _ => Ok(None),
            },
            Err((true, _)) => Ok(None),
            Err((_, f)) => Err(f),
        }
    }

    /// `mkdir -p` (relative to the root's parent chain, from the login folder down).
    fn mkdirs(&self, s: &mut Sess, full: &str) {
        let full = full.trim_matches('/');
        if full.is_empty() || s.ftp.mkdir(abs_path(&s.home, full)).is_ok() {
            return;
        }
        let mut cur = String::new();
        for part in full.split('/') {
            cur = join(&cur, part);
            let _ = s.ftp.mkdir(abs_path(&s.home, &cur)); // exists already: fine
        }
    }

    fn dir_exists_in(&self, s: &mut Sess, full: &str) -> Result<bool, Fail> {
        let p = abs_path(&s.home, full);
        let r = s.ftp.cwd(&p);
        match r {
            Ok(()) => Ok(true),
            Err(e) if matches!(code(&e), Some(c) if c != 421) => Ok(false),
            Err(e) => Err(fail(e, full)),
        }
    }

    fn write_in(&self, s: &mut Sess, rel: &str, src: &mut dyn Read, size: u64, mtime: i64) -> Result<Meta, Fail> {
        let (dst, part) = (self.abs(s, rel), self.abs(s, &part_rel(rel)));
        // Make sure the folder exists first: some servers accept STOR (150) and only then fail.
        let folder = parent(&self.full(rel)).to_string();
        let known = folder.is_empty() || self.dirs.lock().unwrap_or_else(|e| e.into_inner()).contains(&folder);
        if !known {
            if !self.dir_exists_in(s, &folder)? {
                self.mkdirs(s, &folder);
            }
            self.dirs.lock().unwrap_or_else(|e| e.into_inner()).insert(folder);
        }
        let mut up = match s.ftp.put_with_stream(&part) {
            Ok(t) => t,
            Err(e) if is_missing(&e) => {
                self.mkdirs(s, parent(&self.full(rel)));
                s.ftp.put_with_stream(&part).map_err(|e| fail(e, &format!("cannot write {rel}")))?
            }
            Err(e) => return Err(fail(e, &format!("cannot write {rel}"))),
        };
        let mut buf = vec![0u8; BUF];
        let mut n = 0u64;
        loop {
            let k = match read_full(&mut &mut *src, &mut buf) {
                Ok(k) => k,
                // Source failed (or cancelled): abandon the session rather than guess its state.
                Err(e) => return Err(Fail::Conn(e.to_string())),
            };
            if k == 0 {
                break;
            }
            up.write_all(&buf[..k]).map_err(|e| Fail::Conn(format!("{rel}: {e}")))?;
            n += k as u64;
        }
        up.finish().map_err(|e| fail(e, rel))?;
        if n != size {
            let _ = s.ftp.rm(&part);
            return Err(Fail::Op(format!("{rel}: expected {size} bytes, got {n}")));
        }
        if s.mfmt {
            if let Some(ts) = format_time(mtime) {
                // Not fatal: `write` reports whatever time the server ends up with.
                let _ = s.ftp.custom_command(format!("MFMT {ts} {part}"), &[Status::File]);
            }
        }
        if let Err(e) = s.ftp.rename(&part, &dst) {
            // Some servers will not rename over an existing file.
            let _ = s.ftp.rm(&dst);
            if s.ftp.rename(&part, &dst).is_err() {
                let _ = s.ftp.rm(&part);
                return Err(fail(e, &format!("cannot replace {rel}")));
            }
        }
        self.stat_in(s, rel)?.ok_or_else(|| Fail::Op(format!("{rel}: not found after writing")))
    }
}

impl Store for Ftp {
    fn describe(&self) -> String {
        self.label.clone()
    }

    fn check_root(&self) -> Result<(), String> {
        self.pool
            .run(&always, |s| {
                if self.root.is_empty() {
                    return Ok(());
                }
                if self.dir_exists_in(s, &self.root)? {
                    return Ok(());
                }
                // A file with that name, or nothing at all?
                let p = abs_path(&s.home, &self.root);
                Err(Fail::Op(match s.ftp.size(&p) {
                    Ok(_) => format!("\"{}\" on the server is not a folder", self.root),
                    Err(_) => format!("Folder \"{}\" does not exist on the server", self.root),
                }))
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
            // Ok(Err(missing)) = the server refused the listing; Err = the connection failed.
            let listed = self.pool.run(&always, |s| match self.list(s, &dir) {
                Ok(v) => Ok(Ok(v)),
                Err((_, Fail::Conn(e))) => Err(Fail::Conn(e)),
                Err((missing, Fail::Op(_))) => Ok(Err(missing)),
            });
            let mut entries = match listed {
                Ok(Ok(v)) => v,
                // A missing starting point is simply empty (like a missing local folder).
                Ok(Err(true)) if dir == start => return Ok(()),
                Err(e) => return Err(e.text()),
                Ok(Err(_)) => {
                    out(Item::Unreadable(dir));
                    continue;
                }
            };
            entries.sort_by(|a, b| b.name.cmp(&a.name));
            let mut files = vec![];
            for e in entries {
                if is_internal(&e.name) {
                    continue;
                }
                let rel = join(&dir, &e.name);
                if e.dir {
                    if !skip_dir(&rel, &e.name) {
                        stack.push(rel);
                    }
                } else if e.file {
                    files.push((rel, e));
                }
            }
            if files.iter().any(|(_, e)| !e.exact) {
                // LIST times are coarse: ask MDTM per file (one session for the whole folder).
                let metas = self.pool.run(&always, |s| {
                    let mut v = Vec::with_capacity(files.len());
                    for (rel, e) in &files {
                        if cancel.load(Ordering::Relaxed) {
                            return Err(Fail::Op(CANCELLED.into()));
                        }
                        v.push(self.entry_meta(s, rel, e)?);
                    }
                    Ok(v)
                });
                match metas {
                    Ok(v) => {
                        for ((rel, _), m) in files.into_iter().zip(v) {
                            out(Item::File { rel, size: m.size, mtime: m.mtime });
                        }
                    }
                    Err(Fail::Op(e)) if e == CANCELLED => return Err(e),
                    Err(Fail::Conn(e)) => return Err(e),
                    Err(Fail::Op(_)) => out(Item::Unreadable(dir)),
                }
            } else {
                for (rel, e) in files {
                    out(Item::File { rel, size: e.size, mtime: e.mtime });
                }
            }
        }
        Ok(())
    }

    fn stat(&self, rel: &str) -> Result<Option<Meta>, String> {
        self.pool.run(&always, |s| self.stat_in(s, rel)).map_err(Fail::text)
    }

    fn open_read(&self, rel: &str) -> Result<Box<dyn Read + Send + '_>, String> {
        let (sess, stream) = self
            .pool
            .take_with(&always, |s| {
                let p = self.abs(s, rel);
                s.ftp.retr_as_stream(&p).map_err(|e| fail(e, &format!("cannot read {rel}")))
            })
            .map_err(Fail::text)?;
        Ok(Box::new(Reader { stream: Some(Box::new(stream)), sess: Some(sess), pool: &self.pool, broken: false, eof: false }))
    }

    fn write(&self, rel: &str, src: &mut dyn Read, size: u64, mtime: i64) -> Result<Meta, String> {
        let used = std::cell::Cell::new(0u64);
        let mut src = Counted { inner: src, count: &used };
        // Retry on a fresh session only while the source is untouched.
        let retry_ok = || used.get() == 0;
        self.pool.run(&retry_ok, |s| self.write_in(s, rel, &mut src, size, mtime)).map_err(Fail::text)
    }

    fn delete(&self, rel: &str) -> Result<(), String> {
        self.pool
            .run(&always, |s| {
                let p = self.abs(s, rel);
                match s.ftp.rm(&p) {
                    Ok(()) => Ok(()),
                    Err(e) if code(&e).is_some() && code(&e) != Some(421) => match self.stat_in(s, rel)? {
                        None => Ok(()), // gone, or a folder
                        Some(_) => Err(fail(e, &format!("cannot delete {rel}"))),
                    },
                    Err(e) => Err(fail(e, &format!("cannot delete {rel}"))),
                }
            })
            .map_err(Fail::text)
    }

    fn rename(&self, from: &str, to: &str) -> Result<(), String> {
        self.pool
            .run(&always, |s| {
                let (a, b) = (self.abs(s, from), self.abs(s, to));
                if s.ftp.rename(&a, &b).is_ok() {
                    return Ok(());
                }
                self.mkdirs(s, parent(&self.full(to)));
                s.ftp.rename(&a, &b).map_err(|e| fail(e, &format!("cannot move {from} to {to}")))
            })
            .map_err(Fail::text)
    }

    fn dir_exists(&self, rel: &str) -> bool {
        self.pool.run(&always, |s| self.dir_exists_in(s, &self.full(rel))).unwrap_or(false)
    }

    fn remove_empty_dir(&self, rel: &str) -> Result<bool, String> {
        if rel.trim_matches('/').is_empty() {
            return Ok(false);
        }
        self.pool
            .run(&always, |s| match self.list(s, rel) {
                Ok(v) if v.is_empty() => {
                    let p = self.abs(s, rel);
                    // Leave the folder before removing it (some servers refuse otherwise).
                    let _ = s.ftp.cwd(if s.home.is_empty() { "/" } else { &s.home });
                    let gone = s.ftp.rmdir(&p).is_ok();
                    if gone {
                        self.dirs.lock().unwrap_or_else(|e| e.into_inner()).clear();
                    }
                    Ok(gone)
                }
                Ok(_) => Ok(false),
                Err((true, _)) => Ok(false),
                Err((_, f)) => Err(f),
            })
            .map_err(Fail::text)
    }

    fn list_dirs(&self, rel: &str) -> Result<Vec<String>, String> {
        let mut v: Vec<String> = self
            .pool
            .run(&always, |s| self.list(s, rel).map_err(|(_, f)| f))
            .map_err(Fail::text)?
            .into_iter()
            .filter(|e| e.dir && !is_internal(&e.name))
            .map(|e| e.name)
            .collect();
        v.sort_by_key(|s| s.to_lowercase());
        Ok(v)
    }

    fn create_dir(&self, rel: &str) -> Result<(), String> {
        self.pool
            .run(&always, |s| {
                let full = self.full(rel);
                self.mkdirs(s, &full);
                if full.is_empty() || self.dir_exists_in(s, &full)? {
                    Ok(())
                } else {
                    Err(Fail::Op(format!("Could not create the folder \"{full}\" on the server")))
                }
            })
            .map_err(Fail::text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::store::sftp::tests::{exercise, server_from_env};

    const T: i64 = 1_765_800_000; // 2025-12-15 12:00:00 UTC

    #[test]
    fn times() {
        assert_eq!(parse_time("20251215120000"), Some(T * 1_000_000_000));
        assert_eq!(parse_time("20251215120000.5"), Some(T * 1_000_000_000 + 500_000_000));
        assert_eq!(parse_time("20251215120000.123"), Some(T * 1_000_000_000 + 123_000_000));
        assert_eq!(parse_time("2025121512"), None);
        assert_eq!(parse_time("2025121512000x"), None);
        assert_eq!(format_time(T * 1_000_000_000 + 999).as_deref(), Some("20251215120000"));
    }

    #[test]
    fn mlsd_lines() {
        let e = parse_mlsd("type=file;size=1234;modify=20251215120000.250;UNIX.mode=0644; my file.txt").unwrap();
        assert_eq!(e, Entry { name: "my file.txt".into(), dir: false, file: true, size: 1234, mtime: T * 1_000_000_000 + 250_000_000, exact: true });
        let e = parse_mlsd("Type=dir;Modify=20251215120000; docs").unwrap();
        assert!(e.dir && !e.file);
        assert!(parse_mlsd("type=cdir;modify=20251215120000; .").is_none());
        assert!(parse_mlsd("type=pdir; ..").is_none());
        assert!(parse_mlsd("type=OS.unix=slink:/x; link").is_none());
        // MLST fact line (leading space, full path).
        let e = parse_mlsd(" type=file;size=5;modify=20251215120000; /home/u/a.txt").unwrap();
        assert_eq!((e.name.as_str(), e.size), ("/home/u/a.txt", 5));
    }

    #[test]
    fn list_lines() {
        let now = T + 3600;
        let e = parse_list("-rw-r--r--   1 owner    group        1234 Dec 15 11:30 my  file.txt", now).unwrap();
        assert_eq!(e.name, "my  file.txt");
        assert_eq!((e.file, e.dir, e.size), (true, false, 1234));
        assert_eq!(e.mtime, (T - 1800) * 1_000_000_000);
        // No group column; year form.
        let e = parse_list("drwxr-xr-x 3 owner 4096 Jan  2  2024 Photos 2024", now).unwrap();
        assert_eq!((e.name.as_str(), e.dir, e.size), ("Photos 2024", true, 4096));
        assert_eq!(e.mtime, 1_704_153_600 * 1_000_000_000);
        // A date later in the year than "now" belongs to last year.
        let e = parse_list("-rw-r--r-- 1 1 1 5 Dec 31 23:00 late", now).unwrap();
        assert_eq!(e.mtime, chrono::NaiveDate::from_ymd_opt(2024, 12, 31).unwrap().and_hms_opt(23, 0, 0).unwrap().and_utc().timestamp() * 1_000_000_000);
        // Names that look like dates or numbers.
        let e = parse_list("-rw-r--r-- 1 u g 7 Mar 3 10:00 Jan 5 12:00 notes", now).unwrap();
        assert_eq!(e.name, "Jan 5 12:00 notes");
        // ftp-srv style (UTC, padded).
        let e = parse_list("-rw-r--r-- 1 1 1            5 Dec 15 12:00 a.txt", now).unwrap();
        assert_eq!((e.name.as_str(), e.mtime), ("a.txt", T * 1_000_000_000));
        assert!(parse_list("lrwxrwxrwx 1 u g 4 Dec 15 12:00 link -> a.txt", now).is_none());
        assert!(parse_list("total 12", now).is_none());
        assert_eq!(parse_list("drwxr-xr-x 2 u g 4096 Dec 15 12:00 .", now).unwrap().name, ".");
        // DOS / IIS.
        let e = parse_list("12-15-25  11:30AM       <DIR>          Old Stuff", now).unwrap();
        assert_eq!((e.name.as_str(), e.dir), ("Old Stuff", true));
        assert_eq!(e.mtime, (T - 1800) * 1_000_000_000);
        let e = parse_list("12-15-2025  12:00PM             1234 report final.pdf", now).unwrap();
        assert_eq!((e.name.as_str(), e.size, e.mtime), ("report final.pdf", 1234, T * 1_000_000_000));
        let e = parse_list("12-15-25  12:00AM 9 midnight", now).unwrap();
        assert_eq!(e.mtime, (T - 12 * 3600) * 1_000_000_000);
    }

    #[test]
    fn paths() {
        assert_eq!(abs_path("", ""), "/");
        assert_eq!(abs_path("", "a/b"), "/a/b");
        assert_eq!(abs_path("/home/kim", ""), "/home/kim");
        assert_eq!(abs_path("/home/kim", "backup/x.txt"), "/home/kim/backup/x.txt");
        assert_eq!(name_of("a/b/c.txt"), "c.txt");
        assert_eq!(name_of("c.txt"), "c.txt");
        let c = Connection { kind: "ftps".into(), name: "NAS".into(), ..Default::default() };
        let s = open(&c, &Secret::default(), "/backup/").unwrap();
        assert_eq!(s.describe(), "NAS (FTPS) /backup");
        assert!(s.check_root().unwrap_err().contains("No server address"));
    }

    fn live(var: &str, kind: &str, implicit: bool) {
        let Some((mut c, sec, base)) = server_from_env(var, kind) else {
            return;
        };
        if implicit {
            c.options.insert("implicit".into(), "1".into());
        }
        // Exact times only where the server can set them (MFMT).
        let probe = open_ftp(&c, &sec, &base).unwrap();
        probe.check_root().unwrap();
        let mfmt = probe.pool.run(&always, |s| Ok(s.mfmt)).unwrap();
        exercise(&|p| open(&c, &sec, p), &base, mfmt);

        let bad = Secret { password: "definitely-wrong".into(), ..Default::default() };
        let e = open(&c, &bad, &base).unwrap().check_root().unwrap_err();
        assert_eq!(e, "The server rejected the user name or password");
        let mut off = c.clone();
        off.port = 1;
        let e = open(&off, &sec, &base).unwrap().check_root().unwrap_err();
        assert!(e.starts_with(&format!("Could not reach {}:1 (", c.host)), "{e}");
        if c.opt("insecure") == "1" {
            // Without "insecure" a self-signed certificate is refused with a clear message.
            let mut strict = c.clone();
            strict.options.remove("insecure");
            let e = open(&strict, &sec, &base).unwrap().check_root().unwrap_err();
            assert!(e.contains("certificate"), "{e}");
        }
    }

    /// `SKINK_TEST_FTP=host:port:user:password:rootdir` runs this against a real server.
    #[test]
    fn ftp_live() {
        live("SKINK_TEST_FTP", "ftp", false);
    }

    /// `SKINK_TEST_FTP2=...`: a second plain FTP server (e.g. one with MLSD/MFMT, or without).
    #[test]
    fn ftp_live_second() {
        live("SKINK_TEST_FTP2", "ftp", false);
    }

    /// `SKINK_TEST_FTPS=host:port:user:password:rootdir[:insecure=1]` (explicit AUTH TLS).
    #[test]
    fn ftps_live() {
        live("SKINK_TEST_FTPS", "ftps", false);
    }

    /// `SKINK_TEST_FTPS_IMPLICIT=host:port:user:password:rootdir[:insecure=1]` (implicit TLS).
    #[test]
    fn ftps_implicit_live() {
        live("SKINK_TEST_FTPS_IMPLICIT", "ftps", true);
    }
}
