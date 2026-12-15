//! Dropbox (API v2).
//!
//! - Paths are case-insensitive in Dropbox; names are reported with their display case.
//! - The modification time is Dropbox's `client_modified` (whole seconds), which Skink Sync sets
//!   from the source on upload and reports everywhere, so it is stable.
//! - Files up to one chunk go up with `files/upload`; larger ones through an upload session
//!   (start / append / finish), so at most one chunk is held in memory. Dropbox commits a file
//!   only when the upload finishes, so no `.skinkpart` file is needed.
//! - Deleted files stay recoverable from Dropbox's own deleted-files view.

use std::collections::HashMap;
use std::io::Read;
use std::sync::atomic::{AtomicBool, Ordering};

use serde_json::{json, Value};

use super::oauth::{self, check_end, message, read_chunk, Fail, Req, Session};
use super::{join, Connection, Item, Meta, Secret, Store};
use crate::engine::util::{is_internal, CANCELLED};

const API: &str = "https://api.dropboxapi.com/2";
const CONTENT: &str = "https://content.dropboxapi.com/2";
/// Files up to this size use one `files/upload` call (the API allows up to 150 MB, but that
/// would mean holding the whole file in memory); larger files use an upload session in chunks
/// of this size.
const CHUNK: usize = 8 * 1024 * 1024;

pub fn open(c: &Connection, s: &Secret, path: &str) -> Result<Box<dyn Store>, String> {
    let session = Session::new(oauth::provider("dropbox")?, &c.id, &s.refresh_token)?;
    Ok(Box::new(Dropbox::new(session, API, CONTENT, &c.name, path)))
}

/// JSON for the `Dropbox-API-Arg` header: HTTP headers must be ASCII, so everything else is
/// written as `\uXXXX`.
fn header_json(v: &Value) -> String {
    let mut out = String::new();
    for c in v.to_string().chars() {
        if c.is_ascii() && c != '\x7f' {
            out.push(c);
        } else {
            let mut b = [0u16; 2];
            for u in c.encode_utf16(&mut b) {
                out.push_str(&format!("\\u{:04x}", u));
            }
        }
    }
    out
}

fn meta_of(v: &Value) -> Meta {
    Meta {
        size: v["size"].as_u64().unwrap_or(0),
        mtime: v["client_modified"].as_str().and_then(oauth::parse_time).unwrap_or(0),
    }
}

fn not_found(f: &Fail) -> bool {
    f.code() == 409 && f.body().contains("not_found")
}

pub(crate) struct Dropbox {
    s: Session,
    api: String,
    content: String,
    /// Connection name, for `describe`.
    #[allow(dead_code)]
    name: String,
    root: String,
    chunk: usize,
}

impl Dropbox {
    pub(crate) fn new(s: Session, api: &str, content: &str, name: &str, root: &str) -> Self {
        Dropbox {
            s,
            api: api.trim_end_matches('/').into(),
            content: content.trim_end_matches('/').into(),
            name: name.into(),
            root: root.trim_matches('/').into(),
            chunk: CHUNK,
        }
    }

    /// Dropbox path of `rel`: `""` for the top level, else `/a/b`.
    fn path(&self, rel: &str) -> String {
        let p = join(&self.root, rel.trim_matches('/'));
        if p.is_empty() {
            p
        } else {
            format!("/{p}")
        }
    }

    fn msg(&self, f: Fail, rel: &str) -> String {
        let p = self.path(rel);
        message("Dropbox", &f, &format!("\"{}\"", p.trim_start_matches('/')))
    }

    fn rpc(&self, endpoint: &str, body: &Value) -> Result<Value, Fail> {
        self.s.json(&Req::new("POST", format!("{}/{endpoint}", self.api)).json(body))
    }

    fn content_call(&self, endpoint: &str, arg: &Value, data: &[u8]) -> Result<Value, Fail> {
        let r = Req::new("POST", format!("{}/{endpoint}", self.content))
            .h("Dropbox-API-Arg", header_json(arg))
            .h("Content-Type", "application/octet-stream")
            .bytes(data);
        self.s.json(&r)
    }

    fn metadata(&self, rel: &str) -> Result<Option<Value>, Fail> {
        let p = self.path(rel);
        if p.is_empty() {
            return Ok(Some(json!({ ".tag": "folder" })));
        }
        match self.rpc("files/get_metadata", &json!({ "path": p })) {
            Ok(v) => Ok(Some(v)),
            Err(f) if not_found(&f) => Ok(None),
            Err(f) => Err(f),
        }
    }

    /// Every entry below a folder (`recursive`) or its direct children.
    fn list(&self, rel: &str, recursive: bool, cancel: &AtomicBool, each: &mut dyn FnMut(&Value)) -> Result<(), Fail> {
        let mut v = self.rpc("files/list_folder", &json!({ "path": self.path(rel), "recursive": recursive, "include_deleted": false, "limit": 2000 }))?;
        loop {
            for e in v["entries"].as_array().into_iter().flatten() {
                each(e);
            }
            if !v["has_more"].as_bool().unwrap_or(false) {
                return Ok(());
            }
            if cancel.load(Ordering::Relaxed) {
                return Err(Fail::Net(CANCELLED.into()));
            }
            let cursor = v["cursor"].as_str().unwrap_or("").to_string();
            v = self.rpc("files/list_folder/continue", &json!({ "cursor": cursor }))?;
        }
    }

    fn commit(&self, rel: &str, mtime: i64) -> Value {
        json!({
            "path": self.path(rel),
            "mode": "overwrite",
            "autorename": false,
            "client_modified": oauth::fmt_time(mtime, false),
            "mute": true,
            "strict_conflict": false,
        })
    }
}

/// Resolves the store-relative folder of entries in a recursive listing (by lower-case path),
/// honouring internal names and `skip_dir`. `None` = pruned.
struct Dirs<'a> {
    known: HashMap<String, Option<String>>,
    base_lower: String,
    skip_dir: &'a dyn Fn(&str, &str) -> bool,
}

impl Dirs<'_> {
    fn resolve(&mut self, lower: &str, display: &str) -> Option<String> {
        if let Some(r) = self.known.get(lower) {
            return r.clone();
        }
        if lower.len() <= self.base_lower.len() || !lower.starts_with(&self.base_lower) {
            return None;
        }
        let (pl, _) = lower.rsplit_once('/')?;
        let (pd, name) = display.rsplit_once('/')?;
        let r = self.resolve(pl, pd).and_then(|prel| {
            let rel = join(&prel, name);
            (!is_internal(name) && !(self.skip_dir)(&rel, name)).then_some(rel)
        });
        self.known.insert(lower.to_string(), r.clone());
        r
    }
}

impl Store for Dropbox {
    fn describe(&self) -> String {
        format!("{} (Dropbox) /{}", self.name, self.root)
    }

    fn check_root(&self) -> Result<(), String> {
        if self.root.is_empty() {
            // Checks the sign-in.
            return self.s.json(&Req::new("POST", format!("{}/users/get_current_account", self.api))).map(|_| ()).map_err(|f| self.msg(f, ""));
        }
        match self.rpc("files/get_metadata", &json!({ "path": self.path("") })) {
            Ok(v) if v[".tag"] == "folder" => Ok(()),
            Ok(_) => Err(format!("\"{}\" in your Dropbox is a file, not a folder", self.root)),
            Err(f) if not_found(&f) => Err(format!("Folder \"{}\" not found in your Dropbox", self.root)),
            Err(f) => Err(self.msg(f, "")),
        }
    }

    fn walk(&self, prefix: &str, cancel: &AtomicBool, skip_dir: &dyn Fn(&str, &str) -> bool, out: &mut dyn FnMut(Item)) -> Result<(), String> {
        let prefix = prefix.trim_matches('/');
        if cancel.load(Ordering::Relaxed) {
            return Err(CANCELLED.into());
        }
        let base_lower = self.path(prefix).to_lowercase();
        let mut dirs = Dirs { known: HashMap::new(), base_lower: base_lower.clone(), skip_dir };
        dirs.known.insert(base_lower.clone(), Some(prefix.to_string()));
        let res = self.list(prefix, true, cancel, &mut |e| {
            let (Some(lower), Some(display), Some(name)) = (e["path_lower"].as_str(), e["path_display"].as_str(), e["name"].as_str()) else { return };
            if lower == base_lower {
                return;
            }
            let Some((pl, _)) = lower.rsplit_once('/') else { return };
            let pd = display.rsplit_once('/').map(|(p, _)| p).unwrap_or("");
            let Some(prel) = dirs.resolve(pl, pd) else { return };
            match e[".tag"].as_str() {
                Some("folder") => {
                    // Record the folder with its own (correct-case) name.
                    let rel = join(&prel, name);
                    let keep = !is_internal(name) && !skip_dir(&rel, name);
                    dirs.known.insert(lower.to_string(), keep.then_some(rel));
                }
                Some("file") if !is_internal(name) => out(Item::File { rel: join(&prel, name), size: e["size"].as_u64().unwrap_or(0), mtime: meta_of(e).mtime }),
                _ => {}
            }
        });
        match res {
            Ok(()) => Ok(()),
            Err(_) if cancel.load(Ordering::Relaxed) => Err(CANCELLED.into()),
            Err(f) if not_found(&f) => Ok(()),
            Err(f) => Err(self.msg(f, prefix)),
        }
    }

    fn stat(&self, rel: &str) -> Result<Option<Meta>, String> {
        match self.metadata(rel) {
            Ok(Some(v)) if v[".tag"] == "file" => Ok(Some(meta_of(&v))),
            Ok(_) => Ok(None),
            Err(f) => Err(self.msg(f, rel)),
        }
    }

    fn open_read(&self, rel: &str) -> Result<Box<dyn Read + Send + '_>, String> {
        let r = Req::new("POST", format!("{}/files/download", self.content)).h("Dropbox-API-Arg", header_json(&json!({ "path": self.path(rel) })));
        let resp = self.s.send(&r).map_err(|f| self.msg(f, rel))?;
        Ok(resp.into_reader())
    }

    fn write(&self, rel: &str, src: &mut dyn Read, size: u64, mtime: i64) -> Result<Meta, String> {
        let mut buf = Vec::new();
        let first = (size.min(self.chunk as u64)) as usize;
        read_chunk(src, &mut buf, first, 0, size)?;
        let v = if size <= self.chunk as u64 {
            check_end(src, size)?;
            self.content_call("files/upload", &self.commit(rel, mtime), &buf).map_err(|f| self.msg(f, rel))?
        } else {
            let start = self.content_call("files/upload_session/start", &json!({ "close": false }), &buf).map_err(|f| self.msg(f, rel))?;
            let id = start["session_id"].as_str().ok_or("Dropbox didn't start the upload")?.to_string();
            let mut done = first as u64;
            loop {
                let want = (size - done).min(self.chunk as u64) as usize;
                read_chunk(src, &mut buf, want, done, size)?;
                let cursor = json!({ "session_id": id, "offset": done });
                if done + want as u64 == size {
                    check_end(src, size)?;
                    break self.content_call("files/upload_session/finish", &json!({ "cursor": cursor, "commit": self.commit(rel, mtime) }), &buf).map_err(|f| self.msg(f, rel))?;
                }
                self.content_call("files/upload_session/append_v2", &json!({ "cursor": cursor, "close": false }), &buf).map_err(|f| self.msg(f, rel))?;
                done += want as u64;
            }
        };
        let m = meta_of(&v);
        if m.size != size {
            return Err(format!("Dropbox stored {} bytes of \"{rel}\" instead of {size}", m.size));
        }
        Ok(m)
    }

    fn delete(&self, rel: &str) -> Result<(), String> {
        match self.rpc("files/delete_v2", &json!({ "path": self.path(rel) })) {
            Ok(_) => Ok(()),
            Err(f) if not_found(&f) => Ok(()),
            Err(f) => Err(self.msg(f, rel)),
        }
    }

    fn rename(&self, from: &str, to: &str) -> Result<(), String> {
        let body = json!({ "from_path": self.path(from), "to_path": self.path(to), "autorename": false, "allow_ownership_transfer": false });
        self.rpc("files/move_v2", &body).map(|_| ()).map_err(|f| self.msg(f, from))
    }

    fn dir_exists(&self, rel: &str) -> bool {
        matches!(self.metadata(rel), Ok(Some(v)) if v[".tag"] == "folder")
    }

    fn remove_empty_dir(&self, rel: &str) -> Result<bool, String> {
        if rel.trim_matches('/').is_empty() || !self.dir_exists(rel) {
            return Ok(false);
        }
        let v = self.rpc("files/list_folder", &json!({ "path": self.path(rel), "limit": 1 })).map_err(|f| self.msg(f, rel))?;
        if v["entries"].as_array().is_some_and(|a| !a.is_empty()) || v["has_more"].as_bool().unwrap_or(false) {
            return Ok(false);
        }
        self.delete(rel)?;
        Ok(true)
    }

    fn list_dirs(&self, rel: &str) -> Result<Vec<String>, String> {
        let mut v = vec![];
        self.list(rel, false, &AtomicBool::new(false), &mut |e| {
            if e[".tag"] == "folder" {
                if let Some(n) = e["name"].as_str().filter(|n| !is_internal(n)) {
                    v.push(n.to_string());
                }
            }
        })
        .map_err(|f| if not_found(&f) { format!("Folder \"{}\" not found in your Dropbox", self.path(rel).trim_start_matches('/')) } else { self.msg(f, rel) })?;
        v.sort_by_key(|s| s.to_lowercase());
        Ok(v)
    }

    fn create_dir(&self, rel: &str) -> Result<(), String> {
        if self.path(rel).is_empty() {
            return Ok(());
        }
        match self.rpc("files/create_folder_v2", &json!({ "path": self.path(rel), "autorename": false })) {
            Ok(_) => Ok(()),
            Err(f) if f.code() == 409 && f.body().contains("conflict/folder") => Ok(()),
            Err(f) => Err(self.msg(f, rel)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::oauth::fake::{self, serve, Resp};
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use std::sync::{Arc, Mutex};

    fn file(display: &str, size: u64, t: &str) -> Value {
        let name = display.rsplit('/').next().unwrap();
        json!({ ".tag": "file", "name": name, "path_display": display, "path_lower": display.to_lowercase(), "size": size, "client_modified": t, "server_modified": "2025-01-01T00:00:00Z" })
    }
    fn folder(display: &str) -> Value {
        let name = display.rsplit('/').next().unwrap();
        json!({ ".tag": "folder", "name": name, "path_display": display, "path_lower": display.to_lowercase() })
    }

    #[test]
    fn dropbox_against_fake_server() {
        let tokens = Arc::new(AtomicUsize::new(0));
        let busy = Arc::new(AtomicUsize::new(0));
        let up = Arc::new(Mutex::new(Vec::<u8>::new()));
        let (t2, b2, u2) = (tokens.clone(), busy.clone(), up.clone());
        let srv = serve(move |r, _| {
            if r.is("POST", "/token") {
                return fake::token(r, &t2, false);
            }
            if r.bearer() == "Bearer at1" {
                return Resp::json(401, json!({ "error_summary": "expired_access_token/" }));
            }
            let arg: Value = r.header("dropbox-api-arg").map(|a| serde_json::from_str(a).unwrap()).unwrap_or(Value::Null);
            match r.path.as_str() {
                "/2/files/get_metadata" => match r.json()["path"].as_str().unwrap() {
                    "/Backup" => Resp::json(200, folder("/Backup")),
                    "/Backup/A.txt" => Resp::json(200, file("/Backup/A.txt", 5, "2024-02-03T04:05:06Z")),
                    _ => Resp::json(409, json!({ "error_summary": "path/not_found/.." })),
                },
                "/2/files/list_folder" => {
                    assert_eq!(r.json()["recursive"], true);
                    Resp::json(200, json!({ "has_more": true, "cursor": "c1", "entries": [
                        folder("/Backup"),
                        folder("/Backup/Sub"),
                        // Dropbox may report a parent's case differently; the folder's own name wins.
                        file("/backup/sub/c.txt", 3, "2024-01-01T00:00:00Z"),
                        file("/Backup/.a.txt.skinkpart", 1, "2024-01-01T00:00:00Z"),
                        folder("/Backup/.skink-versions"),
                        file("/Backup/.skink-versions/old.txt", 1, "2024-01-01T00:00:00Z"),
                        folder("/Backup/Skip"),
                        file("/Backup/Skip/x.txt", 1, "2024-01-01T00:00:00Z"),
                    ]}))
                }
                "/2/files/list_folder/continue" => {
                    assert_eq!(r.json()["cursor"], "c1");
                    if b2.fetch_add(1, Ordering::SeqCst) == 0 {
                        return Resp::json(429, json!({ "error_summary": "too_many_requests/" })).with("Retry-After", "0");
                    }
                    Resp::json(200, json!({ "has_more": false, "entries": [file("/Backup/A.txt", 5, "2024-02-03T04:05:06Z")] }))
                }
                "/2/files/download" => {
                    assert_eq!(arg["path"], "/Backup/A.txt");
                    Resp::bytes(b"hello")
                }
                "/2/files/upload" | "/2/files/upload_session/finish" => {
                    let commit = if r.path.ends_with("upload") { arg.clone() } else { arg["commit"].clone() };
                    u2.lock().unwrap().extend_from_slice(&r.body);
                    let n = u2.lock().unwrap().len() as u64;
                    Resp::json(200, json!({ ".tag": "file", "name": "x", "size": n, "client_modified": commit["client_modified"] }))
                }
                "/2/files/upload_session/start" => {
                    u2.lock().unwrap().clear();
                    u2.lock().unwrap().extend_from_slice(&r.body);
                    Resp::json(200, json!({ "session_id": "S1" }))
                }
                "/2/files/upload_session/append_v2" => {
                    assert_eq!(arg["cursor"]["offset"].as_u64().unwrap() as usize, u2.lock().unwrap().len());
                    u2.lock().unwrap().extend_from_slice(&r.body);
                    Resp::json(200, Value::Null)
                }
                "/2/files/delete_v2" => match r.json()["path"].as_str().unwrap() {
                    "/Backup/A.txt" => Resp::json(200, json!({ "metadata": {} })),
                    _ => Resp::json(409, json!({ "error_summary": "path_lookup/not_found/.." })),
                },
                "/2/files/move_v2" => Resp::json(200, json!({ "metadata": {} })),
                _ => Resp::status(404),
            }
        });
        let session = Session::new(oauth::test_provider("dropbox", &srv.url), "", "rt").unwrap();
        let mut d = Dropbox::new(session, &format!("{}/2", srv.url), &format!("{}/2", srv.url), "Dropbox", "Backup");
        d.chunk = 4;
        d.check_root().unwrap();

        let mut items = vec![];
        d.walk("", &AtomicBool::new(false), &|_, name| name == "Skip", &mut |i| items.push(i)).unwrap();
        items.sort_by_key(|i| format!("{i:?}"));
        let t = |s| oauth::parse_time(s).unwrap();
        assert_eq!(
            items,
            vec![
                Item::File { rel: "A.txt".into(), size: 5, mtime: t("2024-02-03T04:05:06Z") },
                Item::File { rel: "Sub/c.txt".into(), size: 3, mtime: t("2024-01-01T00:00:00Z") },
            ]
        );
        // An explicitly requested internal prefix is walked.
        let mut items = vec![];
        d.walk(".skink-versions", &AtomicBool::new(false), &|_, _| false, &mut |i| items.push(i)).unwrap();
        assert_eq!(items, vec![Item::File { rel: ".skink-versions/old.txt".into(), size: 1, mtime: t("2024-01-01T00:00:00Z") }]);

        assert_eq!(d.stat("A.txt").unwrap(), Some(Meta { size: 5, mtime: t("2024-02-03T04:05:06Z") }));
        assert_eq!(d.stat("nope.txt").unwrap(), None);
        let mut s = String::new();
        d.open_read("A.txt").unwrap().read_to_string(&mut s).unwrap();
        assert_eq!(s, "hello");

        // Small upload; non-ASCII name escaped in the header; mtime in whole seconds.
        let mtime = 1_700_000_000_987_654_321;
        let m = d.write("é.txt", &mut &b"abc"[..], 3, mtime).unwrap();
        assert_eq!(m, Meta { size: 3, mtime: 1_700_000_000_000_000_000 });
        // Upload session: 4 + 4 + 2 bytes.
        let m = d.write("big.bin", &mut &b"0123456789"[..], 10, mtime).unwrap();
        assert_eq!(m.size, 10);
        assert_eq!(*up.lock().unwrap(), b"0123456789");
        assert!(d.write("short.bin", &mut &b"01234"[..], 10, mtime).is_err());

        d.delete("A.txt").unwrap();
        d.delete("gone.txt").unwrap();
        d.rename("A.txt", "Sub/B.txt").unwrap();

        let reqs = srv.reqs();
        assert_eq!(tokens.load(Ordering::SeqCst), 2);
        assert!(busy.load(Ordering::SeqCst) >= 2);
        let small = reqs.iter().find(|r| r.path == "/2/files/upload").unwrap();
        let arg = small.header("dropbox-api-arg").unwrap();
        assert!(arg.contains("\"path\":\"/Backup/\\u00e9.txt\""), "{arg}");
        assert!(arg.is_ascii());
        assert!(arg.contains("\"client_modified\":\"2023-11-14T22:13:20Z\"") && arg.contains("\"mode\":\"overwrite\"") && arg.contains("\"strict_conflict\":false"));
        assert_eq!(small.header("content-type"), Some("application/octet-stream"));
        assert_eq!(small.bearer(), "Bearer at2");
        let order: Vec<&str> = reqs.iter().map(|r| r.path.as_str()).filter(|p| p.contains("upload_session")).collect();
        assert_eq!(order, ["/2/files/upload_session/start", "/2/files/upload_session/append_v2", "/2/files/upload_session/finish", "/2/files/upload_session/start"]);
        let mv = reqs.iter().find(|r| r.path == "/2/files/move_v2").unwrap().json();
        assert_eq!(mv["from_path"], "/Backup/A.txt");
        assert_eq!(mv["to_path"], "/Backup/Sub/B.txt");
    }

    #[test]
    fn dropbox_messages() {
        let srv = serve(|r, _| {
            if r.is("POST", "/token") {
                return Resp::json(200, json!({ "access_token": "a", "expires_in": 3600 }));
            }
            match r.path.as_str() {
                "/files/get_metadata" => Resp::json(409, json!({ "error_summary": "path/not_found/." })),
                "/files/upload" => Resp::json(409, json!({ "error_summary": "path/insufficient_space/..." })),
                _ => Resp::status(404),
            }
        });
        let d = Dropbox::new(Session::new(oauth::test_provider("dropbox", &srv.url), "", "rt").unwrap(), &srv.url, &srv.url, "x", "Missing");
        assert_eq!(d.check_root().unwrap_err(), "Folder \"Missing\" not found in your Dropbox");
        assert!(d.write("a", &mut &b"x"[..], 1, 0).unwrap_err().starts_with("Your Dropbox is full"));
        assert_eq!(header_json(&json!({ "p": "a😀" })), "{\"p\":\"a\\ud83d\\ude00\"}");
    }
}
