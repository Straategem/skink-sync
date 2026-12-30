//! S3-compatible object storage (AWS S3, MinIO, Backblaze B2, Wasabi, Cloudflare R2, NAS apps, …)
//! with AWS Signature Version 4.
//!
//! `Connection::host` is the endpoint URL (empty = AWS for the region), options `bucket`, `region`
//! (default `us-east-1`) and `path_style` (`"1"` = `https://endpoint/bucket/key`, otherwise
//! `https://bucket.endpoint/key`). The store is rooted at the key prefix `path`.
//!
//! Folders are implied by keys. Uploads go straight to the final key (an S3 PUT is atomic); files
//! above `MULTIPART_THRESHOLD` use a multipart upload, one part in memory at a time. S3 cannot set
//! LastModified: the source mtime is kept in `x-amz-meta-mtime` for reference, and the store
//! reports LastModified in whole seconds everywhere (listings give milliseconds, HEAD gives
//! seconds), so `write`, `walk` and `stat` always agree.

use std::collections::HashMap;
use std::io::{BufReader, Read};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

/// Cap on one listing reply: far above any real folder, but a broken or hostile server cannot
/// make Skink Sync read an endless reply into memory.
const MAX_LISTING_BYTES: u64 = 256 * 1024 * 1024;

use hmac::{Hmac, Mac};
use percent_encoding::{utf8_percent_encode, AsciiSet, NON_ALPHANUMERIC};
use quick_xml::events::Event;
use sha2::{Digest, Sha256};

use super::{join, Connection, Item, Meta, Secret, Store};
use crate::engine::util::{is_internal, read_full, CANCELLED};

/// Files above this size are uploaded in parts.
pub const MULTIPART_THRESHOLD: u64 = 64 * 1024 * 1024;
/// Size of one multipart part (raised for huge files: S3 allows at most 10 000 parts).
pub const PART_SIZE: u64 = 16 * 1024 * 1024;
/// Largest object a single CopyObject can copy (used by `rename`).
const MAX_COPY: u64 = 5 * 1024 * 1024 * 1024;

/// RFC 3986 unreserved characters stay, everything else is percent-encoded (SigV4 `UriEncode`).
const UNRESERVED: &AsciiSet = &NON_ALPHANUMERIC.remove(b'-').remove(b'.').remove(b'_').remove(b'~');
const EMPTY_SHA256: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
const UNSIGNED: &str = "UNSIGNED-PAYLOAD";

pub fn open(c: &Connection, s: &Secret, path: &str) -> Result<Box<dyn Store>, String> {
    Ok(Box::new(S3::new(c, s, path)?))
}

// ---------------------------------------------------------------------------------------------
// Signature Version 4
// ---------------------------------------------------------------------------------------------

fn hmac(key: &[u8], data: &str) -> Vec<u8> {
    let mut m = Hmac::<Sha256>::new_from_slice(key).expect("HMAC accepts any key length");
    m.update(data.as_bytes());
    m.finalize().into_bytes().to_vec()
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn sha256_hex(b: &[u8]) -> String {
    hex(&Sha256::digest(b))
}

fn uri_encode(s: &str) -> String {
    utf8_percent_encode(s, UNRESERVED).to_string()
}

/// Encode an object key for the path: each segment encoded, `/` kept.
fn encode_key(key: &str) -> String {
    key.split('/').map(uri_encode).collect::<Vec<_>>().join("/")
}

/// The canonical (and sent) query string: encoded, sorted by key then value.
fn canonical_query(q: &[(&str, &str)]) -> String {
    let mut v: Vec<(String, String)> = q.iter().map(|(k, v)| (uri_encode(k), uri_encode(v))).collect();
    v.sort();
    v.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join("&")
}

/// Compute the `Authorization` header. `headers` are the headers to sign (any case; must include
/// `host`, `x-amz-date` and `x-amz-content-sha256`); `uri` is the encoded path as sent.
#[allow(clippy::too_many_arguments)]
fn authorization(
    access_key: &str,
    secret_key: &str,
    region: &str,
    method: &str,
    uri: &str,
    query: &str,
    headers: &[(String, String)],
    payload_hash: &str,
    amz_date: &str,
) -> String {
    let mut h: Vec<(String, String)> = headers
        .iter()
        .map(|(k, v)| (k.to_ascii_lowercase(), v.split_whitespace().collect::<Vec<_>>().join(" ")))
        .collect();
    h.sort();
    let canon_headers: String = h.iter().map(|(k, v)| format!("{k}:{v}\n")).collect();
    let signed: String = h.iter().map(|(k, _)| k.as_str()).collect::<Vec<_>>().join(";");
    let canonical = format!("{method}\n{uri}\n{query}\n{canon_headers}\n{signed}\n{payload_hash}");
    let date = &amz_date[..8];
    let scope = format!("{date}/{region}/s3/aws4_request");
    let to_sign = format!("AWS4-HMAC-SHA256\n{amz_date}\n{scope}\n{}", sha256_hex(canonical.as_bytes()));
    let k = hmac(format!("AWS4{secret_key}").as_bytes(), date);
    let k = hmac(&k, region);
    let k = hmac(&k, "s3");
    let k = hmac(&k, "aws4_request");
    let sig = hex(&hmac(&k, &to_sign));
    format!("AWS4-HMAC-SHA256 Credential={access_key}/{scope}, SignedHeaders={signed}, Signature={sig}")
}

// ---------------------------------------------------------------------------------------------
// XML replies
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Default, PartialEq)]
struct Listing {
    /// (key, size, mtime in ns)
    objects: Vec<(String, u64, i64)>,
    prefixes: Vec<String>,
    next: Option<String>,
}

/// Collect the text of elements by local-name path, e.g. `Contents/Key`. Calls `f(path, text)` for
/// each leaf and `f(path, "")` at the end of each element named in `ends`.
fn walk_xml(body: impl std::io::BufRead, mut f: impl FnMut(&str, &str)) -> Result<(), String> {
    let mut r = quick_xml::Reader::from_reader(body);
    let mut buf = Vec::new();
    let mut path: Vec<String> = Vec::new();
    let mut text = String::new();
    loop {
        match r.read_event_into(&mut buf).map_err(|e| format!("unreadable reply from the server ({e})"))? {
            Event::Start(e) => {
                path.push(e.local_name().into_inner().to_string());
                text.clear();
            }
            ev @ (Event::Text(_) | Event::CData(_) | Event::GeneralRef(_)) => xml_text(&ev, &mut text)?,
            Event::End(_) => {
                // Skip the root element in the path: "ListBucketResult/Contents/Key" -> "Contents/Key".
                let p = path.iter().skip(1).map(String::as_str).collect::<Vec<_>>().join("/");
                f(&p, &text);
                text.clear();
                path.pop();
            }
            Event::Eof => break,
            _ => {}
        }
        buf.clear();
    }
    Ok(())
}

/// LastModified from a listing (ISO 8601, milliseconds) or HEAD (RFC 1123, seconds), as whole
/// seconds in nanoseconds so both agree.
fn parse_time(s: &str) -> i64 {
    let s = s.trim();
    chrono::DateTime::parse_from_rfc3339(s)
        .or_else(|_| chrono::DateTime::parse_from_rfc2822(s))
        .map(|t| t.timestamp() * 1_000_000_000)
        .unwrap_or(0)
}

fn parse_listing(body: impl std::io::BufRead) -> Result<Listing, String> {
    let mut l = Listing::default();
    let (mut key, mut size, mut mtime) = (String::new(), 0u64, 0i64);
    let mut truncated = false;
    let mut token = None;
    walk_xml(body, |p, t| match p {
        "Contents/Key" => key = t.to_string(),
        "Contents/Size" => size = t.trim().parse().unwrap_or(0),
        "Contents/LastModified" => mtime = parse_time(t),
        "Contents" => l.objects.push((std::mem::take(&mut key), std::mem::take(&mut size), std::mem::take(&mut mtime))),
        "CommonPrefixes/Prefix" => l.prefixes.push(t.to_string()),
        "IsTruncated" => truncated = t.trim() == "true",
        "NextContinuationToken" => token = Some(t.trim().to_string()),
        _ => {}
    })?;
    l.next = if truncated { token.filter(|t| !t.is_empty()) } else { None };
    Ok(l)
}

/// `(Code, Message, Region)` of an S3 error body.
fn parse_error(body: &str) -> (String, String, String) {
    let (mut code, mut msg, mut region) = (String::new(), String::new(), String::new());
    let _ = walk_xml(body.as_bytes(), |p, t| match p {
        "Code" => code = t.trim().to_string(),
        "Message" => msg = t.trim().to_string(),
        "Region" => region = t.trim().to_string(),
        _ => {}
    });
    (code, msg, region)
}

// ---------------------------------------------------------------------------------------------
// The store
// ---------------------------------------------------------------------------------------------

/// Exactly `left` bytes from `inner`; an early end is an error (the server would otherwise wait).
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

enum Body<'a> {
    Empty,
    Bytes(&'a [u8]),
    /// Streamed upload of a known length (sent as UNSIGNED-PAYLOAD).
    Stream(&'a mut dyn Read, u64),
}

pub struct S3 {
    name: String,
    agent: ureq::Agent,
    /// `https://endpoint[:port]` without a trailing slash.
    scheme: String,
    /// Endpoint host[:port].
    host: String,
    bucket: String,
    region: String,
    path_style: bool,
    /// Key prefix of the store root, without slashes at either end ("" = whole bucket).
    root: String,
    access_key: String,
    secret_key: String,
    multipart_threshold: u64,
    part_size: u64,
    /// `max-keys` for listings (`None` = the service's default, 1000). Tests use tiny pages.
    page_size: Option<String>,
}

impl S3 {
    fn new(c: &Connection, s: &Secret, path: &str) -> Result<Self, String> {
        let bucket = c.opt("bucket").trim().to_string();
        if bucket.is_empty() {
            return Err("Enter the bucket name".into());
        }
        let region = match c.opt("region").trim() {
            "" => "us-east-1".to_string(),
            r => r.to_string(),
        };
        let endpoint = match c.host.trim() {
            "" => format!("https://s3.{region}.amazonaws.com"),
            h if h.contains("://") => h.to_string(),
            h => format!("https://{h}"),
        };
        let (scheme, rest) = endpoint.split_once("://").unwrap();
        let scheme = scheme.to_ascii_lowercase();
        if scheme != "https" && scheme != "http" {
            return Err("The endpoint must start with https:// (or http://)".into());
        }
        let host = rest.split(['/', '?', '#']).next().unwrap_or("");
        let host = host.rsplit('@').next().unwrap_or("").to_ascii_lowercase();
        if host.is_empty() {
            return Err("The endpoint has no host name".into());
        }
        let mut host = host;
        let default_port = if scheme == "https" { 443 } else { 80 };
        if c.port != 0 && c.port != default_port && !host.contains(':') {
            host = format!("{host}:{}", c.port);
        }
        // Virtual-hosted addressing cannot work with an IP address or a bare name like "localhost".
        let bare = host.split(':').next().unwrap_or("");
        let ip_like = bare.parse::<std::net::Ipv4Addr>().is_ok() || host.starts_with('[') || !bare.contains('.');
        let path_style = c.opt("path_style") == "1" || ip_like;
        Ok(Self {
            name: c.name.clone(),
            agent: ureq::AgentBuilder::new()
                .timeout_connect(Duration::from_secs(20))
                .timeout_read(Duration::from_secs(60))
                .timeout_write(Duration::from_secs(60))
                .redirects(0)
                .user_agent(concat!("SkinkSync/", env!("CARGO_PKG_VERSION")))
                .build(),
            scheme,
            host,
            bucket,
            region,
            path_style,
            root: path.trim_matches('/').to_string(),
            access_key: c.username.trim().to_string(),
            secret_key: s.secret_key.trim().to_string(),
            multipart_threshold: MULTIPART_THRESHOLD,
            part_size: PART_SIZE,
            page_size: None,
        })
    }

    /// Full object key of `rel`.
    fn key(&self, rel: &str) -> String {
        join(&self.root, rel.trim_matches('/'))
    }

    /// Key prefix for listing the contents of folder `rel` ("" or ending in `/`).
    fn dir_prefix(&self, rel: &str) -> String {
        let k = self.key(rel);
        if k.is_empty() {
            k
        } else {
            format!("{k}/")
        }
    }

    /// (Host header, encoded path) for `key` (`None` = the bucket itself).
    fn target(&self, key: Option<&str>) -> (String, String) {
        let k = key.map(encode_key).unwrap_or_default();
        if self.path_style {
            (self.host.clone(), format!("/{}/{k}", uri_encode(&self.bucket)))
        } else {
            (format!("{}.{}", self.bucket, self.host), format!("/{k}"))
        }
    }

    fn where_(&self) -> String {
        format!("{}://{}", self.scheme, self.host)
    }

    /// Send a signed request. HTTP errors come back as `Err(Ok((status, body)))`; failures to
    /// reach the server as `Err(Err(message))`.
    fn send(
        &self,
        method: &str,
        key: Option<&str>,
        query: &[(&str, &str)],
        extra: &[(&str, String)],
        body: Body,
    ) -> Result<ureq::Response, Result<(u16, String, Option<String>), String>> {
        let (host, path) = self.target(key);
        let qs = canonical_query(query);
        let payload_hash = match &body {
            Body::Empty => EMPTY_SHA256.to_string(),
            Body::Bytes(b) => sha256_hex(b),
            Body::Stream(..) => UNSIGNED.to_string(),
        };
        let amz_date = chrono::Utc::now().format("%Y%m%dT%H%M%SZ").to_string();
        let mut headers: Vec<(String, String)> = vec![
            ("host".into(), host.clone()),
            ("x-amz-date".into(), amz_date.clone()),
            ("x-amz-content-sha256".into(), payload_hash.clone()),
        ];
        headers.extend(extra.iter().map(|(k, v)| (k.to_string(), v.clone())));
        let auth = authorization(&self.access_key, &self.secret_key, &self.region, method, &path, &qs, &headers, &payload_hash, &amz_date);
        let url = format!("{}://{host}{path}{}{qs}", self.scheme, if qs.is_empty() { "" } else { "?" });
        let mut req = self.agent.request(method, &url).set("Authorization", &auth);
        for (k, v) in &headers {
            req = req.set(k, v);
        }
        let res = match body {
            Body::Empty if method == "PUT" || method == "POST" => req.set("Content-Length", "0").call(),
            Body::Empty => req.call(),
            Body::Bytes(b) => req.send_bytes(b),
            Body::Stream(r, len) => req.set("Content-Length", &len.to_string()).send(Exact { inner: r, left: len }),
        };
        let fail = |resp: ureq::Response| {
            let code = resp.status();
            let region = resp.header("x-amz-bucket-region").map(str::to_string);
            let mut text = String::new();
            let _ = resp.into_reader().take(64 * 1024).read_to_string(&mut text);
            Err(Ok((code, text, region)))
        };
        match res {
            Ok(resp) if resp.status() >= 300 => fail(resp),
            Ok(resp) => Ok(resp),
            Err(ureq::Error::Status(_, resp)) => fail(resp),
            Err(ureq::Error::Transport(t)) => Err(Err(format!("Couldn't reach {}: {t}", self.where_()))),
        }
    }

    /// User-facing text for a failed request about `what`.
    fn explain(&self, e: Result<(u16, String, Option<String>), String>, what: &str) -> String {
        let (status, body, region_hdr) = match e {
            Err(msg) => return msg,
            Ok(x) => x,
        };
        let (code, msg, region_body) = parse_error(&body);
        let region = region_hdr.filter(|r| !r.is_empty()).or((!region_body.is_empty()).then_some(region_body));
        let b = &self.bucket;
        match code.as_str() {
            "InvalidAccessKeyId" | "SignatureDoesNotMatch" | "InvalidSecurity" | "InvalidToken" => {
                "Access denied: check the access key and secret".into()
            }
            "AccessDenied" | "AllAccessDisabled" => format!("Access denied: check the access key and secret, and that this key may use bucket \"{b}\""),
            "NoSuchBucket" => format!("Bucket \"{b}\" not found"),
            "RequestTimeTooSkewed" => {
                "This computer's clock is too far from the server's time, so the server refused the request. Set the date and time correctly (turn on automatic time) and try again.".into()
            }
            "PermanentRedirect" | "AuthorizationHeaderMalformed" | "IllegalLocationConstraintException" => match region {
                Some(r) => format!("Bucket \"{b}\" is in region \"{r}\": set the connection's region to \"{r}\""),
                None => format!("Bucket \"{b}\" is in a different region or needs a different endpoint"),
            },
            "NoSuchKey" => format!("{what} was not found"),
            "EntityTooLarge" => format!("{what} is too large for this service"),
            "SlowDown" | "ServiceUnavailable" => "The storage service is busy; it will be retried later".into(),
            _ => match status {
                401 | 403 => "Access denied: check the access key and secret".into(),
                404 => format!("Bucket \"{b}\" or {what} not found"),
                301 | 307 => match region {
                    Some(r) => format!("Bucket \"{b}\" is in region \"{r}\": set the connection's region to \"{r}\""),
                    None => format!("Bucket \"{b}\" is in a different region or needs a different endpoint"),
                },
                _ if !code.is_empty() => format!("The storage service refused {what}: {code} ({status}){}", if msg.is_empty() { String::new() } else { format!(": {msg}") }),
                _ => format!("The storage service refused {what} ({status})"),
            },
        }
    }

    /// One page of ListObjectsV2.
    fn list_page(&self, prefix: &str, delimiter: bool, token: Option<&str>, max: Option<&str>) -> Result<Listing, String> {
        let mut q: Vec<(&str, &str)> = vec![("list-type", "2"), ("prefix", prefix)];
        if delimiter {
            q.push(("delimiter", "/"));
        }
        if let Some(t) = token {
            q.push(("continuation-token", t));
        }
        if let Some(m) = max.or(self.page_size.as_deref()) {
            q.push(("max-keys", m));
        }
        let resp = self.send("GET", None, &q, &[], Body::Empty).map_err(|e| self.explain(e, "the listing"))?;
        parse_listing(BufReader::new(resp.into_reader().take(MAX_LISTING_BYTES)))
    }

    fn head(&self, rel: &str) -> Result<Option<Meta>, String> {
        let key = self.key(rel);
        if key.is_empty() || key.ends_with('/') {
            return Ok(None);
        }
        match self.send("HEAD", Some(&key), &[], &[], Body::Empty) {
            Ok(resp) => {
                let size = resp.header("content-length").and_then(|v| v.trim().parse().ok()).unwrap_or(0);
                let mtime = resp.header("last-modified").map(parse_time).unwrap_or(0);
                Ok(Some(Meta { size, mtime }))
            }
            Err(Ok((404, ..))) => Ok(None),
            Err(e) => Err(self.explain(e, &format!("\"{rel}\""))),
        }
    }

    fn put_single(&self, key: &str, src: &mut dyn Read, size: u64, meta: &[(&str, String)]) -> Result<(), String> {
        self.send("PUT", Some(key), &[], meta, Body::Stream(src, size)).map(|_| ()).map_err(|e| self.explain(e, "the upload"))
    }

    fn put_multipart(&self, key: &str, src: &mut dyn Read, size: u64, meta: &[(&str, String)]) -> Result<(), String> {
        // At most 10 000 parts; round the part size up to whole MiB.
        let mib = 1024 * 1024;
        let part_size = self.part_size.max(size.div_ceil(10_000).div_ceil(mib) * mib);
        let resp = self.send("POST", Some(key), &[("uploads", "")], meta, Body::Empty).map_err(|e| self.explain(e, "the upload"))?;
        let mut upload_id = String::new();
        walk_xml(BufReader::new(resp.into_reader().take(MAX_LISTING_BYTES)), |p, t| {
            if p == "UploadId" {
                upload_id = t.trim().to_string();
            }
        })?;
        if upload_id.is_empty() {
            return Err("The storage service did not start the upload (no upload id)".into());
        }
        let res = (|| -> Result<(), String> {
            let mut buf = vec![0u8; part_size.min(size) as usize];
            let mut etags = vec![];
            let mut left = size;
            let mut n = 0u32;
            while left > 0 {
                n += 1;
                let want = part_size.min(left) as usize;
                let got = read_full(&mut &mut *src, &mut buf[..want]).map_err(|e| e.to_string())?;
                if got < want {
                    return Err("the source file ended early".into());
                }
                left -= want as u64;
                let num = n.to_string();
                let part = &buf[..want];
                let resp = self
                    .send("PUT", Some(key), &[("partNumber", &num), ("uploadId", &upload_id)], &[], Body::Stream(&mut &part[..], want as u64))
                    .map_err(|e| self.explain(e, "the upload"))?;
                let etag = resp.header("etag").ok_or("The storage service sent no ETag for an uploaded part")?.to_string();
                etags.push(etag);
            }
            let mut xml = String::from("<CompleteMultipartUpload>");
            for (i, e) in etags.iter().enumerate() {
                let e = e.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;");
                xml.push_str(&format!("<Part><PartNumber>{}</PartNumber><ETag>{e}</ETag></Part>", i + 1));
            }
            xml.push_str("</CompleteMultipartUpload>");
            let resp = self
                .send("POST", Some(key), &[("uploadId", &upload_id)], &[("content-type", "application/xml".into())], Body::Bytes(xml.as_bytes()))
                .map_err(|e| self.explain(e, "the upload"))?;
            // CompleteMultipartUpload can fail with 200 OK and an error document.
            let mut text = String::new();
            let _ = resp.into_reader().take(64 * 1024).read_to_string(&mut text);
            if text.contains("<Error>") {
                return Err(self.explain(Ok((500, text, None)), "the upload"));
            }
            Ok(())
        })();
        if res.is_err() {
            let _ = self.send("DELETE", Some(key), &[("uploadId", &upload_id)], &[], Body::Empty);
        }
        res
    }
}

impl Store for S3 {
    fn describe(&self) -> String {
        format!("{} (S3) /{}", self.name, self.root)
    }

    /// The bucket must be reachable; the prefix need not exist yet (folders are implied by keys).
    fn check_root(&self) -> Result<(), String> {
        if self.access_key.is_empty() || self.secret_key.is_empty() {
            return Err("Enter the access key and secret".into());
        }
        self.list_page(&self.dir_prefix(""), true, None, Some("1")).map(|_| ())
    }

    fn walk(&self, prefix: &str, cancel: &AtomicBool, skip_dir: &dyn Fn(&str, &str) -> bool, out: &mut dyn FnMut(Item)) -> Result<(), String> {
        let prefix = prefix.trim_matches('/');
        let list_prefix = self.dir_prefix(prefix);
        let root_len = self.dir_prefix("").len();
        let start_depth = prefix.split('/').filter(|s| !s.is_empty()).count();
        let mut skipped: HashMap<String, bool> = HashMap::new();
        let mut token: Option<String> = None;
        loop {
            if cancel.load(Ordering::Relaxed) {
                return Err(CANCELLED.into());
            }
            let page = self.list_page(&list_prefix, false, token.as_deref(), None)?;
            'objects: for (key, size, mtime) in page.objects {
                if cancel.load(Ordering::Relaxed) {
                    return Err(CANCELLED.into());
                }
                // Folder markers ("a/b/") and odd keys are not files.
                if key.ends_with('/') || key.len() <= root_len {
                    continue;
                }
                let rel = &key[root_len..];
                let parts: Vec<&str> = rel.split('/').collect();
                if parts.iter().any(|p| p.is_empty()) || parts.len() <= start_depth {
                    continue;
                }
                // Every folder below the requested prefix, then the file name.
                let mut end = parts[..start_depth].iter().map(|p| p.len() + 1).sum::<usize>();
                for name in &parts[start_depth..parts.len() - 1] {
                    end += name.len();
                    let dir_rel = &rel[..end];
                    end += 1;
                    if is_internal(name) {
                        continue 'objects;
                    }
                    let skip = *skipped.entry(dir_rel.to_string()).or_insert_with(|| skip_dir(dir_rel, name));
                    if skip {
                        continue 'objects;
                    }
                }
                if is_internal(parts[parts.len() - 1]) {
                    continue;
                }
                out(Item::File { rel: rel.to_string(), size, mtime });
            }
            match page.next {
                Some(t) => token = Some(t),
                None => return Ok(()),
            }
        }
    }

    fn stat(&self, rel: &str) -> Result<Option<Meta>, String> {
        self.head(rel)
    }

    fn open_read(&self, rel: &str) -> Result<Box<dyn Read + Send + '_>, String> {
        let resp = self.send("GET", Some(&self.key(rel)), &[], &[], Body::Empty).map_err(|e| self.explain(e, &format!("\"{rel}\"")))?;
        Ok(Box::new(resp.into_reader()))
    }

    fn write(&self, rel: &str, src: &mut dyn Read, size: u64, mtime: i64) -> Result<Meta, String> {
        let key = self.key(rel);
        let meta = [("x-amz-meta-mtime", mtime.to_string()), ("content-type", "application/octet-stream".to_string())];
        if size > self.multipart_threshold {
            self.put_multipart(&key, src, size, &meta)?;
        } else {
            self.put_single(&key, src, size, &meta)?;
        }
        let m = self.head(rel)?.ok_or_else(|| format!("\"{rel}\" is missing after upload"))?;
        if m.size != size {
            return Err(format!("The storage service stored {} bytes of \"{rel}\" instead of {size}", m.size));
        }
        Ok(m)
    }

    fn delete(&self, rel: &str) -> Result<(), String> {
        let key = self.key(rel);
        if rel.trim_matches('/').is_empty() {
            return Err("Refusing to delete the root folder".into());
        }
        match self.send("DELETE", Some(&key), &[], &[], Body::Empty) {
            Ok(_) | Err(Ok((404, ..))) => Ok(()),
            Err(e) => Err(self.explain(e, &format!("deleting \"{rel}\""))),
        }
    }

    /// CopyObject then DeleteObject (S3 has no rename). Up to 5 GB.
    fn rename(&self, from: &str, to: &str) -> Result<(), String> {
        let m = self.head(from)?.ok_or_else(|| format!("\"{from}\" was not found"))?;
        if m.size > MAX_COPY {
            return Err(format!("\"{from}\" is larger than 5 GB, which S3 cannot move in one step"));
        }
        let source = format!("/{}/{}", uri_encode(&self.bucket), encode_key(&self.key(from)));
        let resp = self
            .send("PUT", Some(&self.key(to)), &[], &[("x-amz-copy-source", source), ("x-amz-metadata-directive", "COPY".into())], Body::Empty)
            .map_err(|e| self.explain(e, &format!("moving \"{from}\"")))?;
        // CopyObject can fail with 200 OK and an error document.
        let mut text = String::new();
        let _ = resp.into_reader().take(64 * 1024).read_to_string(&mut text);
        if text.contains("<Error>") {
            return Err(self.explain(Ok((500, text, None)), &format!("moving \"{from}\"")));
        }
        if self.head(to)?.map(|n| n.size) != Some(m.size) {
            return Err(format!("Moving \"{from}\" to \"{to}\" did not complete"));
        }
        self.delete(from)
    }

    fn dir_exists(&self, rel: &str) -> bool {
        match self.list_page(&self.dir_prefix(rel), false, None, Some("1")) {
            Ok(l) => rel.trim_matches('/').is_empty() || !l.objects.is_empty() || !l.prefixes.is_empty(),
            Err(_) => false,
        }
    }

    fn remove_empty_dir(&self, _rel: &str) -> Result<bool, String> {
        Ok(false)
    }

    fn list_dirs(&self, rel: &str) -> Result<Vec<String>, String> {
        let prefix = self.dir_prefix(rel);
        let mut out = vec![];
        let mut token: Option<String> = None;
        loop {
            let page = self.list_page(&prefix, true, token.as_deref(), None)?;
            for p in page.prefixes {
                let name = p.strip_prefix(&prefix).unwrap_or(&p).trim_end_matches('/');
                if !name.is_empty() && !name.contains('/') && !is_internal(name) {
                    out.push(name.to_string());
                }
            }
            match page.next {
                Some(t) => token = Some(t),
                None => break,
            }
        }
        out.sort_by_key(|s| s.to_lowercase());
        out.dedup();
        Ok(out)
    }

    /// Puts a zero-byte "folder marker" object (`key/`), as the AWS console does, so a new empty
    /// folder shows up in the folder browser. `walk` ignores markers.
    fn create_dir(&self, rel: &str) -> Result<(), String> {
        let prefix = self.dir_prefix(rel);
        if prefix.is_empty() {
            return Ok(());
        }
        self.send("PUT", Some(&prefix), &[], &[], Body::Empty).map(|_| ()).map_err(|e| self.explain(e, &format!("creating folder \"{rel}\"")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The "GET Object" example of the AWS SigV4 documentation (Signature Calculations for the
    /// Authorization Header: Transferring Payload in a Single Chunk).
    #[test]
    fn sigv4_get_object_example() {
        let headers = vec![
            ("Host".to_string(), "examplebucket.s3.amazonaws.com".to_string()),
            ("Range".to_string(), "bytes=0-9".to_string()),
            ("x-amz-content-sha256".to_string(), EMPTY_SHA256.to_string()),
            ("x-amz-date".to_string(), "20130524T000000Z".to_string()),
        ];
        let a = authorization(
            "AKIAIOSFODNN7EXAMPLE",
            "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY",
            "us-east-1",
            "GET",
            "/test.txt",
            "",
            &headers,
            EMPTY_SHA256,
            "20130524T000000Z",
        );
        assert_eq!(
            a,
            "AWS4-HMAC-SHA256 Credential=AKIAIOSFODNN7EXAMPLE/20130524/us-east-1/s3/aws4_request, \
             SignedHeaders=host;range;x-amz-content-sha256;x-amz-date, \
             Signature=f0e8bdb87c964420e857bd35b5d6ed310bd44f0170aba48dd91039c6036bdb41"
        );
    }

    /// The "GET Bucket (List Objects)" example from the same page: checks query canonicalisation.
    #[test]
    fn sigv4_list_objects_example() {
        let q = canonical_query(&[("prefix", "J"), ("max-keys", "2")]);
        assert_eq!(q, "max-keys=2&prefix=J");
        let headers = vec![
            ("host".to_string(), "examplebucket.s3.amazonaws.com".to_string()),
            ("x-amz-content-sha256".to_string(), EMPTY_SHA256.to_string()),
            ("x-amz-date".to_string(), "20130524T000000Z".to_string()),
        ];
        let a = authorization("AKIAIOSFODNN7EXAMPLE", "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY", "us-east-1", "GET", "/", &q, &headers, EMPTY_SHA256, "20130524T000000Z");
        assert!(a.ends_with("Signature=34b48302e7b5fa45bde8084f4b7868a86f0a534bc59db6670ed5711ef69dc6f7"), "{a}");
    }

    #[test]
    fn s3_encoding_and_addressing() {
        assert_eq!(encode_key("a b/Naïve #1 100%+x~y.txt"), "a%20b/Na%C3%AFve%20%231%20100%25%2Bx~y.txt");
        assert_eq!(canonical_query(&[("uploads", "")]), "uploads=");
        assert_eq!(canonical_query(&[("prefix", "a b/"), ("continuation-token", "1/x+y=")]), "continuation-token=1%2Fx%2By%3D&prefix=a%20b%2F");
        let mut c = Connection { name: "Cloud".into(), kind: "s3".into(), username: "AK".into(), ..Default::default() };
        c.options.insert("bucket".into(), "my-bucket".into());
        let s = Secret { secret_key: "SK".into(), ..Default::default() };
        let st = S3::new(&c, &s, "/Backups/PC/").unwrap();
        assert_eq!(st.host, "s3.us-east-1.amazonaws.com");
        assert!(!st.path_style);
        assert_eq!(st.target(Some(&st.key("a b.txt"))), ("my-bucket.s3.us-east-1.amazonaws.com".into(), "/Backups/PC/a%20b.txt".into()));
        assert_eq!(st.dir_prefix(""), "Backups/PC/");
        assert_eq!(st.describe(), "Cloud (S3) /Backups/PC");
        c.host = "http://127.0.0.1:9000/".into();
        c.options.insert("region".into(), "eu-west-1".into());
        let st = S3::new(&c, &s, "").unwrap();
        assert!(st.path_style, "IP addresses need path-style URLs");
        assert_eq!(st.region, "eu-west-1");
        assert_eq!(st.target(None), ("127.0.0.1:9000".into(), "/my-bucket/".into()));
        assert_eq!(st.dir_prefix(""), "");
        c.options.remove("bucket");
        assert!(S3::new(&c, &s, "").is_err());
    }

    #[test]
    fn s3_parses_replies() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<ListBucketResult xmlns="http://s3.amazonaws.com/doc/2006-03-01/">
  <Name>bucket</Name><Prefix>Backups/</Prefix><KeyCount>3</KeyCount><MaxKeys>1000</MaxKeys>
  <IsTruncated>true</IsTruncated>
  <NextContinuationToken>1ueGcxLPRx1Tr/XYExHnhbYLgveDs2J/wm36Hy4vbOwM=</NextContinuationToken>
  <Contents><Key>Backups/a &amp; b.txt</Key><LastModified>2025-12-03T10:00:05.678Z</LastModified>
    <ETag>"d41d8cd98f00b204e9800998ecf8427e"</ETag><Size>1234</Size><StorageClass>STANDARD</StorageClass></Contents>
  <Contents><Key>Backups/sub/</Key><LastModified>2025-12-03T10:00:05.000Z</LastModified><Size>0</Size></Contents>
  <CommonPrefixes><Prefix>Backups/photos/</Prefix></CommonPrefixes>
</ListBucketResult>"#;
        let l = parse_listing(xml.as_bytes()).unwrap();
        assert_eq!(l.objects, vec![("Backups/a & b.txt".into(), 1234, 1_764_756_005_000_000_000), ("Backups/sub/".into(), 0, 1_764_756_005_000_000_000)]);
        assert_eq!(l.prefixes, vec!["Backups/photos/".to_string()]);
        assert_eq!(l.next.as_deref(), Some("1ueGcxLPRx1Tr/XYExHnhbYLgveDs2J/wm36Hy4vbOwM="));
        // HEAD's RFC 1123 date matches the listing's ISO date to the second.
        assert_eq!(parse_time("Wed, 03 Dec 2025 10:00:05 GMT"), l.objects[0].2);
        let e = parse_error(r#"<?xml version="1.0" encoding="UTF-8"?><Error><Code>AuthorizationHeaderMalformed</Code><Message>the region 'us-east-1' is wrong; expecting 'eu-west-2'</Message><Region>eu-west-2</Region><RequestId>X</RequestId></Error>"#);
        assert_eq!(e, ("AuthorizationHeaderMalformed".into(), "the region 'us-east-1' is wrong; expecting 'eu-west-2'".into(), "eu-west-2".into()));
    }

    #[test]
    fn s3_error_messages() {
        let mut c = Connection { name: "Cloud".into(), kind: "s3".into(), username: "AK".into(), ..Default::default() };
        c.options.insert("bucket".into(), "photos".into());
        let st = S3::new(&c, &Secret { secret_key: "TOPSECRET".into(), ..Default::default() }, "").unwrap();
        let err = |code: u16, body: &str| st.explain(Ok((code, body.to_string(), None)), "x");
        assert_eq!(err(403, "<Error><Code>SignatureDoesNotMatch</Code></Error>"), "Access denied: check the access key and secret");
        assert_eq!(err(404, "<Error><Code>NoSuchBucket</Code></Error>"), "Bucket \"photos\" not found");
        assert!(err(403, "<Error><Code>RequestTimeTooSkewed</Code></Error>").contains("clock"));
        assert!(err(400, "<Error><Code>AuthorizationHeaderMalformed</Code><Region>eu-west-2</Region></Error>").contains("\"eu-west-2\""));
        assert_eq!(err(403, ""), "Access denied: check the access key and secret");
        assert!(!err(500, "<Error><Code>InternalError</Code><Message>oops</Message></Error>").contains("TOPSECRET"));
    }

    /// `SKINK_TEST_S3="endpoint|region|bucket|key|secret"` runs the store against a real service
    /// (path-style addressing). The bucket must exist.
    #[test]
    fn s3_live() {
        let Ok(cfg) = std::env::var("SKINK_TEST_S3") else { return };
        let p: Vec<&str> = cfg.splitn(5, '|').collect();
        let mut c = Connection { name: "Cloud".into(), kind: "s3".into(), host: p[0].into(), username: p[3].into(), ..Default::default() };
        c.options.insert("region".into(), p[1].into());
        c.options.insert("bucket".into(), p[2].into());
        c.options.insert("path_style".into(), "1".into());
        let s = Secret { secret_key: p[4].into(), ..Default::default() };
        let dir = format!("skink test {}", crate::engine::util::now_ms());

        let bad = Secret { secret_key: "wrong-secret".into(), ..Default::default() };
        let denied = open(&c, &bad, &dir).unwrap().check_root().unwrap_err();
        assert!(denied.starts_with("Access denied") && !denied.contains("wrong-secret"), "{denied}");
        let mut nb = c.clone();
        nb.options.insert("bucket".into(), "no-such-bucket-skink".into());
        let missing = open(&nb, &s, "").unwrap().check_root().unwrap_err();
        assert_eq!(missing, "Bucket \"no-such-bucket-skink\" not found");

        // > 64 MB: multipart upload with the real threshold and part size.
        let a = open(&c, &s, &format!("{dir}/a")).unwrap();
        assert_eq!(a.describe(), format!("Cloud (S3) /{dir}/a"));
        super::super::webdav::live_tests::exercise(&*a, MULTIPART_THRESHOLD + 6 * 1024 * 1024 + 123, false);
        // Small parts too, so several of them (and an uneven last one) are exercised quickly.
        let mut small = S3::new(&c, &s, &format!("{dir}/c")).unwrap();
        small.multipart_threshold = 5 * 1024 * 1024;
        small.part_size = 5 * 1024 * 1024;
        let size = 12 * 1024 * 1024 + 7;
        let src = || super::super::webdav::live_tests::Gen { left: size, x: 42 };
        let m = small.write("m.bin", &mut src(), size, 0).unwrap();
        assert_eq!(small.stat("m.bin").unwrap(), Some(m));
        let mut h = blake3::Hasher::new();
        std::io::copy(&mut src(), &mut h).unwrap();
        assert_eq!(super::super::hash(&small, "m.bin", &AtomicBool::new(false), None).unwrap(), h.finalize().to_hex().to_string());
        // A failed multipart upload is aborted and leaves nothing behind.
        assert!(small.write("short.bin", &mut super::super::webdav::live_tests::Gen { left: 6 * 1024 * 1024, x: 1 }, size, 0).is_err());
        assert!(small.stat("short.bin").unwrap().is_none());

        // Listings two keys at a time: walk, list_dirs and the engine run all page.
        let mut paged = S3::new(&c, &s, &format!("{dir}/p")).unwrap();
        paged.page_size = Some("2".into());
        super::super::webdav::live_tests::exercise(&paged, 1024 * 1024, false);
        let mut paged = S3::new(&c, &s, &format!("{dir}/b")).unwrap();
        paged.page_size = Some("2".into());
        super::super::webdav::live_tests::engine_round_trip(&paged);

        // Clean up everything under the test prefix.
        let top = S3::new(&c, &s, &dir).unwrap();
        let mut keys = vec![];
        let mut token = None;
        loop {
            let page = top.list_page(&top.dir_prefix(""), false, token.as_deref(), None).unwrap();
            keys.extend(page.objects.into_iter().map(|o| o.0));
            match page.next {
                Some(t) => token = Some(t),
                None => break,
            }
        }
        for k in keys {
            top.send("DELETE", Some(&k), &[], &[], Body::Empty).unwrap();
        }
    }
}

/// Text of an XML text or entity-reference event (quick-xml reports `&amp;` etc. separately).
pub fn xml_text(ev: &quick_xml::events::Event, out: &mut String) -> Result<(), String> {
    use quick_xml::events::Event;
    let bad = |e: &dyn std::fmt::Display| format!("unreadable reply from the server ({e})");
    match ev {
        Event::Text(t) => out.push_str(t),
        Event::CData(t) => out.push_str(t),
        Event::GeneralRef(r) => {
            if let Some(c) = r.resolve_char_ref().map_err(|e| bad(&e))? {
                out.push(c);
            } else {
                let name: &str = r;
                let s = quick_xml::escape::resolve_predefined_entity(name).ok_or_else(|| bad(&format!("unknown entity &{name};")))?;
                out.push_str(s);
            }
        }
        _ => {}
    }
    Ok(())
}
