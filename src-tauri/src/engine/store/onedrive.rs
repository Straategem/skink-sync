//! OneDrive (personal and work/school) through Microsoft Graph, the signed-in user's own drive.
//!
//! - The modification time is `fileSystemInfo.lastModifiedDateTime`, set from the source on
//!   upload and reported in whole seconds (OneDrive keeps no finer precision).
//! - Files up to 4 MB are uploaded with one PUT (then their time is set with a PATCH); larger
//!   files through an upload session in chunks (a multiple of 320 KiB), with the time given when
//!   the session is created. OneDrive replaces a file only when its upload completes, so no
//!   `.skinkpart` file is needed.
//! - Deleted files go to the OneDrive recycle bin.
//! - OneNote notebooks and other "package" items are not files and are left out.

use std::collections::HashMap;
use std::io::Read;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

use serde_json::{json, Value};

use super::oauth::{self, check_end, enc, message, read_chunk, Fail, Req, Session};
use super::{join, parent, Connection, Item, Meta, Secret, Store};
use crate::engine::util::{is_internal, CANCELLED};

const API: &str = "https://graph.microsoft.com/v1.0/me/drive";
const SELECT: &str = "id,name,size,file,folder,package,fileSystemInfo";
/// Largest file sent with a single PUT (Graph's limit is 4 MB).
const SIMPLE_MAX: u64 = 4 * 1024 * 1024;
/// Upload session chunk: must be a multiple of 320 KiB.
const CHUNK: usize = 32 * 320 * 1024;

pub fn open(c: &Connection, s: &Secret, path: &str) -> Result<Box<dyn Store>, String> {
    let session = Session::new(oauth::provider("onedrive")?, &c.id, &s.refresh_token)?;
    Ok(Box::new(OneDrive::new(session, API, &c.name, path)))
}

/// Whole seconds, as nanoseconds.
fn mtime_of(v: &Value) -> i64 {
    let t = v["fileSystemInfo"]["lastModifiedDateTime"].as_str().or_else(|| v["lastModifiedDateTime"].as_str()).and_then(oauth::parse_time).unwrap_or(0);
    t.div_euclid(1_000_000_000) * 1_000_000_000
}

fn meta_of(v: &Value) -> Meta {
    Meta { size: v["size"].as_u64().unwrap_or(0), mtime: mtime_of(v) }
}

pub(crate) struct OneDrive {
    s: Session,
    api: String,
    /// Connection name, for `describe`.
    #[allow(dead_code)]
    name: String,
    root: String,
    /// Folder ids by path from the top of the drive.
    dirs: Mutex<HashMap<String, String>>,
    simple_max: u64,
    chunk: usize,
}

impl OneDrive {
    pub(crate) fn new(s: Session, api: &str, name: &str, root: &str) -> Self {
        OneDrive {
            s,
            api: api.trim_end_matches('/').into(),
            name: name.into(),
            root: root.trim_matches('/').into(),
            dirs: Mutex::new(HashMap::new()),
            simple_max: SIMPLE_MAX,
            chunk: CHUNK,
        }
    }

    fn full(&self, rel: &str) -> String {
        join(&self.root, rel.trim_matches('/'))
    }

    /// Path-addressed item URL; `suffix` like "/children" or "/content".
    fn item_url(&self, full: &str, suffix: &str) -> String {
        if full.is_empty() {
            format!("{}/root{suffix}", self.api)
        } else {
            let p: Vec<String> = full.split('/').map(enc).collect();
            if suffix.is_empty() {
                format!("{}/root:/{}", self.api, p.join("/"))
            } else {
                format!("{}/root:/{}:{suffix}", self.api, p.join("/"))
            }
        }
    }

    fn msg(&self, f: Fail, rel: &str) -> String {
        message("OneDrive", &f, &format!("\"{}\"", self.full(rel)))
    }

    fn item(&self, full: &str) -> Result<Option<Value>, Fail> {
        match self.s.json(&Req::new("GET", self.item_url(full, "")).q("$select", SELECT)) {
            Ok(v) => Ok(Some(v)),
            Err(Fail::Status(404, _)) => Ok(None),
            Err(f) => Err(f),
        }
    }

    /// Children of a folder, across pages. `first` is the first page's URL.
    fn children(&self, first: String, cancel: &AtomicBool, each: &mut dyn FnMut(&Value)) -> Result<(), Fail> {
        let mut v = self.s.json(&Req::new("GET", first).q("$select", SELECT).q("$top", "1000"))?;
        loop {
            for e in v["value"].as_array().into_iter().flatten() {
                each(e);
            }
            let Some(next) = v["@odata.nextLink"].as_str().filter(|s| !s.is_empty()).map(str::to_string) else { return Ok(()) };
            if cancel.load(Ordering::Relaxed) {
                return Err(Fail::Net(CANCELLED.into()));
            }
            v = self.s.json(&Req::new("GET", next))?;
        }
    }

    /// Id of the folder at `full`, creating it (and parents) when missing.
    fn ensure_dir(&self, full: &str) -> Result<String, Fail> {
        if let Some(id) = self.dirs.lock().unwrap().get(full) {
            return Ok(id.clone());
        }
        let id = match self.item(full)? {
            Some(v) if v["folder"].is_object() => v["id"].as_str().unwrap_or("").to_string(),
            Some(_) => return Err(Fail::Status(409, json!({ "error": { "message": format!("\"{full}\" is a file, not a folder") } }).to_string())),
            None => {
                let pid = self.ensure_dir(parent(full))?;
                let name = full.rsplit('/').next().unwrap_or(full);
                let body = json!({ "name": name, "folder": {}, "@microsoft.graph.conflictBehavior": "fail" });
                match self.s.json(&Req::new("POST", format!("{}/items/{}/children", self.api, enc(&pid))).json(&body)) {
                    Ok(v) => v["id"].as_str().unwrap_or("").to_string(),
                    // Created meanwhile by another thread.
                    Err(Fail::Status(409, _)) => self.item(full)?.and_then(|v| v["id"].as_str().map(str::to_string)).unwrap_or_default(),
                    Err(f) => return Err(f),
                }
            }
        };
        if id.is_empty() {
            return Err(Fail::Net("unexpected reply from OneDrive".into()));
        }
        self.dirs.lock().unwrap().insert(full.to_string(), id.clone());
        Ok(id)
    }

    /// Run `f`; if the parent folder is missing (404), create it and try once more.
    fn with_parent<T>(&self, full: &str, f: impl Fn() -> Result<T, Fail>) -> Result<T, Fail> {
        match f() {
            Err(Fail::Status(404, _)) if !parent(full).is_empty() => {
                self.ensure_dir(parent(full))?;
                f()
            }
            r => r,
        }
    }
}

impl Store for OneDrive {
    fn describe(&self) -> String {
        format!("{} (OneDrive) /{}", self.name, self.root)
    }

    fn check_root(&self) -> Result<(), String> {
        match self.item(&self.root) {
            Ok(Some(v)) if v["folder"].is_object() => Ok(()),
            Ok(Some(_)) => Err(format!("\"{}\" in your OneDrive is a file, not a folder", self.root)),
            Ok(None) => Err(format!("Folder \"{}\" not found in your OneDrive", self.root)),
            Err(f) => Err(self.msg(f, "")),
        }
    }

    fn walk(&self, prefix: &str, cancel: &AtomicBool, skip_dir: &dyn Fn(&str, &str) -> bool, out: &mut dyn FnMut(Item)) -> Result<(), String> {
        let prefix = prefix.trim_matches('/');
        // (first page URL, store-relative folder)
        let mut stack = vec![(self.item_url(&self.full(prefix), "/children"), prefix.to_string())];
        let mut first = true;
        while let Some((url, rel)) = stack.pop() {
            if cancel.load(Ordering::Relaxed) {
                return Err(CANCELLED.into());
            }
            let mut subs = vec![];
            let res = self.children(url, cancel, &mut |e| {
                let Some(name) = e["name"].as_str() else { return };
                if is_internal(name) {
                    return;
                }
                let child = join(&rel, name);
                if e["folder"].is_object() {
                    if let Some(id) = e["id"].as_str() {
                        subs.push((id.to_string(), child));
                    }
                } else if e["file"].is_object() {
                    out(Item::File { rel: child, size: e["size"].as_u64().unwrap_or(0), mtime: mtime_of(e) });
                }
            });
            match res {
                Ok(()) => {}
                Err(_) if cancel.load(Ordering::Relaxed) => return Err(CANCELLED.into()),
                Err(Fail::Status(404, _)) if first => return Ok(()),
                Err(f) if first || f.is_fatal() => return Err(self.msg(f, &rel)),
                Err(_) => {
                    out(Item::Unreadable(rel));
                    continue;
                }
            }
            first = false;
            for (id, child) in subs.into_iter().rev() {
                let name = child.rsplit('/').next().unwrap_or(&child).to_string();
                if skip_dir(&child, &name) {
                    continue;
                }
                self.dirs.lock().unwrap().insert(self.full(&child), id.clone());
                stack.push((format!("{}/items/{}/children", self.api, enc(&id)), child));
            }
        }
        Ok(())
    }

    fn stat(&self, rel: &str) -> Result<Option<Meta>, String> {
        match self.item(&self.full(rel)) {
            Ok(Some(v)) if v["file"].is_object() => Ok(Some(meta_of(&v))),
            Ok(_) => Ok(None),
            Err(f) => Err(self.msg(f, rel)),
        }
    }

    fn open_read(&self, rel: &str) -> Result<Box<dyn Read + Send + '_>, String> {
        // Graph answers with a redirect to a pre-authenticated download URL; the agent follows
        // it without forwarding the Authorization header.
        let resp = self.s.send(&Req::new("GET", self.item_url(&self.full(rel), "/content"))).map_err(|f| self.msg(f, rel))?;
        Ok(resp.into_reader())
    }

    fn write(&self, rel: &str, src: &mut dyn Read, size: u64, mtime: i64) -> Result<Meta, String> {
        let full = self.full(rel);
        let fsi = json!({ "lastModifiedDateTime": oauth::fmt_time(mtime, false) });
        let mut buf = Vec::new();
        let v = if size <= self.simple_max {
            read_chunk(src, &mut buf, size as usize, 0, size)?;
            check_end(src, size)?;
            let url = self.item_url(&full, "/content");
            let item = self
                .with_parent(&full, || self.s.json(&Req::new("PUT", url.clone()).h("Content-Type", "application/octet-stream").bytes(&buf)))
                .map_err(|f| self.msg(f, rel))?;
            let id = item["id"].as_str().ok_or("unexpected reply from OneDrive")?.to_string();
            let patch = json!({ "fileSystemInfo": fsi });
            self.s.json(&Req::new("PATCH", format!("{}/items/{}", self.api, enc(&id))).json(&patch)).map_err(|f| self.msg(f, rel))?
        } else {
            let body = json!({ "item": { "@microsoft.graph.conflictBehavior": "replace", "fileSystemInfo": fsi } });
            let url = self.item_url(&full, "/createUploadSession");
            let sess = self.with_parent(&full, || self.s.json(&Req::new("POST", url.clone()).json(&body))).map_err(|f| self.msg(f, rel))?;
            let upload = sess["uploadUrl"].as_str().ok_or("OneDrive didn't start the upload")?.to_string();
            let mut done: u64 = 0;
            loop {
                let want = (size - done).min(self.chunk as u64) as usize;
                read_chunk(src, &mut buf, want, done, size).inspect_err(|_| {
                    let _ = self.s.send(&Req::new("DELETE", upload.clone()).no_auth());
                })?;
                let last = done + want as u64 == size;
                if last {
                    check_end(src, size)?;
                }
                // The upload URL is pre-authenticated: no Authorization header.
                let r = Req::new("PUT", upload.clone()).no_auth().h("Content-Range", format!("bytes {}-{}/{size}", done, done + want as u64 - 1)).bytes(&buf);
                let resp = self.s.send(&r).map_err(|f| self.msg(f, rel))?;
                done += want as u64;
                if last {
                    break resp.into_json::<Value>().map_err(|e| format!("unexpected reply from OneDrive ({e})"))?;
                }
            }
        };
        let m = meta_of(&v);
        if m.size != size {
            return Err(format!("OneDrive stored {} bytes of \"{full}\" instead of {size}", m.size));
        }
        Ok(m)
    }

    fn delete(&self, rel: &str) -> Result<(), String> {
        match self.s.send(&Req::new("DELETE", self.item_url(&self.full(rel), ""))) {
            Ok(_) | Err(Fail::Status(404, _)) => Ok(()),
            Err(f) => Err(self.msg(f, rel)),
        }
    }

    fn rename(&self, from: &str, to: &str) -> Result<(), String> {
        let tf = self.full(to);
        let pid = self.ensure_dir(parent(&tf)).map_err(|f| self.msg(f, parent(to)))?;
        let body = json!({ "name": tf.rsplit('/').next().unwrap_or(&tf), "parentReference": { "id": pid } });
        self.s.send(&Req::new("PATCH", self.item_url(&self.full(from), "")).json(&body)).map(|_| ()).map_err(|f| self.msg(f, from))
    }

    fn dir_exists(&self, rel: &str) -> bool {
        matches!(self.item(&self.full(rel)), Ok(Some(v)) if v["folder"].is_object())
    }

    fn remove_empty_dir(&self, rel: &str) -> Result<bool, String> {
        let full = self.full(rel);
        if rel.trim_matches('/').is_empty() {
            return Ok(false);
        }
        match self.item(&full).map_err(|f| self.msg(f, rel))? {
            Some(v) if v["folder"].is_object() && v["folder"]["childCount"].as_u64() == Some(0) => {}
            _ => return Ok(false),
        }
        self.delete(rel)?;
        let prefix = format!("{full}/");
        self.dirs.lock().unwrap().retain(|k, _| *k != full && !k.starts_with(&prefix));
        Ok(true)
    }

    fn list_dirs(&self, rel: &str) -> Result<Vec<String>, String> {
        let mut v = vec![];
        self.children(self.item_url(&self.full(rel), "/children"), &AtomicBool::new(false), &mut |e| {
            if e["folder"].is_object() {
                if let Some(n) = e["name"].as_str().filter(|n| !is_internal(n)) {
                    v.push(n.to_string());
                }
            }
        })
        .map_err(|f| if f.code() == 404 { format!("Folder \"{}\" not found in your OneDrive", self.full(rel)) } else { self.msg(f, rel) })?;
        v.sort_by_key(|s| s.to_lowercase());
        Ok(v)
    }

    fn create_dir(&self, rel: &str) -> Result<(), String> {
        self.ensure_dir(&self.full(rel)).map(|_| ()).map_err(|f| self.msg(f, rel))
    }
}

#[cfg(test)]
mod tests {
    use super::super::oauth::fake::{self, serve, Resp};
    use super::super::secrets;
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use std::sync::Arc;

    fn file(id: &str, name: &str, size: u64, t: &str) -> Value {
        json!({ "id": id, "name": name, "size": size, "file": {}, "fileSystemInfo": { "lastModifiedDateTime": t } })
    }
    fn folder(id: &str, name: &str, children: u64) -> Value {
        json!({ "id": id, "name": name, "folder": { "childCount": children } })
    }

    #[test]
    fn onedrive_against_fake_server() {
        let tokens = Arc::new(AtomicUsize::new(0));
        let busy = Arc::new(AtomicUsize::new(0));
        let up = Arc::new(Mutex::new(Vec::<u8>::new()));
        let sess = Arc::new(Mutex::new(Value::Null));
        let deleted = Arc::new(AtomicUsize::new(0));
        let d2 = deleted.clone();
        let (t2, b2, u2, s2) = (tokens.clone(), busy.clone(), up.clone(), sess.clone());
        let srv = serve(move |r, url| {
            if r.is("POST", "/token") {
                return fake::token(r, &t2, true);
            }
            if r.path.starts_with("/upsess/") {
                assert_eq!(r.header("authorization"), None);
                let mut u = u2.lock().unwrap();
                u.extend_from_slice(&r.body);
                let total: usize = r.header("content-range").unwrap().rsplit('/').next().unwrap().parse().unwrap();
                if u.len() < total {
                    return Resp::json(202, json!({ "nextExpectedRanges": [format!("{}-", u.len())] }));
                }
                let t = s2.lock().unwrap()["item"]["fileSystemInfo"]["lastModifiedDateTime"].clone();
                return Resp::json(201, json!({ "id": "BIG", "name": "big.bin", "size": total, "file": {}, "fileSystemInfo": { "lastModifiedDateTime": t } }));
            }
            if r.bearer() == "Bearer at1" {
                return Resp::json(401, json!({ "error": { "code": "InvalidAuthenticationToken" } }));
            }
            let p = r.path.strip_prefix("/v1.0/me/drive").unwrap_or(&r.path);
            match (r.method.as_str(), p) {
                ("GET", "/root:/Docs") => Resp::json(200, folder("D1", "Docs", 3)),
                ("GET", "/root:/Docs/a b.txt") => Resp::json(200, file("A1", "a b.txt", 5, "2024-02-03T04:05:06Z")),
                ("GET", "/root:/Docs/Empty") => Resp::json(200, folder("E1", "Empty", 0)),
                ("GET", "/root:/Docs:/children") => Resp::json(200, json!({
                    "@odata.nextLink": format!("{url}/v1.0/me/drive/items/D1/children?$skiptoken=x"),
                    "value": [
                        folder("S1", "Sub", 1),
                        file("A1", "a b.txt", 5, "2024-02-03T04:05:06Z"),
                        { "id": "N1", "name": "Notebook", "package": { "type": "oneNote" } },
                        folder("V1", ".skink-versions", 1),
                    ]
                })),
                ("GET", "/items/D1/children") => {
                    assert_eq!(r.q("$skiptoken").as_deref(), Some("x"));
                    Resp::json(200, json!({ "value": [file("B1", "b.txt", 2, "2024-01-01T00:00:00.5Z")] }))
                }
                ("GET", "/items/S1/children") => Resp::json(200, json!({ "value": [file("C1", "c.txt", 3, "2024-01-01T00:00:00Z")] })),
                ("GET", "/root:/Docs/a b.txt:/content") => Resp::bytes(b"hello"),
                ("PUT", "/root:/Docs/new/n.txt:/content") => {
                    // Parent missing the first time.
                    if b2.fetch_add(1, Ordering::SeqCst) == 0 {
                        return Resp::json(404, json!({ "error": { "code": "itemNotFound" } }));
                    }
                    Resp::json(201, json!({ "id": "NEW", "name": "n.txt", "size": r.body.len(), "file": {} }))
                }
                ("GET", "/root:/Docs/new") => Resp::json(404, json!({ "error": { "code": "itemNotFound" } })),
                ("POST", "/items/D1/children") => {
                    assert_eq!(r.json()["@microsoft.graph.conflictBehavior"], "fail");
                    Resp::json(201, folder("NEWDIR", "new", 0))
                }
                ("PATCH", "/items/NEW") => Resp::json(200, json!({ "id": "NEW", "size": 3, "file": {}, "fileSystemInfo": r.json()["fileSystemInfo"] })),
                ("POST", "/root:/Docs/big.bin:/createUploadSession") => {
                    *s2.lock().unwrap() = r.json();
                    u2.lock().unwrap().clear();
                    Resp::json(200, json!({ "uploadUrl": format!("{url}/upsess/1") }))
                }
                ("DELETE", "/root:/Docs/a b.txt") => {
                    if d2.swap(1, Ordering::SeqCst) == 0 {
                        return Resp::json(503, json!({})).with("Retry-After", "0");
                    }
                    Resp::status(204)
                }
                ("DELETE", "/root:/Docs/Empty") => Resp::status(204),
                ("PATCH", "/root:/Docs/a b.txt") => Resp::json(200, json!({ "id": "A1" })),
                ("GET", "/root:/Docs/Sub") => Resp::json(200, folder("S1", "Sub", 1)),
                _ => Resp::json(404, json!({ "error": { "code": "itemNotFound" } })),
            }
        });
        secrets::save("od-test", &Secret { refresh_token: "rt1".into(), password: "keep".into(), ..Default::default() }).unwrap();
        let session = Session::new(oauth::test_provider("onedrive", &srv.url), "od-test", "rt1").unwrap();
        let mut o = OneDrive::new(session, &format!("{}/v1.0/me/drive", srv.url), "OneDrive", "Docs");
        o.simple_max = 1024;
        o.chunk = 320 * 1024;
        o.check_root().unwrap();

        let mut items = vec![];
        o.walk("", &AtomicBool::new(false), &|_, _| false, &mut |i| items.push(i)).unwrap();
        items.sort_by_key(|i| format!("{i:?}"));
        let t = |s| oauth::parse_time(s).unwrap();
        assert_eq!(
            items,
            vec![
                Item::File { rel: "Sub/c.txt".into(), size: 3, mtime: t("2024-01-01T00:00:00Z") },
                Item::File { rel: "a b.txt".into(), size: 5, mtime: t("2024-02-03T04:05:06Z") },
                // Fractions dropped.
                Item::File { rel: "b.txt".into(), size: 2, mtime: t("2024-01-01T00:00:00Z") },
            ]
        );
        assert_eq!(o.stat("a b.txt").unwrap(), Some(Meta { size: 5, mtime: t("2024-02-03T04:05:06Z") }));
        assert_eq!(o.stat("nope").unwrap(), None);
        let mut s = String::new();
        o.open_read("a b.txt").unwrap().read_to_string(&mut s).unwrap();
        assert_eq!(s, "hello");

        // Small upload into a missing folder: PUT → 404 → folder created → PUT → PATCH time.
        let mtime = 1_700_000_000_987_654_321;
        let m = o.write("new/n.txt", &mut &b"abc"[..], 3, mtime).unwrap();
        assert_eq!(m, Meta { size: 3, mtime: 1_700_000_000_000_000_000 });
        // Upload session, 3 chunks, time in the session's item.
        let data: Vec<u8> = (0..700 * 1024).map(|i| (i % 253) as u8).collect();
        let m = o.write("big.bin", &mut &data[..], data.len() as u64, mtime).unwrap();
        assert_eq!(m, Meta { size: data.len() as u64, mtime: 1_700_000_000_000_000_000 });
        assert_eq!(*up.lock().unwrap(), data);
        assert_eq!(sess.lock().unwrap()["item"]["fileSystemInfo"]["lastModifiedDateTime"], "2023-11-14T22:13:20Z");

        o.delete("a b.txt").unwrap();
        o.delete("missing").unwrap();
        o.rename("a b.txt", "Sub/z.txt").unwrap();
        assert!(o.remove_empty_dir("Empty").unwrap());
        assert!(!o.remove_empty_dir("Sub").unwrap());

        let reqs = srv.reqs();
        // 401 → one refresh; Microsoft's rotated refresh token was saved, nothing else changed.
        assert_eq!(tokens.load(Ordering::SeqCst), 2);
        let saved = secrets::load("od-test");
        assert_eq!(saved.refresh_token, "rt3");
        assert_eq!(saved.password, "keep");
        secrets::remove("od-test");
        assert_eq!(busy.load(Ordering::SeqCst), 2, "PUT retried after creating the folder");
        let ranges: Vec<&str> = reqs.iter().filter(|r| r.path == "/upsess/1").map(|r| r.header("content-range").unwrap()).collect();
        assert_eq!(ranges, ["bytes 0-327679/716800", "bytes 327680-655359/716800", "bytes 655360-716799/716800"]);
        let patch = reqs.iter().find(|r| r.is("PATCH", "/v1.0/me/drive/items/NEW")).unwrap();
        assert_eq!(patch.json()["fileSystemInfo"]["lastModifiedDateTime"], "2023-11-14T22:13:20Z");
        assert_eq!(patch.bearer(), "Bearer at2");
        let mv = reqs.iter().find(|r| r.is("PATCH", "/v1.0/me/drive/root:/Docs/a b.txt")).unwrap().json();
        assert_eq!(mv, json!({ "name": "z.txt", "parentReference": { "id": "S1" } }));
        assert_eq!(reqs.iter().filter(|r| r.is("DELETE", "/v1.0/me/drive/root:/Docs/a b.txt")).count(), 2);
    }

    #[test]
    fn onedrive_missing_root_and_quota() {
        let srv = serve(|r, _| {
            if r.is("POST", "/token") {
                return Resp::json(200, json!({ "access_token": "a", "expires_in": 3600 }));
            }
            if r.method == "PUT" {
                return Resp::json(507, json!({ "error": { "code": "quotaLimitReached", "message": "Insufficient Space Available" } }));
            }
            Resp::json(404, json!({ "error": { "code": "itemNotFound" } }))
        });
        let o = OneDrive::new(Session::new(oauth::test_provider("onedrive", &srv.url), "", "rt").unwrap(), &srv.url, "x", "Gone");
        assert_eq!(o.check_root().unwrap_err(), "Folder \"Gone\" not found in your OneDrive");
        let mut n = 0;
        o.walk("", &AtomicBool::new(false), &|_, _| false, &mut |_| n += 1).unwrap();
        assert_eq!(n, 0);
        assert!(o.write("a", &mut &b"x"[..], 1, 0).unwrap_err().starts_with("Your OneDrive is full"));
        assert_eq!(o.item_url("a b/c#d", "/content"), format!("{}/root:/a%20b/c%23d:/content", srv.url));
    }
}
