//! WebDAV (Nextcloud, ownCloud, Synology, Apache mod_dav, …) over HTTP(S) with Basic auth.
//!
//! `Connection::host` is the full base URL (e.g. `https://cloud.example.com/remote.php/dav/files/kim/`)
//! and the store is rooted at `path` below it. Listings use `PROPFIND Depth: 1`, folder by folder.
//! Uploads go to `.name.skinkpart` and are then `MOVE`d over the final name. Most servers cannot
//! set a file's modification time, so `write` returns what the server reports after the move
//! (Nextcloud/ownCloud honour `X-OC-MTime`, which is sent too).

use std::collections::HashSet;
use std::io::{BufRead, BufReader, Read};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::Duration;

/// Cap on one listing reply: far above any real folder, but a broken or hostile server cannot
/// make Skink Sync read an endless reply into memory.
const MAX_LISTING_BYTES: u64 = 256 * 1024 * 1024;

use base64::Engine as _;
use percent_encoding::{percent_decode_str, utf8_percent_encode, AsciiSet, NON_ALPHANUMERIC};
use quick_xml::events::Event;

use super::{join, parent, part_rel, Connection, Item, Meta, Secret, Store};
use crate::engine::util::{is_internal, CANCELLED};

/// Everything except RFC 3986 "unreserved" characters is percent-encoded in a path segment.
const SEGMENT: &AsciiSet = &NON_ALPHANUMERIC.remove(b'-').remove(b'.').remove(b'_').remove(b'~');

const PROPFIND_BODY: &str = r#"<?xml version="1.0" encoding="utf-8"?><d:propfind xmlns:d="DAV:"><d:prop><d:resourcetype/><d:getcontentlength/><d:getlastmodified/></d:prop></d:propfind>"#;

pub fn open(c: &Connection, s: &Secret, path: &str) -> Result<Box<dyn Store>, String> {
    Ok(Box::new(WebDav::new(c, s, path)?))
}

/// Shared HTTP agent settings for remote stores: no automatic redirects (ureq would silently turn
/// a redirected PROPFIND/DELETE into a GET), connect 20 s, read/write 60 s.
fn agent() -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(20))
        .timeout_read(Duration::from_secs(60))
        .timeout_write(Duration::from_secs(60))
        .redirects(0)
        .user_agent(concat!("SkinkSync/", env!("CARGO_PKG_VERSION")))
        .build()
}

/// Sends exactly `left` bytes from `inner` and fails if it ends early (otherwise the server would
/// wait for the missing bytes until it times out).
struct Exact<'a> {
    inner: &'a mut dyn Read,
    left: u64,
}

impl Read for Exact<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.left == 0 || buf.is_empty() {
            return Ok(0);
        }
        let len = (buf.len() as u64).min(self.left) as usize;
        let n = self.inner.read(&mut buf[..len])?;
        if n == 0 {
            return Err(std::io::Error::other("the source file ended early"));
        }
        self.left -= n as u64;
        Ok(n)
    }
}

/// One entry of a PROPFIND reply.
#[derive(Clone, Debug, Default, PartialEq)]
struct DavEntry {
    /// Decoded path from `href`, without a trailing slash.
    path: String,
    dir: bool,
    size: u64,
    mtime: i64,
}

/// Percent-decoded path part of an `href`, which may be a full URL or an absolute path.
fn href_path(href: &str) -> String {
    let h = href.trim();
    let p = match h.find("://") {
        Some(i) => {
            let rest = &h[i + 3..];
            rest.find('/').map(|j| &rest[j..]).unwrap_or("/")
        }
        None => h,
    };
    // No query/fragment splitting: some servers (e.g. those using JavaScript's encodeURI) leave
    // `#` and `?` unescaped in hrefs, and a resource href never carries a query or fragment.
    percent_decode_str(p).decode_utf8_lossy().trim_end_matches('/').to_string()
}

/// `getlastmodified` is RFC 1123 (`Mon, 12 Jan 2026 10:00:00 GMT`); accept ISO 8601 too.
fn parse_http_date(s: &str) -> Option<i64> {
    let s = s.trim();
    let secs = chrono::DateTime::parse_from_rfc2822(s)
        .or_else(|_| chrono::DateTime::parse_from_rfc3339(s))
        .ok()?
        .timestamp();
    Some(secs * 1_000_000_000)
}

/// Parse a `207 Multi-Status` body.
fn parse_multistatus(r: impl BufRead) -> Result<Vec<DavEntry>, String> {
    #[derive(PartialEq)]
    enum Field {
        None,
        Href,
        Len,
        Mod,
    }
    let mut reader = quick_xml::Reader::from_reader(r);
    let mut buf = Vec::new();
    let mut out = Vec::new();
    let mut cur: Option<(String, DavEntry)> = None;
    let mut field = Field::None;
    let mut text = String::new();
    let mut in_type = false;
    loop {
        let ev = reader.read_event_into(&mut buf).map_err(|e| format!("unreadable reply from the server ({e})"))?;
        match ev {
            Event::Start(ref e) | Event::Empty(ref e) => {
                let empty = matches!(ev, Event::Empty(_));
                match e.local_name().into_inner() {
                    "response" if !empty => cur = Some((String::new(), DavEntry::default())),
                    "href" if !empty => field = Field::Href,
                    "getcontentlength" if !empty => field = Field::Len,
                    "getlastmodified" if !empty => field = Field::Mod,
                    "resourcetype" if !empty => in_type = true,
                    "collection" if in_type => {
                        if let Some((_, d)) = cur.as_mut() {
                            d.dir = true;
                        }
                    }
                    _ => {}
                }
                text.clear();
            }
            Event::Text(_) | Event::CData(_) | Event::GeneralRef(_) => {
                if field != Field::None {
                    super::s3::xml_text(&ev, &mut text)?;
                }
            }
            Event::End(ref e) => {
                match e.local_name().into_inner() {
                    "response" => {
                        if let Some((href, mut d)) = cur.take() {
                            d.path = href_path(&href);
                            out.push(d);
                        }
                    }
                    "resourcetype" => in_type = false,
                    _ => {}
                }
                if let Some((href, d)) = cur.as_mut() {
                    match field {
                        // Only the first href of a response is the resource itself.
                        Field::Href if href.is_empty() => *href = text.trim().to_string(),
                        Field::Len => d.size = text.trim().parse().unwrap_or(0),
                        Field::Mod => d.mtime = parse_http_date(&text).unwrap_or(0),
                        _ => {}
                    }
                }
                field = Field::None;
                text.clear();
            }
            Event::Eof => break,
            _ => {}
        }
        buf.clear();
    }
    Ok(out)
}

/// User-facing text for an HTTP error status.
fn status_msg(code: u16, what: &str) -> String {
    match code {
        401 => "Sign-in failed: check the user name and password".into(),
        403 => format!("Permission denied for {what}"),
        404 | 410 => format!("{what} was not found on the server"),
        405 => format!("The server does not allow this for {what} (405)"),
        409 => format!("The parent folder of {what} is missing (409)"),
        412 => format!("{what} already exists"),
        413 => format!("The server refused {what}: file too large (413)"),
        423 => format!("{what} is locked by another program"),
        507 => "The server is out of space (507 Insufficient Storage)".into(),
        300..=399 => format!("The server redirected the request for {what} ({code}); check the address of the connection"),
        500..=599 => format!("The server had a problem with {what} ({code})"),
        _ => format!("The server refused {what} ({code})"),
    }
}

/// Status code (2xx/3xx) or a ready-to-show error.
enum Resp {
    Ok(ureq::Response),
    Status(u16),
}

pub struct WebDav {
    name: String,
    agent: ureq::Agent,
    /// `https://host[:port]`
    origin: String,
    /// Decoded path segments from the server root to the store root.
    root: Vec<String>,
    auth: String,
    /// The store's folder below the base URL, for `describe`.
    path: String,
    /// Folders known to exist (relative paths), to avoid repeated MKCOLs.
    made: Mutex<HashSet<String>>,
}

impl WebDav {
    fn new(c: &Connection, s: &Secret, path: &str) -> Result<Self, String> {
        let base = c.host.trim();
        let (scheme, rest) = base
            .split_once("://")
            .filter(|(s, _)| s.eq_ignore_ascii_case("http") || s.eq_ignore_ascii_case("https"))
            .ok_or("The server address must start with https:// (or http://)")?;
        let (authority, base_path) = match rest.find('/') {
            Some(i) => (&rest[..i], &rest[i..]),
            None => (rest, "/"),
        };
        // Never keep credentials embedded in the address (they would end up in messages).
        let authority = authority.rsplit('@').next().unwrap_or("");
        let base_path = base_path.split(['?', '#']).next().unwrap_or("");
        if authority.is_empty() {
            return Err("The server address has no host name".into());
        }
        let mut c_port = String::new();
        if c.port != 0 && !authority.contains(':') && !authority.ends_with(']') {
            c_port = format!(":{}", c.port);
        }
        let root: Vec<String> = base_path
            .split('/')
            .map(|seg| percent_decode_str(seg).decode_utf8_lossy().into_owned())
            .chain(path.split('/').map(str::to_string))
            .filter(|s| !s.is_empty())
            .collect();
        let auth = format!(
            "Basic {}",
            base64::engine::general_purpose::STANDARD.encode(format!("{}:{}", c.username, s.password))
        );
        Ok(Self {
            name: c.name.clone(),
            agent: agent(),
            origin: format!("{}://{authority}{c_port}", scheme.to_ascii_lowercase()),
            root,
            auth,
            path: path.trim_matches('/').to_string(),
            made: Mutex::new(HashSet::new()),
        })
    }

    /// Decoded absolute path of `rel` on the server, without a trailing slash.
    fn abs_path(&self, rel: &str) -> String {
        let mut p = String::new();
        for seg in self.root.iter().map(String::as_str).chain(rel.split('/').filter(|s| !s.is_empty())) {
            p.push('/');
            p.push_str(seg);
        }
        p
    }

    /// Encoded URL of `rel`; folders get a trailing slash.
    fn url(&self, rel: &str, dir: bool) -> String {
        let mut u = self.origin.clone();
        for seg in self.root.iter().map(String::as_str).chain(rel.split('/').filter(|s| !s.is_empty())) {
            u.push('/');
            u.extend(utf8_percent_encode(seg, SEGMENT));
        }
        if dir || u.len() == self.origin.len() {
            u.push('/');
        }
        u
    }

    fn shown(&self, rel: &str) -> String {
        format!("\"/{}\"", rel.trim_matches('/'))
    }

    fn req(&self, method: &str, url: &str) -> ureq::Request {
        self.agent.request(method, url).set("Authorization", &self.auth)
    }

    /// Run a request; HTTP error statuses come back as `Resp::Status`, network failures as `Err`.
    fn run(&self, r: Result<ureq::Response, ureq::Error>) -> Result<Resp, String> {
        match r {
            Ok(resp) if resp.status() >= 300 => Ok(Resp::Status(resp.status())),
            Ok(resp) => Ok(Resp::Ok(resp)),
            Err(ureq::Error::Status(code, _)) => Ok(Resp::Status(code)),
            Err(e) => Err(format!("Couldn't reach {}: {e}", self.origin)),
        }
    }

    fn propfind(&self, rel: &str, dir: bool, depth: &str) -> Result<Result<Vec<DavEntry>, u16>, String> {
        let r = self
            .req("PROPFIND", &self.url(rel, dir))
            .set("Depth", depth)
            .set("Content-Type", "application/xml; charset=utf-8")
            .send_string(PROPFIND_BODY);
        match self.run(r)? {
            Resp::Ok(resp) => parse_multistatus(BufReader::new(resp.into_reader().take(MAX_LISTING_BYTES))).map(Ok),
            Resp::Status(code) => Ok(Err(code)),
        }
    }

    /// The single entry describing `rel` itself (Depth 0).
    fn prop(&self, rel: &str, dir: bool) -> Result<Option<DavEntry>, String> {
        match self.propfind(rel, dir, "0")? {
            Ok(v) => Ok(v.into_iter().next()),
            Err(404 | 410) => Ok(None),
            Err(code) => Err(status_msg(code, &self.shown(rel))),
        }
    }

    /// Children of folder `rel` as (name, entry). `Err(Ok(code))` = HTTP status, `Err(Err(msg))` = other.
    fn children(&self, rel: &str) -> Result<Vec<(String, DavEntry)>, Result<u16, String>> {
        let list = match self.propfind(rel, true, "1") {
            Ok(Ok(v)) => v,
            Ok(Err(code)) => return Err(Ok(code)),
            Err(e) => return Err(Err(e)),
        };
        let me = self.abs_path(rel);
        let my_name = me.rsplit('/').next().unwrap_or("");
        let mut out = Vec::new();
        for (i, d) in list.into_iter().enumerate() {
            if d.path == me || (i == 0 && d.dir && d.path.rsplit('/').next() == Some(my_name)) || (d.path.is_empty() && me.is_empty()) {
                continue;
            }
            let name = d.path.rsplit('/').next().unwrap_or("").to_string();
            if name.is_empty() {
                continue;
            }
            out.push((name, d));
        }
        Ok(out)
    }

    fn mkcol_all(&self, rel: &str) -> Result<(), String> {
        let mut cur = String::new();
        for seg in rel.split('/').filter(|s| !s.is_empty()) {
            cur = join(&cur, seg);
            if self.made.lock().unwrap().contains(&cur) {
                continue;
            }
            match self.run(self.req("MKCOL", &self.url(&cur, true)).call())? {
                // 405: already exists.
                Resp::Ok(_) | Resp::Status(405) => {}
                Resp::Status(code) => return Err(status_msg(code, &format!("creating folder {}", self.shown(&cur)))),
            }
            self.made.lock().unwrap().insert(cur.clone());
        }
        Ok(())
    }

    fn forget_dirs(&self) {
        self.made.lock().unwrap().clear();
    }

    fn mv(&self, from: &str, to: &str, overwrite: bool) -> Result<(), String> {
        let r = self
            .req("MOVE", &self.url(from, false))
            .set("Destination", &self.url(to, false))
            .set("Overwrite", if overwrite { "T" } else { "F" })
            .call();
        match self.run(r)? {
            Resp::Ok(_) => Ok(()),
            Resp::Status(code) => {
                if code == 409 {
                    self.forget_dirs();
                }
                Err(status_msg(code, &format!("moving {} to {}", self.shown(from), self.shown(to))))
            }
        }
    }

    fn delete_url(&self, url: &str, rel: &str) -> Result<(), String> {
        match self.run(self.req("DELETE", url).call())? {
            Resp::Ok(_) | Resp::Status(404 | 410) => Ok(()),
            Resp::Status(code) => Err(status_msg(code, &format!("deleting {}", self.shown(rel)))),
        }
    }
}

impl Store for WebDav {
    fn describe(&self) -> String {
        format!("{} (WebDAV) /{}", self.name, self.path)
    }

    fn check_root(&self) -> Result<(), String> {
        match self.propfind("", true, "0")? {
            Ok(v) => match v.first() {
                Some(d) if d.dir => Ok(()),
                Some(_) => Err(format!("{} on {} is a file, not a folder", self.shown(&self.abs_path("")), self.name)),
                None => Err("The server sent an empty reply. Check the server address.".into()),
            },
            Err(404 | 410) => Err(format!("The folder {} doesn't exist on {}", self.shown(&self.abs_path("")), self.name)),
            Err(405 | 501) => Err("The address doesn't answer WebDAV requests. Check the server address.".into()),
            Err(code) => Err(status_msg(code, &format!("the folder {}", self.shown(&self.abs_path(""))))),
        }
    }

    fn walk(&self, prefix: &str, cancel: &AtomicBool, skip_dir: &dyn Fn(&str, &str) -> bool, out: &mut dyn FnMut(Item)) -> Result<(), String> {
        let prefix = prefix.trim_matches('/');
        let mut stack = vec![prefix.to_string()];
        while let Some(dir) = stack.pop() {
            if cancel.load(Ordering::Relaxed) {
                return Err(CANCELLED.into());
            }
            let kids = match self.children(&dir) {
                Ok(k) => k,
                // A missing start folder simply has no files (like a local store).
                Err(Ok(404 | 410)) if dir == prefix => return Ok(()),
                Err(Ok(code)) if dir == prefix => return Err(status_msg(code, &self.shown(&dir))),
                Err(Err(e)) if dir == prefix => return Err(e),
                Err(_) => {
                    out(Item::Unreadable(dir));
                    continue;
                }
            };
            let mut subdirs = vec![];
            for (name, d) in kids {
                if is_internal(&name) {
                    continue;
                }
                let rel = join(&dir, &name);
                if d.dir {
                    if !skip_dir(&rel, &name) {
                        subdirs.push(rel);
                    }
                } else {
                    out(Item::File { rel, size: d.size, mtime: d.mtime });
                }
            }
            // Depth first, in listing order.
            stack.extend(subdirs.into_iter().rev());
        }
        Ok(())
    }

    fn stat(&self, rel: &str) -> Result<Option<Meta>, String> {
        if rel.trim_matches('/').is_empty() {
            return Ok(None);
        }
        Ok(self.prop(rel, false)?.filter(|d| !d.dir).map(|d| Meta { size: d.size, mtime: d.mtime }))
    }

    fn open_read(&self, rel: &str) -> Result<Box<dyn Read + Send + '_>, String> {
        match self.run(self.req("GET", &self.url(rel, false)).call())? {
            Resp::Ok(resp) => Ok(Box::new(resp.into_reader())),
            Resp::Status(code) => Err(status_msg(code, &format!("reading {}", self.shown(rel)))),
        }
    }

    fn write(&self, rel: &str, src: &mut dyn Read, size: u64, mtime: i64) -> Result<Meta, String> {
        self.mkcol_all(parent(rel))?;
        let part = part_rel(rel);
        let part_url = self.url(&part, false);
        let r = self
            .req("PUT", &part_url)
            .set("Content-Length", &size.to_string())
            .set("Content-Type", "application/octet-stream")
            .set("X-OC-MTime", &mtime.div_euclid(1_000_000_000).to_string())
            .send(Exact { inner: src, left: size });
        let put = match r {
            Ok(resp) if resp.status() < 300 => Ok(()),
            Ok(resp) => Err(status_msg(resp.status(), &format!("uploading {}", self.shown(rel)))),
            Err(ureq::Error::Status(code, _)) => Err(status_msg(code, &format!("uploading {}", self.shown(rel)))),
            Err(ureq::Error::Transport(t)) => Err(format!("Upload of {} failed: {t}", self.shown(rel))),
        };
        if let Err(e) = put {
            if e.contains("(409)") {
                self.forget_dirs();
            }
            let _ = self.delete_url(&part_url, &part);
            return Err(e);
        }
        if let Err(e) = self.mv(&part, rel, true) {
            let _ = self.delete_url(&part_url, &part);
            return Err(e);
        }
        let m = self.stat(rel)?.ok_or_else(|| format!("{} disappeared from the server after upload", self.shown(rel)))?;
        if m.size != size {
            return Err(format!("The server stored {} bytes of {} instead of {size}", m.size, self.shown(rel)));
        }
        Ok(m)
    }

    fn delete(&self, rel: &str) -> Result<(), String> {
        if rel.trim_matches('/').is_empty() {
            return Err("Refusing to delete the root folder".into());
        }
        // Only ever delete a file here: DELETE on a folder would remove everything inside it.
        match self.prop(rel, false)? {
            Some(d) if !d.dir => self.delete_url(&self.url(rel, false), rel),
            _ => Ok(()),
        }
    }

    fn rename(&self, from: &str, to: &str) -> Result<(), String> {
        self.mkcol_all(parent(to))?;
        self.mv(from, to, false)
    }

    fn dir_exists(&self, rel: &str) -> bool {
        matches!(self.prop(rel, true), Ok(Some(d)) if d.dir)
    }

    fn remove_empty_dir(&self, rel: &str) -> Result<bool, String> {
        if rel.trim_matches('/').is_empty() {
            return Ok(false);
        }
        let kids = match self.children(rel) {
            Ok(k) => k,
            Err(Ok(404 | 410)) => return Ok(false),
            Err(Ok(code)) => return Err(status_msg(code, &self.shown(rel))),
            Err(Err(e)) => return Err(e),
        };
        // DELETE on a collection is recursive: only send it when the listing was empty.
        if !kids.is_empty() {
            return Ok(false);
        }
        self.delete_url(&self.url(rel, true), rel)?;
        let mut made = self.made.lock().unwrap();
        let gone = format!("{}/", rel.trim_matches('/'));
        made.retain(|d| d != rel.trim_matches('/') && !d.starts_with(&gone));
        Ok(true)
    }

    fn list_dirs(&self, rel: &str) -> Result<Vec<String>, String> {
        let kids = match self.children(rel) {
            Ok(k) => k,
            Err(Ok(code)) => return Err(status_msg(code, &self.shown(rel))),
            Err(Err(e)) => return Err(e),
        };
        let mut v: Vec<String> = kids.into_iter().filter(|(n, d)| d.dir && !is_internal(n)).map(|(n, _)| n).collect();
        v.sort_by_key(|s| s.to_lowercase());
        Ok(v)
    }

    fn create_dir(&self, rel: &str) -> Result<(), String> {
        self.mkcol_all(rel)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    const REPLY: &str = r#"<?xml version="1.0"?>
<d:multistatus xmlns:d="DAV:" xmlns:s="http://sabredav.org/ns" xmlns:oc="http://owncloud.org/ns">
 <d:response>
  <d:href>/remote.php/dav/files/kim/Backups/</d:href>
  <d:propstat><d:prop>
    <d:resourcetype><d:collection/></d:resourcetype>
    <d:getlastmodified>Tue, 02 Dec 2025 09:30:00 GMT</d:getlastmodified>
  </d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat>
  <d:propstat><d:prop><d:getcontentlength/></d:prop><d:status>HTTP/1.1 404 Not Found</d:status></d:propstat>
 </d:response>
 <d:response>
  <d:href>/remote.php/dav/files/kim/Backups/Na%C3%AFve%20file%20%231%20100%25.txt</d:href>
  <d:propstat><d:prop>
    <d:resourcetype/>
    <d:getcontentlength>1234</d:getcontentlength>
    <d:getlastmodified>Wed, 03 Dec 2025 10:00:05 GMT</d:getlastmodified>
  </d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat>
 </d:response>
 <D:response xmlns:D="DAV:">
  <D:href>https://cloud.example.com/remote.php/dav/files/kim/Backups/Sub%20Folder/</D:href>
  <D:propstat><D:prop>
    <D:resourcetype><D:collection></D:collection></D:resourcetype>
    <D:getlastmodified>Wed, 03 Dec 2025 10:00:05 GMT</D:getlastmodified>
  </D:prop><D:status>HTTP/1.1 200 OK</D:status></D:propstat>
 </D:response>
 <response xmlns="DAV:">
  <href>/remote.php/dav/files/kim/Backups/a&amp;b.txt</href>
  <propstat><prop><resourcetype/><getcontentlength>0</getcontentlength>
  <getlastmodified>Thu, 01 Jan 1970 00:00:01 GMT</getlastmodified></prop>
  <status>HTTP/1.1 200 OK</status></propstat>
 </response>
</d:multistatus>"#;

    #[test]
    fn webdav_parses_propfind() {
        let v = parse_multistatus(REPLY.as_bytes()).unwrap();
        assert_eq!(v.len(), 4);
        assert_eq!(v[0], DavEntry { path: "/remote.php/dav/files/kim/Backups".into(), dir: true, size: 0, mtime: 1_764_667_800 * 1_000_000_000 });
        assert_eq!(v[1].path, "/remote.php/dav/files/kim/Backups/Naïve file #1 100%.txt");
        assert!(!v[1].dir);
        assert_eq!(v[1].size, 1234);
        assert_eq!(v[1].mtime, 1_764_756_005 * 1_000_000_000);
        assert_eq!(v[2].path, "/remote.php/dav/files/kim/Backups/Sub Folder");
        assert!(v[2].dir);
        assert_eq!(v[3].path, "/remote.php/dav/files/kim/Backups/a&b.txt");
        assert_eq!(v[3].mtime, 1_000_000_000);
    }

    fn conn(host: &str) -> Connection {
        Connection { id: "x".into(), name: "Cloud".into(), kind: "webdav".into(), host: host.into(), username: "kim".into(), ..Default::default() }
    }

    #[test]
    fn webdav_urls() {
        let s = WebDav::new(&conn("https://user:pw@cloud.example.com/remote.php/dav/files/kim%40mail/"), &Secret::default(), "My Docs").unwrap();
        assert_eq!(s.origin, "https://cloud.example.com");
        assert_eq!(s.url("", true), "https://cloud.example.com/remote.php/dav/files/kim%40mail/My%20Docs/");
        assert_eq!(s.url("Naïve #1/100%.txt", false), "https://cloud.example.com/remote.php/dav/files/kim%40mail/My%20Docs/Na%C3%AFve%20%231/100%25.txt");
        assert_eq!(s.abs_path("a b"), "/remote.php/dav/files/kim@mail/My Docs/a b");
        assert_eq!(s.describe(), "Cloud (WebDAV) /My Docs");
        let s = WebDav::new(&conn("http://nas:5005"), &Secret::default(), "").unwrap();
        assert_eq!(s.url("", true), "http://nas:5005/");
        assert_eq!(s.url("x", false), "http://nas:5005/x");
        assert!(WebDav::new(&conn("nas.local/dav"), &Secret::default(), "").is_err());
        assert_eq!(href_path("https://h:8080/a%20b/c/"), "/a b/c");
        assert_eq!(href_path("http://h/p/Na%C3%AFve%20#1%20100%25%20(%C3%BC).txt"), "/p/Naïve #1 100% (ü).txt");
        assert_eq!(href_path("/"), "");
    }

    /// `SKINK_TEST_WEBDAV="url|user|pass"` runs the store against a real server.
    #[test]
    fn webdav_live() {
        let Ok(cfg) = std::env::var("SKINK_TEST_WEBDAV") else { return };
        let mut p = cfg.splitn(3, '|');
        let (url, user, pass) = (p.next().unwrap(), p.next().unwrap_or(""), p.next().unwrap_or(""));
        let mut c = conn(url);
        c.username = user.into();
        let s = Secret { password: pass.into(), ..Default::default() };
        let dir = format!("skink test {}", crate::engine::util::now_ms());
        let top = open(&c, &s, "").unwrap();
        top.check_root().unwrap();
        // A missing root and a wrong password are reported plainly, without the password.
        let missing = open(&c, &s, &format!("{dir}/nope")).unwrap().check_root().unwrap_err();
        assert!(missing.contains("doesn't exist"), "{missing}");
        let bad = Secret { password: "wrong-password".into(), ..Default::default() };
        let denied = open(&c, &bad, "").unwrap().check_root().unwrap_err();
        assert!(denied.contains("Sign-in failed") && !denied.contains("wrong-password"), "{denied}");

        top.create_dir(&format!("{dir}/a")).unwrap();
        top.create_dir(&format!("{dir}/b")).unwrap();
        let a = open(&c, &s, &format!("{dir}/a")).unwrap();
        assert_eq!(a.describe(), format!("Cloud (WebDAV) /{dir}/a"));
        live_tests::exercise(&*a, 3 * 1024 * 1024, true);
        live_tests::engine_round_trip(&*open(&c, &s, &format!("{dir}/b")).unwrap());
        let root = WebDav::new(&c, &s, "").unwrap();
        root.delete_url(&root.url(&dir, true), &dir).unwrap();
    }
}

/// Checks shared by the WebDAV and S3 tests against real servers.
#[cfg(test)]
pub(crate) mod live_tests {
    use std::io::Read;
    use std::sync::atomic::AtomicBool;

    use crate::engine::store::{Item, Meta, Store};

    /// Deterministic pseudo-random bytes, so large files need no memory.
    pub struct Gen {
        pub left: u64,
        pub x: u64,
    }

    impl Read for Gen {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            let n = (buf.len() as u64).min(self.left) as usize;
            for b in &mut buf[..n] {
                self.x ^= self.x << 13;
                self.x ^= self.x >> 7;
                self.x ^= self.x << 17;
                *b = self.x as u8;
            }
            self.left -= n as u64;
            Ok(n)
        }
    }

    fn put(s: &dyn Store, rel: &str, data: &str) -> Meta {
        let m = s.write(rel, &mut data.as_bytes(), data.len() as u64, 1_700_000_000_123_456_789).unwrap();
        assert_eq!(m.size, data.len() as u64);
        assert_eq!(s.stat(rel).unwrap(), Some(m), "stat after write of {rel}");
        m
    }

    fn get(s: &dyn Store, rel: &str) -> String {
        let mut v = String::new();
        s.open_read(rel).unwrap().read_to_string(&mut v).unwrap();
        v
    }

    fn walk(s: &dyn Store, prefix: &str, skip: &dyn Fn(&str, &str) -> bool) -> Vec<Item> {
        let mut v = vec![];
        s.walk(prefix, &AtomicBool::new(false), skip, &mut |i| v.push(i)).unwrap();
        v.sort_by_key(|i| format!("{i:?}"));
        v
    }

    fn file(rel: &str, m: Meta) -> Item {
        Item::File { rel: rel.into(), size: m.size, mtime: m.mtime }
    }

    /// Store operations on an empty store. `big` = size of one large upload; `real_dirs` = the
    /// store has real folders (WebDAV) rather than key prefixes (S3).
    pub fn exercise(s: &dyn Store, big: u64, real_dirs: bool) {
        s.check_root().unwrap();
        assert!(walk(s, "", &|_, _| false).is_empty());
        let odd = "dir with space/Naïve #1 100% (ü).txt";
        let ma = put(s, "a.txt", "hello");
        let mb = put(s, "sub/deep/b.txt", "deep file");
        let mo = put(s, odd, "odd name");
        put(s, ".skink-versions/sub/old [x].txt", "kept");
        put(s, "sub/.skinkstate", "internal");
        put(s, "sub/deep/.c.txt.skinkpart", "internal");
        put(s, "a.txt", "hello again"); // replace
        let ma2 = s.stat("a.txt").unwrap().unwrap();
        assert_eq!(ma2.size, 11);
        let _ = ma;

        // Walk: internal names skipped, explicit prefix descends, skip_dir prunes, metadata stable.
        let all = walk(s, "", &|_, _| false);
        let mut want = vec![file("a.txt", ma2), file("sub/deep/b.txt", mb), file(odd, mo)];
        want.sort_by_key(|i| format!("{i:?}"));
        assert_eq!(all, want);
        let v = walk(s, ".skink-versions", &|_, _| false);
        assert_eq!(v.len(), 1);
        assert!(matches!(&v[0], Item::File { rel, .. } if rel == ".skink-versions/sub/old [x].txt"));
        let pruned = walk(s, "", &|rel, name| rel == "sub/deep" && name == "deep");
        assert!(pruned.iter().all(|i| !matches!(i, Item::File { rel, .. } if rel.starts_with("sub/"))));
        assert_eq!(pruned.len(), 2);
        assert_eq!(walk(s, "sub", &|_, _| false), vec![file("sub/deep/b.txt", mb)]);
        assert!(walk(s, "missing", &|_, _| false).is_empty());
        let stop = AtomicBool::new(true);
        assert_eq!(s.walk("", &stop, &|_, _| false, &mut |_| {}).unwrap_err(), crate::engine::util::CANCELLED);

        // Read back.
        assert_eq!(get(s, "a.txt"), "hello again");
        assert_eq!(get(s, odd), "odd name");
        assert!(s.stat("nope.txt").unwrap().is_none());
        assert!(s.stat("sub").unwrap().is_none());

        // Large file, streamed both ways.
        let m = s.write("big.bin", &mut Gen { left: big, x: 0x9e3779b97f4a7c15 }, big, 1_700_000_000_000_000_000).unwrap();
        assert_eq!(m.size, big);
        assert_eq!(s.stat("big.bin").unwrap(), Some(m));
        let mut h = blake3::Hasher::new();
        std::io::copy(&mut Gen { left: big, x: 0x9e3779b97f4a7c15 }, &mut h).unwrap();
        let got = crate::engine::store::hash(s, "big.bin", &AtomicBool::new(false), None).unwrap();
        assert_eq!(got, h.finalize().to_hex().to_string());
        // A source shorter than announced fails instead of hanging. With real folders the partial
        // upload went to a .skinkpart and is gone; a single S3 PUT is never committed by real S3,
        // but some emulators (s3rver) keep the truncated body, so that is not asserted here.
        assert!(s.write("short.bin", &mut &b"abc"[..], 10, 0).is_err());
        if real_dirs {
            assert!(s.stat("short.bin").unwrap().is_none());
            assert!(walk(s, "", &|_, _| false).iter().all(|i| !matches!(i, Item::File { rel, .. } if rel.contains("short"))));
        } else {
            let _ = s.delete("short.bin");
        }
        s.delete("big.bin").unwrap();

        // Rename (into a new folder) and delete.
        s.rename("a.txt", "moved/a2.txt").unwrap();
        assert!(s.stat("a.txt").unwrap().is_none());
        assert_eq!(get(s, "moved/a2.txt"), "hello again");
        s.delete("moved/a2.txt").unwrap();
        s.delete("moved/a2.txt").unwrap();
        assert!(s.stat("moved/a2.txt").unwrap().is_none());

        // Folders.
        assert!(s.dir_exists("sub/deep"));
        assert!(s.dir_exists("sub"));
        assert!(!s.dir_exists("nope"));
        let dirs = s.list_dirs("").unwrap();
        assert!(dirs.contains(&"sub".to_string()) && dirs.contains(&"dir with space".to_string()), "{dirs:?}");
        assert!(!dirs.iter().any(|d| d.starts_with(".skink")));
        assert_eq!(s.list_dirs("sub").unwrap(), vec!["deep".to_string()]);
        s.create_dir("new/inner").unwrap();
        assert!(s.dir_exists("new/inner"));
        assert!(s.list_dirs("new").unwrap().contains(&"inner".to_string()));
        if real_dirs {
            assert!(!s.remove_empty_dir("sub").unwrap(), "non-empty folder must stay");
            assert!(s.dir_exists("sub/deep"));
            assert!(s.remove_empty_dir("new/inner").unwrap());
            assert!(!s.dir_exists("new/inner"));
        } else {
            assert!(!s.remove_empty_dir("new/inner").unwrap());
        }
        assert_eq!(get(s, "sub/deep/b.txt"), "deep file");
    }

    /// Two-way sync between a temporary local folder and `remote` (an empty store), then a second
    /// run that must copy nothing: proves the store's mtimes are stable.
    pub fn engine_round_trip(remote: &dyn Store) {
        use crate::engine::config::{Job, SyncMode};
        use crate::engine::store::local::Local;
        use crate::engine::sync::{run, Ctx, RunReport};
        use crate::engine::throttle::Throttle;
        use std::fs;

        let d = tempfile::tempdir().unwrap();
        let l = d.path().join("L");
        fs::create_dir_all(l.join("sub")).unwrap();
        fs::write(l.join("a.txt"), "A").unwrap();
        fs::write(l.join("sub").join("b #1.txt"), "B").unwrap();
        fs::write(l.join("Ünïcode name.txt"), "U").unwrap();
        remote.write("from remote/r.txt", &mut &b"R"[..], 1, 1_700_000_000_000_000_000).unwrap();
        let job = Job { id: "live".into(), left: l.display().to_string(), right: "remote://live/test".into(), mode: SyncMode::TwoWay, ..Default::default() };
        let state = d.path().join("state.json");
        let local = Local::new(&l);
        let (vl, vr) = (Local::new(d.path().join("vl")), Local::new(d.path().join("vr")));
        let go = || -> RunReport {
            let th = Throttle::new(0);
            let c = AtomicBool::new(false);
            let ctx = Ctx { throttle: &th, cancel: &c, parallel: 4, progress: &|_| {}, wrote: &|_| {} };
            let r = run(&job, &local, remote, &state, &ctx, &vl, &vr).unwrap();
            assert!(r.errors.is_empty(), "{:?}", r.errors);
            r
        };
        let r = go();
        assert_eq!(r.copied, 4);
        assert_eq!(fs::read_to_string(l.join("from remote").join("r.txt")).unwrap(), "R");
        assert_eq!(get(remote, "sub/b #1.txt"), "B");
        assert_eq!(go().copied, 0, "second run must copy nothing");

        // Edit on each side.
        std::thread::sleep(std::time::Duration::from_millis(1100));
        fs::write(l.join("a.txt"), "A2").unwrap();
        remote.write("sub/b #1.txt", &mut &b"B2"[..], 2, 1_800_000_000_000_000_000).unwrap();
        let r = go();
        assert_eq!(r.copied, 2);
        assert_eq!(get(remote, "a.txt"), "A2");
        assert_eq!(fs::read_to_string(l.join("sub").join("b #1.txt")).unwrap(), "B2");
        assert_eq!(go().copied, 0);

        // Deletions travel both ways (the deleted copies are kept as versions).
        fs::remove_file(l.join("a.txt")).unwrap();
        remote.delete("from remote/r.txt").unwrap();
        let r = go();
        assert_eq!(r.deleted, 2);
        assert!(remote.stat("a.txt").unwrap().is_none());
        assert!(!l.join("from remote").join("r.txt").exists());
        assert!(!crate::engine::versions::list(&vr, "right").is_empty());
        let r = go();
        assert_eq!((r.copied, r.deleted), (0, 0));
    }
}
