//! Google Drive (REST API v3), "My Drive" only.
//!
//! Drive addresses items by id, not by path, so paths are resolved folder by folder by name and
//! the folder ids are cached. Notes:
//! - Native Google Docs, Sheets, Slides, Forms, shortcuts etc. (`application/vnd.google-apps.*`)
//!   have no file content or size and cannot be synced as files: `walk` leaves them out entirely
//!   and they are never touched.
//! - Drive allows several items with the same name in one folder. Skink Sync uses the most
//!   recently modified one and ignores the others.
//! - Uploads use the resumable protocol in chunks (a multiple of 256 KiB). An existing file is
//!   updated in place by id, which Drive applies atomically when the upload completes, so no
//!   `.skinkpart` file is needed. `modifiedTime` is set from the source (Drive keeps milliseconds).
//! - Deleting moves the file to the Drive trash, where it can be recovered for 30 days.

use std::collections::HashMap;
use std::io::Read;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

use serde_json::{json, Value};

use super::oauth::{self, check_end, enc, message, read_chunk, Fail, Req, Session};
use super::{join, parent, Connection, Item, Meta, Secret, Store};
use crate::engine::util::{is_internal, CANCELLED};

const API: &str = "https://www.googleapis.com/drive/v3";
const UPLOAD: &str = "https://www.googleapis.com/upload/drive/v3";
const FOLDER: &str = "application/vnd.google-apps.folder";
const GOOGLE_APPS: &str = "application/vnd.google-apps.";
const FILE_FIELDS: &str = "id,name,mimeType,size,modifiedTime";
/// Upload chunk size: must be a multiple of 256 KiB.
const CHUNK: usize = 8 * 1024 * 1024;

pub fn open(c: &Connection, s: &Secret, path: &str) -> Result<Box<dyn Store>, String> {
    let session = Session::new(oauth::provider("gdrive")?, &c.id, &s.refresh_token)?;
    Ok(Box::new(GDrive::new(session, API, UPLOAD, &c.name, path)))
}

#[derive(Clone, Debug)]
struct GFile {
    id: String,
    name: String,
    mime: String,
    size: Option<u64>,
    mtime: i64,
}

impl GFile {
    fn from(v: &Value) -> Option<GFile> {
        Some(GFile {
            id: v["id"].as_str()?.to_string(),
            name: v["name"].as_str().unwrap_or("").to_string(),
            mime: v["mimeType"].as_str().unwrap_or("").to_string(),
            size: v["size"].as_str().and_then(|s| s.parse().ok()).or_else(|| v["size"].as_u64()),
            mtime: v["modifiedTime"].as_str().and_then(oauth::parse_time).unwrap_or(0),
        })
    }
    fn is_folder(&self) -> bool {
        self.mime == FOLDER
    }
    /// A file with real content (not a folder, Google Doc or shortcut).
    fn is_blob(&self) -> bool {
        !self.mime.starts_with(GOOGLE_APPS) && self.size.is_some()
    }
    fn meta(&self) -> Meta {
        Meta { size: self.size.unwrap_or(0), mtime: self.mtime }
    }
}

/// Of several same-named items, the most recently modified.
fn newest(items: impl Iterator<Item = GFile>) -> Option<GFile> {
    items.max_by_key(|f| f.mtime)
}

/// Quote a value for a Drive query.
fn quote(s: &str) -> String {
    format!("'{}'", s.replace('\\', "\\\\").replace('\'', "\\'"))
}

pub(crate) struct GDrive {
    s: Session,
    api: String,
    upload: String,
    /// Connection name, for `describe`.
    #[allow(dead_code)]
    name: String,
    root: String,
    /// Folder ids by path from the top of My Drive ("" = "root").
    dirs: Mutex<HashMap<String, String>>,
    /// Held while creating folders, so concurrent uploads don't create duplicates.
    mkdir: Mutex<()>,
    chunk: usize,
}

impl GDrive {
    pub(crate) fn new(s: Session, api: &str, upload: &str, name: &str, root: &str) -> Self {
        let mut dirs = HashMap::new();
        dirs.insert(String::new(), "root".to_string());
        GDrive {
            s,
            api: api.trim_end_matches('/').into(),
            upload: upload.trim_end_matches('/').into(),
            name: name.into(),
            root: root.trim_matches('/').into(),
            dirs: Mutex::new(dirs),
            mkdir: Mutex::new(()),
            chunk: CHUNK,
        }
    }

    fn full(&self, rel: &str) -> String {
        join(&self.root, rel.trim_matches('/'))
    }

    fn msg(&self, f: Fail, rel: &str) -> String {
        message(self.s.label(), &f, &format!("\"{}\"", self.full(rel)))
    }

    /// All children of a folder matching `extra` (a query fragment), across pages.
    fn list(&self, id: &str, extra: &str, cancel: Option<&AtomicBool>) -> Result<Vec<GFile>, Fail> {
        let q = format!("{} in parents and trashed = false{extra}", quote(id));
        let mut out = vec![];
        let mut token = String::new();
        loop {
            if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                return Err(Fail::Net(CANCELLED.into()));
            }
            let mut r = Req::new("GET", format!("{}/files", self.api))
                .q("q", q.clone())
                .q("fields", format!("nextPageToken,files({FILE_FIELDS})"))
                .q("pageSize", "1000")
                .q("spaces", "drive");
            if !token.is_empty() {
                r = r.q("pageToken", token.clone());
            }
            let v = self.s.json(&r)?;
            out.extend(v["files"].as_array().into_iter().flatten().filter_map(GFile::from));
            match v["nextPageToken"].as_str() {
                Some(t) if !t.is_empty() => token = t.to_string(),
                _ => return Ok(out),
            }
        }
    }

    fn child(&self, parent_id: &str, name: &str, folder: bool) -> Result<Option<GFile>, Fail> {
        let items = self.list(parent_id, &format!(" and name = {}", quote(name)), None)?;
        Ok(newest(items.into_iter().filter(|f| f.name == name && if folder { f.is_folder() } else { f.is_blob() })))
    }

    /// Id of the folder at `full` (path from the top of My Drive), if it exists.
    fn dir_id(&self, full: &str) -> Result<Option<String>, Fail> {
        if let Some(id) = self.dirs.lock().unwrap().get(full) {
            return Ok(Some(id.clone()));
        }
        let Some(pid) = self.dir_id(parent(full))? else { return Ok(None) };
        let name = full.rsplit('/').next().unwrap_or(full);
        let found = self.child(&pid, name, true)?.map(|f| f.id);
        if let Some(id) = &found {
            self.dirs.lock().unwrap().insert(full.to_string(), id.clone());
        }
        Ok(found)
    }

    /// Id of the folder at `full`, creating it (and its parents) if needed.
    fn ensure_dir(&self, full: &str) -> Result<String, Fail> {
        if let Some(id) = self.dir_id(full)? {
            return Ok(id);
        }
        let pid = self.ensure_dir(parent(full))?;
        let _guard = self.mkdir.lock().unwrap();
        if let Some(id) = self.dir_id(full)? {
            return Ok(id);
        }
        let name = full.rsplit('/').next().unwrap_or(full);
        let body = json!({ "name": name, "mimeType": FOLDER, "parents": [pid] });
        let v = self.s.json(&Req::new("POST", format!("{}/files", self.api)).q("fields", "id").json(&body))?;
        let id = v["id"].as_str().ok_or_else(|| Fail::Net("unexpected reply from Google Drive".into()))?.to_string();
        self.dirs.lock().unwrap().insert(full.to_string(), id.clone());
        Ok(id)
    }

    fn file(&self, rel: &str) -> Result<Option<GFile>, Fail> {
        let full = self.full(rel);
        let Some(pid) = self.dir_id(parent(&full))? else { return Ok(None) };
        self.child(&pid, full.rsplit('/').next().unwrap_or(&full), false)
    }

    fn forget_dir(&self, full: &str) {
        let prefix = format!("{full}/");
        self.dirs.lock().unwrap().retain(|k, _| k != full && !k.starts_with(&prefix));
    }
}

impl Store for GDrive {
    fn describe(&self) -> String {
        format!("{} (Google Drive) /{}", self.name, self.root)
    }

    fn check_root(&self) -> Result<(), String> {
        if self.root.is_empty() {
            // Checks the sign-in.
            return self.s.json(&Req::new("GET", format!("{}/files/root", self.api)).q("fields", "id")).map(|_| ()).map_err(|f| self.msg(f, ""));
        }
        match self.dir_id(&self.root) {
            Ok(Some(_)) => Ok(()),
            Ok(None) => Err(format!("Folder \"{}\" not found in your Google Drive", self.root)),
            Err(f) => Err(self.msg(f, "")),
        }
    }

    fn walk(&self, prefix: &str, cancel: &AtomicBool, skip_dir: &dyn Fn(&str, &str) -> bool, out: &mut dyn FnMut(Item)) -> Result<(), String> {
        let prefix = prefix.trim_matches('/');
        let start = match self.dir_id(&self.full(prefix)) {
            Ok(Some(id)) => id,
            Ok(None) => return Ok(()),
            Err(f) => return Err(self.msg(f, prefix)),
        };
        let mut stack = vec![(start, prefix.to_string())];
        let mut first = true;
        while let Some((id, rel)) = stack.pop() {
            if cancel.load(Ordering::Relaxed) {
                return Err(CANCELLED.into());
            }
            let items = match self.list(&id, "", Some(cancel)) {
                Ok(v) => v,
                Err(_) if cancel.load(Ordering::Relaxed) => return Err(CANCELLED.into()),
                Err(f) if first || f.is_fatal() => return Err(self.msg(f, &rel)),
                Err(_) => {
                    out(Item::Unreadable(rel));
                    continue;
                }
            };
            first = false;
            // Same-named items: keep the most recently modified one of each kind.
            let mut folders: HashMap<String, GFile> = HashMap::new();
            let mut files: HashMap<String, GFile> = HashMap::new();
            for f in items {
                if is_internal(&f.name) || f.name.is_empty() || f.name.contains('/') {
                    continue;
                }
                let map = if f.is_folder() {
                    &mut folders
                } else if f.is_blob() {
                    &mut files
                } else {
                    continue; // Google Docs/Sheets/Slides, shortcuts: not syncable as files.
                };
                if map.get(&f.name).map_or(true, |o| f.mtime > o.mtime) {
                    map.insert(f.name.clone(), f);
                }
            }
            for (name, f) in files {
                out(Item::File { rel: join(&rel, &name), size: f.size.unwrap_or(0), mtime: f.mtime });
            }
            let mut subs: Vec<(String, GFile)> = folders.into_iter().collect();
            subs.sort_by(|a, b| b.0.cmp(&a.0));
            for (name, f) in subs {
                let child = join(&rel, &name);
                if skip_dir(&child, &name) {
                    continue;
                }
                self.dirs.lock().unwrap().insert(self.full(&child), f.id.clone());
                stack.push((f.id, child));
            }
        }
        Ok(())
    }

    fn stat(&self, rel: &str) -> Result<Option<Meta>, String> {
        self.file(rel).map(|f| f.map(|f| f.meta())).map_err(|f| self.msg(f, rel))
    }

    fn open_read(&self, rel: &str) -> Result<Box<dyn Read + Send + '_>, String> {
        let f = self.file(rel).map_err(|f| self.msg(f, rel))?.ok_or_else(|| format!("\"{}\" not found in your Google Drive", self.full(rel)))?;
        let resp = self.s.send(&Req::new("GET", format!("{}/files/{}", self.api, enc(&f.id))).q("alt", "media")).map_err(|e| self.msg(e, rel))?;
        Ok(resp.into_reader())
    }

    fn write(&self, rel: &str, src: &mut dyn Read, size: u64, mtime: i64) -> Result<Meta, String> {
        let full = self.full(rel);
        let name = full.rsplit('/').next().unwrap_or(&full).to_string();
        let pid = self.ensure_dir(parent(&full)).map_err(|f| self.msg(f, parent(rel)))?;
        let existing = self.child(&pid, &name, false).map_err(|f| self.msg(f, rel))?;
        let modified = oauth::fmt_time(mtime, true);
        // Start a resumable upload: a new file in the folder, or new content for the existing id.
        let (meta, init) = match &existing {
            Some(f) => (json!({ "modifiedTime": modified }), Req::new("PATCH", format!("{}/files/{}", self.upload, enc(&f.id)))),
            None => (json!({ "name": name, "parents": [pid], "modifiedTime": modified }), Req::new("POST", format!("{}/files", self.upload))),
        };
        let init = init
            .q("uploadType", "resumable")
            .q("fields", FILE_FIELDS)
            .h("X-Upload-Content-Type", "application/octet-stream")
            .h("X-Upload-Content-Length", size.to_string())
            .json(&meta);
        let resp = self.s.send(&init).map_err(|f| self.msg(f, rel))?;
        let session = resp.header("location").ok_or("Google Drive didn't start the upload")?.to_string();

        let mut buf = Vec::new();
        let mut done: u64 = 0;
        loop {
            let want = (size - done).min(self.chunk as u64) as usize;
            read_chunk(src, &mut buf, want, done, size)?;
            let last = done + want as u64 == size;
            if last {
                check_end(src, size)?;
            }
            let range = if size == 0 { "bytes */0".to_string() } else { format!("bytes {}-{}/{size}", done, done + want as u64 - 1) };
            let resp = self.s.send(&Req::new("PUT", session.clone()).h("Content-Range", range).bytes(&buf)).map_err(|f| self.msg(f, rel))?;
            done += want as u64;
            if resp.status() == 308 {
                // Incomplete: Drive confirms what it has ("Range: bytes=0-N").
                let got = resp.header("range").and_then(|r| r.rsplit('-').next()).and_then(|n| n.parse::<u64>().ok()).map(|n| n + 1).unwrap_or(0);
                if got != done || last {
                    return Err(format!("Google Drive received only part of \"{full}\". It will be uploaded again next time."));
                }
                continue;
            }
            let v: Value = resp.into_json().map_err(|e| format!("unexpected reply from Google Drive ({e})"))?;
            let f = GFile::from(&v).ok_or("unexpected reply from Google Drive")?;
            let m = f.meta();
            if m.size != size {
                return Err(format!("Google Drive stored {} bytes of \"{full}\" instead of {size}", m.size));
            }
            return Ok(m);
        }
    }

    fn delete(&self, rel: &str) -> Result<(), String> {
        let Some(f) = self.file(rel).map_err(|f| self.msg(f, rel))? else { return Ok(()) };
        let body = json!({ "trashed": true });
        match self.s.send(&Req::new("PATCH", format!("{}/files/{}", self.api, enc(&f.id))).q("fields", "id").json(&body)) {
            Ok(_) => Ok(()),
            Err(Fail::Status(404, _)) => Ok(()),
            Err(f) => Err(self.msg(f, rel)),
        }
    }

    fn rename(&self, from: &str, to: &str) -> Result<(), String> {
        let f = self.file(from).map_err(|f| self.msg(f, from))?.ok_or_else(|| format!("\"{}\" not found in your Google Drive", self.full(from)))?;
        let (ff, tf) = (self.full(from), self.full(to));
        let old_pid = self.dir_id(parent(&ff)).map_err(|f| self.msg(f, from))?.unwrap_or_default();
        let new_pid = self.ensure_dir(parent(&tf)).map_err(|f| self.msg(f, parent(to)))?;
        let body = json!({ "name": tf.rsplit('/').next().unwrap_or(&tf) });
        let mut r = Req::new("PATCH", format!("{}/files/{}", self.api, enc(&f.id))).q("fields", "id");
        if old_pid != new_pid {
            r = r.q("addParents", new_pid).q("removeParents", old_pid);
        }
        self.s.send(&r.json(&body)).map(|_| ()).map_err(|f| self.msg(f, from))
    }

    fn dir_exists(&self, rel: &str) -> bool {
        matches!(self.dir_id(&self.full(rel)), Ok(Some(_)))
    }

    fn remove_empty_dir(&self, rel: &str) -> Result<bool, String> {
        let full = self.full(rel);
        if rel.trim_matches('/').is_empty() {
            return Ok(false);
        }
        let Some(id) = self.dir_id(&full).map_err(|f| self.msg(f, rel))? else { return Ok(false) };
        let r = Req::new("GET", format!("{}/files", self.api)).q("q", format!("{} in parents and trashed = false", quote(&id))).q("fields", "files(id)").q("pageSize", "1");
        let v = self.s.json(&r).map_err(|f| self.msg(f, rel))?;
        if v["files"].as_array().is_some_and(|a| !a.is_empty()) {
            return Ok(false);
        }
        let body = json!({ "trashed": true });
        self.s.send(&Req::new("PATCH", format!("{}/files/{}", self.api, enc(&id))).q("fields", "id").json(&body)).map_err(|f| self.msg(f, rel))?;
        self.forget_dir(&full);
        Ok(true)
    }

    fn list_dirs(&self, rel: &str) -> Result<Vec<String>, String> {
        let id = self.dir_id(&self.full(rel)).map_err(|f| self.msg(f, rel))?.ok_or_else(|| format!("Folder \"{}\" not found in your Google Drive", self.full(rel)))?;
        let items = self.list(&id, &format!(" and mimeType = {}", quote(FOLDER)), None).map_err(|f| self.msg(f, rel))?;
        let mut v: Vec<String> = items.into_iter().filter(|f| f.is_folder() && !is_internal(&f.name)).map(|f| f.name).collect();
        v.sort_by_key(|s| s.to_lowercase());
        v.dedup();
        Ok(v)
    }

    fn create_dir(&self, rel: &str) -> Result<(), String> {
        self.ensure_dir(&self.full(rel)).map(|_| ()).map_err(|f| self.msg(f, rel))
    }
}

#[cfg(test)]
mod tests {
    use super::super::oauth::fake::{self, serve, Resp};
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use std::sync::Arc;

    fn file(id: &str, name: &str, size: u64, t: &str) -> Value {
        json!({ "id": id, "name": name, "mimeType": "application/octet-stream", "size": size.to_string(), "modifiedTime": t })
    }
    fn folder(id: &str, name: &str) -> Value {
        json!({ "id": id, "name": name, "mimeType": FOLDER, "modifiedTime": "2024-01-01T00:00:00Z" })
    }

    #[test]
    fn gdrive_against_fake_server() {
        let tokens = Arc::new(AtomicUsize::new(0));
        let busy = Arc::new(AtomicUsize::new(0));
        let uploaded = Arc::new(Mutex::new(Vec::<u8>::new()));
        let started = Arc::new(Mutex::new(Value::Null));
        let (t2, b2, u2, s2) = (tokens.clone(), busy.clone(), uploaded.clone(), started.clone());
        let srv = serve(move |r, url| {
            if r.is("POST", "/token") {
                return fake::token(r, &t2, false);
            }
            if r.bearer() == "Bearer at1" {
                return Resp::json(401, json!({ "error": { "code": 401, "message": "Invalid Credentials" } }));
            }
            let q = r.q("q").unwrap_or_default();
            if r.is("GET", "/drive/v3/files") {
                if q.contains("'root' in parents") && q.contains("name = 'Sync'") {
                    return Resp::json(200, json!({ "files": [folder("F1", "Sync")] }));
                }
                if q == "'F1' in parents and trashed = false" {
                    // First listing is rate limited once.
                    if b2.fetch_add(1, Ordering::SeqCst) == 0 {
                        return Resp::json(429, json!({})).with("Retry-After", "0");
                    }
                    return match r.q("pageToken").as_deref() {
                        None => Resp::json(200, json!({ "nextPageToken": "p2", "files": [
                            { "id": "D1", "name": "Notes", "mimeType": "application/vnd.google-apps.document", "modifiedTime": "2024-01-01T00:00:00Z" },
                            file("A1", "a.txt", 5, "2024-02-03T04:05:06.789Z"),
                            folder("F2", "sub"),
                            folder("V1", ".skink-versions"),
                            file("P1", ".x.skinkpart", 1, "2024-01-01T00:00:00Z"),
                        ]})),
                        Some("p2") => Resp::json(200, json!({ "files": [
                            file("B1", "b.txt", 1, "2024-01-01T00:00:00Z"),
                            file("B2", "b.txt", 2, "2024-05-01T00:00:00Z"),
                        ]})),
                        _ => Resp::status(400),
                    };
                }
                if q == "'F2' in parents and trashed = false" {
                    return Resp::json(200, json!({ "files": [file("C1", "c.txt", 3, "2024-01-01T00:00:00Z")] }));
                }
                if q.contains("'F1' in parents") && q.contains("name = 'a.txt'") {
                    return Resp::json(200, json!({ "files": [file("A1", "a.txt", 5, "2024-02-03T04:05:06.789Z")] }));
                }
                if q.contains("'F1' in parents") && q.contains("name = 'it\\'s.bin'") {
                    return Resp::json(200, json!({ "files": [] }));
                }
                if q.contains("'F1' in parents") && q.contains("name = 'new'") {
                    return Resp::json(200, json!({ "files": [] }));
                }
                if q.contains("'F3' in parents") {
                    return Resp::json(200, json!({ "files": [] }));
                }
                return Resp::json(200, json!({ "files": [] }));
            }
            if r.is("POST", "/drive/v3/files") {
                assert_eq!(r.json()["mimeType"], FOLDER);
                assert_eq!(r.json()["parents"][0], "F1");
                return Resp::json(200, json!({ "id": "F3" }));
            }
            if r.is("POST", "/upload/drive/v3/files") || r.is("PATCH", "/upload/drive/v3/files/A1") {
                assert_eq!(r.q("uploadType").as_deref(), Some("resumable"));
                *s2.lock().unwrap() = r.json();
                u2.lock().unwrap().clear();
                return Resp::status(200).with("Location", &format!("{url}/upload/session/1"));
            }
            if r.is("PUT", "/upload/session/1") {
                let cr = r.header("content-range").unwrap().to_string();
                let mut u = u2.lock().unwrap();
                u.extend_from_slice(&r.body);
                let total: usize = cr.rsplit('/').next().unwrap().parse().unwrap();
                if u.len() < total {
                    return Resp::status(308).with("Range", &format!("bytes=0-{}", u.len() - 1));
                }
                let m = s2.lock().unwrap()["modifiedTime"].clone();
                return Resp::json(200, json!({ "id": "N1", "name": "x", "mimeType": "application/octet-stream", "size": total.to_string(), "modifiedTime": m }));
            }
            if r.is("GET", "/drive/v3/files/A1") && r.q("alt").as_deref() == Some("media") {
                return Resp::bytes(b"hello");
            }
            if r.method == "PATCH" && r.path.starts_with("/drive/v3/files/") {
                return Resp::json(200, json!({ "id": "x" }));
            }
            Resp::status(404)
        });
        let session = Session::new(oauth::test_provider("gdrive", &srv.url), "", "rt1").unwrap();
        let mut g = GDrive::new(session, &format!("{}/drive/v3", srv.url), &format!("{}/upload/drive/v3", srv.url), "My Drive", "Sync");
        g.chunk = 256 * 1024;
        g.check_root().unwrap();

        // Listing: paginated, Google Docs and internal names skipped, newest duplicate wins.
        let mut items = vec![];
        g.walk("", &AtomicBool::new(false), &|_, _| false, &mut |i| items.push(i)).unwrap();
        items.sort_by_key(|i| format!("{i:?}"));
        assert_eq!(
            items,
            vec![
                Item::File { rel: "a.txt".into(), size: 5, mtime: 1_706_933_106_789_000_000 },
                Item::File { rel: "b.txt".into(), size: 2, mtime: oauth::parse_time("2024-05-01T00:00:00Z").unwrap() },
                Item::File { rel: "sub/c.txt".into(), size: 3, mtime: oauth::parse_time("2024-01-01T00:00:00Z").unwrap() },
            ]
        );
        // skip_dir prunes; a cancelled walk stops.
        let mut n = 0;
        g.walk("", &AtomicBool::new(false), &|rel, _| rel == "sub", &mut |_| n += 1).unwrap();
        assert_eq!(n, 2);
        assert_eq!(g.walk("", &AtomicBool::new(true), &|_, _| false, &mut |_| ()).unwrap_err(), CANCELLED);

        assert_eq!(g.stat("a.txt").unwrap(), Some(Meta { size: 5, mtime: 1_706_933_106_789_000_000 }));
        let mut s = String::new();
        g.open_read("a.txt").unwrap().read_to_string(&mut s).unwrap();
        assert_eq!(s, "hello");

        // Chunked resumable upload of a new file into a new folder.
        let data: Vec<u8> = (0..600 * 1024).map(|i| (i % 251) as u8).collect();
        let mtime = 1_700_000_000_123_456_789;
        let m = g.write("new/big.bin", &mut &data[..], data.len() as u64, mtime).unwrap();
        assert_eq!(m, Meta { size: data.len() as u64, mtime: 1_700_000_000_123_000_000 });
        assert_eq!(*uploaded.lock().unwrap(), data);
        assert_eq!(started.lock().unwrap()["modifiedTime"], "2023-11-14T22:13:20.123Z");
        assert_eq!(started.lock().unwrap()["parents"][0], "F3");
        // Small update in place, by id.
        let m = g.write("a.txt", &mut &b"HELLO!"[..], 6, mtime).unwrap();
        assert_eq!(m.size, 6);
        // Short source is an error.
        assert!(g.write("it's.bin", &mut &b"abc"[..], 10, mtime).is_err());

        g.delete("a.txt").unwrap();
        g.delete("missing.txt").unwrap();
        g.rename("a.txt", "new/z.txt").unwrap();

        let reqs = srv.reqs();
        // 401 with at1 → one refresh → at2 used from then on.
        assert_eq!(tokens.load(Ordering::SeqCst), 2);
        assert!(reqs.iter().filter(|r| r.path != "/token").skip(1).all(|r| r.bearer() == "Bearer at2"));
        // The rate-limited listing was retried.
        assert!(busy.load(Ordering::SeqCst) >= 2);
        let ranges: Vec<String> = reqs.iter().filter(|r| r.path == "/upload/session/1").filter_map(|r| r.header("content-range").map(str::to_string)).collect();
        assert_eq!(&ranges[..3], &["bytes 0-262143/614400", "bytes 262144-524287/614400", "bytes 524288-614399/614400"]);
        assert_eq!(ranges[3], "bytes 0-5/6");
        assert!(reqs.iter().any(|r| r.is("PATCH", "/upload/drive/v3/files/A1")));
        // Delete = trash.
        let del = reqs.iter().find(|r| r.is("PATCH", "/drive/v3/files/A1") && r.json()["trashed"] == true).unwrap();
        assert_eq!(del.json(), json!({ "trashed": true }));
        // Rename = PATCH name + parents.
        let mv = reqs.iter().find(|r| r.is("PATCH", "/drive/v3/files/A1") && r.json()["name"] == "z.txt").unwrap();
        assert_eq!(mv.q("addParents").as_deref(), Some("F3"));
        assert_eq!(mv.q("removeParents").as_deref(), Some("F1"));
        // Only one folder was created.
        assert_eq!(reqs.iter().filter(|r| r.is("POST", "/drive/v3/files")).count(), 1);
    }

    #[test]
    fn gdrive_missing_root_and_expired_sign_in() {
        let srv = serve(|r, _| {
            if r.is("POST", "/token") {
                return Resp::json(400, json!({ "error": "invalid_grant" }));
            }
            Resp::json(200, json!({ "files": [] }))
        });
        let g = GDrive::new(Session::new(oauth::test_provider("gdrive", &srv.url), "", "rt").unwrap(), &srv.url, &srv.url, "x", "Nope");
        assert_eq!(g.check_root().unwrap_err(), "Your Google Drive sign-in has expired — sign in again in Settings → Connections");
        let srv = serve(|r, _| if r.is("POST", "/token") { Resp::json(200, json!({ "access_token": "a", "expires_in": 3600 })) } else { Resp::json(200, json!({ "files": [] })) });
        let g = GDrive::new(Session::new(oauth::test_provider("gdrive", &srv.url), "", "rt").unwrap(), &srv.url, &srv.url, "x", "Nope");
        assert_eq!(g.check_root().unwrap_err(), "Folder \"Nope\" not found in your Google Drive");
        assert_eq!(g.stat("a").unwrap(), None);
        let mut n = 0;
        g.walk("", &AtomicBool::new(false), &|_, _| false, &mut |_| n += 1).unwrap();
        assert_eq!(n, 0);
    }
}
