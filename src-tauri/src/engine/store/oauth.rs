//! OAuth 2 sign-in for Google Drive, Dropbox and OneDrive, plus the authenticated HTTP session the
//! three stores share.
//!
//! Sign-in uses the Authorization Code flow with PKCE (S256) and a loopback redirect: Skink Sync
//! listens on `127.0.0.1`, opens the provider's page in the browser, and the provider sends the
//! browser back to `http://127.0.0.1:<port>/?code=...&state=...`.
//!
//! - Google and Microsoft accept any loopback port for desktop (public) clients, so an ephemeral
//!   port is used.
//! - Dropbox only accepts redirect URIs registered exactly, so it uses the fixed port
//!   [`DROPBOX_PORT`]: register `http://127.0.0.1:53682/` in the Dropbox App Console.
//!
//! Client ids are baked in at build time and never committed to the repo:
//! `SKINK_GDRIVE_CLIENT_ID`, `SKINK_GDRIVE_CLIENT_SECRET` (Google's "desktop app" secret is not
//! confidential, but Google requires it in token requests), `SKINK_DROPBOX_APP_KEY`,
//! `SKINK_ONEDRIVE_CLIENT_ID`.
//!
//! The refresh token is kept in the system keychain; access tokens live only in memory (cached
//! with their expiry, refreshed two minutes early). Microsoft rotates refresh tokens on every
//! refresh, so a new one is written back to the keychain whenever the provider returns one.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use percent_encoding::{percent_decode_str, utf8_percent_encode, AsciiSet, NON_ALPHANUMERIC};
use serde_json::Value;
use sha2::{Digest, Sha256};

use super::secrets;
use crate::engine::util::CANCELLED;

/// Result of a successful sign-in.
#[derive(Debug, Clone, Default)]
pub struct SignedIn {
    /// Long-lived refresh token, stored in the keychain.
    pub refresh_token: String,
    /// Account label to show the user, e.g. an email address.
    pub account: String,
}

/// Fixed loopback port for Dropbox (its redirect URIs must match exactly).
pub const DROPBOX_PORT: u16 = 53682;
/// Refresh access tokens this long before they expire.
const REFRESH_EARLY: Duration = Duration::from_secs(120);
/// Longest wait honoured from a `Retry-After` header.
const RETRY_CAP_SECS: u64 = 60;
/// Retries after "too many requests" / "service unavailable".
const MAX_RETRIES: u32 = 4;
const UA: &str = concat!("SkinkSync/", env!("CARGO_PKG_VERSION"));

/// Characters left alone when percent-encoding query values and path segments (RFC 3986
/// "unreserved").
pub(crate) const COMPONENT: &AsciiSet = &NON_ALPHANUMERIC.remove(b'-').remove(b'.').remove(b'_').remove(b'~');

pub(crate) fn enc(s: &str) -> String {
    utf8_percent_encode(s, COMPONENT).to_string()
}

// ---------------------------------------------------------------------------------------------
// Providers
// ---------------------------------------------------------------------------------------------

/// Endpoints and app registration of one service.
#[derive(Clone, Debug)]
pub(crate) struct Provider {
    /// "Google Drive", "Dropbox", "OneDrive".
    pub label: &'static str,
    pub client_id: String,
    /// Only Google uses one (non-confidential for desktop apps).
    pub client_secret: String,
    pub auth_url: String,
    pub token_url: String,
    /// Where the account's email / name is read after sign-in.
    pub account_url: String,
    /// Dropbox's account endpoint is a POST.
    pub account_post: bool,
    pub scopes: &'static str,
    /// Extra authorisation parameters.
    pub extra: &'static [(&'static str, &'static str)],
    /// Send `scope` when refreshing (Microsoft).
    pub scope_on_refresh: bool,
    /// Loopback port, 0 = any free port.
    pub port: u16,
}

fn build_id(v: Option<&'static str>) -> String {
    v.unwrap_or("").trim().to_string()
}

/// The provider for a connection kind, or a clear error if this build has no app registration.
pub(crate) fn provider(kind: &str) -> Result<Provider, String> {
    let (id, secret) = match kind {
        "gdrive" => (build_id(option_env!("SKINK_GDRIVE_CLIENT_ID")), build_id(option_env!("SKINK_GDRIVE_CLIENT_SECRET"))),
        "dropbox" => (build_id(option_env!("SKINK_DROPBOX_APP_KEY")), String::new()),
        "onedrive" => (build_id(option_env!("SKINK_ONEDRIVE_CLIENT_ID")), String::new()),
        k => return Err(format!("Sign-in is not available for \"{k}\" connections")),
    };
    let mut p = provider_with(kind, id, secret);
    if p.client_id.is_empty() || (kind == "gdrive" && p.client_secret.is_empty()) {
        return Err(format!("{} sign-in is not set up in this build yet", p.label));
    }
    p.client_secret = p.client_secret.trim().to_string();
    Ok(p)
}

fn provider_with(kind: &str, client_id: String, client_secret: String) -> Provider {
    match kind {
        "gdrive" => Provider {
            label: "Google Drive",
            client_id,
            client_secret,
            auth_url: "https://accounts.google.com/o/oauth2/v2/auth".into(),
            token_url: "https://oauth2.googleapis.com/token".into(),
            account_url: "https://openidconnect.googleapis.com/v1/userinfo".into(),
            account_post: false,
            scopes: "https://www.googleapis.com/auth/drive openid email",
            extra: &[("access_type", "offline"), ("prompt", "consent")],
            scope_on_refresh: false,
            port: 0,
        },
        "dropbox" => Provider {
            label: "Dropbox",
            client_id,
            client_secret,
            auth_url: "https://www.dropbox.com/oauth2/authorize".into(),
            token_url: "https://api.dropboxapi.com/oauth2/token".into(),
            account_url: "https://api.dropboxapi.com/2/users/get_current_account".into(),
            account_post: true,
            scopes: "files.metadata.read files.content.read files.content.write account_info.read",
            extra: &[("token_access_type", "offline")],
            scope_on_refresh: false,
            port: DROPBOX_PORT,
        },
        _ => Provider {
            label: "OneDrive",
            client_id,
            client_secret,
            auth_url: "https://login.microsoftonline.com/common/oauth2/v2.0/authorize".into(),
            token_url: "https://login.microsoftonline.com/common/oauth2/v2.0/token".into(),
            account_url: "https://graph.microsoft.com/v1.0/me?$select=mail,userPrincipalName,displayName".into(),
            account_post: false,
            scopes: "Files.ReadWrite.All offline_access User.Read",
            extra: &[],
            scope_on_refresh: true,
            port: 0,
        },
    }
}

/// A provider whose endpoints all point at a test server.
#[cfg(test)]
pub(crate) fn test_provider(kind: &str, base: &str) -> Provider {
    let mut p = provider_with(kind, "test-client".into(), if kind == "gdrive" { "test-secret".into() } else { String::new() });
    p.auth_url = format!("{base}/authorize");
    p.token_url = format!("{base}/token");
    p.account_url = format!("{base}/account");
    p.port = 0;
    p
}

// ---------------------------------------------------------------------------------------------
// PKCE and the authorisation URL
// ---------------------------------------------------------------------------------------------

fn random_b64(n: usize) -> Result<String, String> {
    let mut b = vec![0u8; n];
    getrandom::getrandom(&mut b).map_err(|e| format!("Couldn't generate a random sign-in code ({e})"))?;
    Ok(URL_SAFE_NO_PAD.encode(b))
}

/// `BASE64URL(SHA256(verifier))` (RFC 7636 §4.2).
pub(crate) fn pkce_challenge(verifier: &str) -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()))
}

pub(crate) fn auth_url(p: &Provider, redirect: &str, state: &str, challenge: &str) -> String {
    let mut params: Vec<(&str, &str)> = vec![
        ("client_id", &p.client_id),
        ("response_type", "code"),
        ("redirect_uri", redirect),
        ("scope", p.scopes),
        ("state", state),
        ("code_challenge", challenge),
        ("code_challenge_method", "S256"),
    ];
    params.extend_from_slice(p.extra);
    let q: Vec<String> = params.iter().map(|(k, v)| format!("{k}={}", enc(v))).collect();
    format!("{}?{}", p.auth_url, q.join("&"))
}

// ---------------------------------------------------------------------------------------------
// Sign-in
// ---------------------------------------------------------------------------------------------

/// Run the browser sign-in for `kind` ("gdrive" | "dropbox" | "onedrive"). `open_browser` opens a
/// URL in the user's browser. Blocks until the user finishes, `cancel` is set, or 5 minutes pass.
// Called by the app's Settings → Connections (wired up separately).
#[allow(dead_code)]
pub fn sign_in(kind: &str, open_browser: &dyn Fn(&str) -> Result<(), String>, cancel: &AtomicBool) -> Result<SignedIn, String> {
    let p = provider(kind)?;
    sign_in_with(&p, open_browser, cancel, Duration::from_secs(5 * 60))
}

fn sign_in_with(p: &Provider, open_browser: &dyn Fn(&str) -> Result<(), String>, cancel: &AtomicBool, timeout: Duration) -> Result<SignedIn, String> {
    let listener = TcpListener::bind(("127.0.0.1", p.port)).map_err(|e| {
        if p.port != 0 {
            format!("Couldn't start the {} sign-in: port {} on this computer is in use by another app ({e}). Close it and try again.", p.label, p.port)
        } else {
            format!("Couldn't start the {} sign-in ({e})", p.label)
        }
    })?;
    let port = listener.local_addr().map_err(|e| e.to_string())?.port();
    let redirect = format!("http://127.0.0.1:{port}/");
    let verifier = random_b64(32)?;
    let state = random_b64(16)?;
    let url = auth_url(p, &redirect, &state, &pkce_challenge(&verifier));
    open_browser(&url)?;
    let code = wait_for_code(&listener, &state, cancel, Instant::now() + timeout, p.label)?;
    drop(listener);

    let agent = agent();
    let mut form: Vec<(&str, &str)> = vec![
        ("grant_type", "authorization_code"),
        ("code", &code),
        ("redirect_uri", &redirect),
        ("client_id", &p.client_id),
        ("code_verifier", &verifier),
    ];
    if !p.client_secret.is_empty() {
        form.push(("client_secret", &p.client_secret));
    }
    let tok = token_request(&agent, p, &form).map_err(|f| match f {
        Fail::Auth(_) => format!("{} didn't accept the sign-in. Please try again.", p.label),
        f => message(p.label, &f, "the sign-in"),
    })?;
    let refresh_token = tok["refresh_token"].as_str().unwrap_or("").to_string();
    if refresh_token.is_empty() {
        return Err(format!("{} didn't grant lasting access. Please try again.", p.label));
    }
    let access = tok["access_token"].as_str().unwrap_or("");
    let account = fetch_account(&agent, p, access).unwrap_or_else(|| format!("{} account", p.label));
    Ok(SignedIn { refresh_token, account })
}

fn page(title: &str, text: &str) -> String {
    format!(
        "<!DOCTYPE html><html lang=\"en\"><head><meta charset=\"utf-8\"><title>Skink Sync</title></head>\
<body style=\"margin:0;font-family:'Segoe UI',system-ui,sans-serif;background:#f7f2e8;color:#0a1013;display:flex;\
align-items:center;justify-content:center;height:100vh\"><div style=\"background:#fff;border-radius:16px;\
padding:32px 40px;box-shadow:0 6px 24px rgba(0,0,0,.08);max-width:420px;text-align:center\">\
<h1 style=\"font-weight:800;letter-spacing:-.04em;margin:0 0 8px\">{title}</h1><p style=\"color:#6b665f;margin:0\">{text}</p>\
</div></body></html>"
    )
}

fn reply(s: &mut TcpStream, status: &str, body: &str) {
    let _ = write!(
        s,
        "HTTP/1.1 {status}\r\ncontent-type: text/html; charset=utf-8\r\ncontent-length: {}\r\nconnection: close\r\ncache-control: no-store\r\n\r\n{body}",
        body.len()
    );
    let _ = s.flush();
}

fn decode(v: &str) -> String {
    percent_decode_str(&v.replace('+', " ")).decode_utf8_lossy().into_owned()
}

fn query_pairs(q: &str) -> HashMap<String, String> {
    q.split('&')
        .filter(|kv| !kv.is_empty())
        .map(|kv| {
            let (k, v) = kv.split_once('=').unwrap_or((kv, ""));
            (decode(k), decode(v))
        })
        .collect()
}

/// Accept requests on the loopback listener until the provider's redirect arrives.
fn wait_for_code(listener: &TcpListener, state: &str, cancel: &AtomicBool, deadline: Instant, label: &str) -> Result<String, String> {
    listener.set_nonblocking(true).map_err(|e| e.to_string())?;
    loop {
        if cancel.load(Ordering::Relaxed) {
            return Err(CANCELLED.into());
        }
        if Instant::now() > deadline {
            return Err("Sign-in timed out after 5 minutes. Please try again.".into());
        }
        let mut s = match listener.accept() {
            Ok((s, _)) => s,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(100));
                continue;
            }
            Err(e) => return Err(format!("Sign-in failed ({e})")),
        };
        // Accepted sockets can inherit non-blocking mode (Windows).
        let _ = s.set_nonblocking(false);
        let _ = s.set_read_timeout(Some(Duration::from_secs(10)));
        let mut line = String::new();
        {
            let mut r = BufReader::new(&mut s);
            if r.read_line(&mut line).is_err() {
                continue;
            }
            loop {
                let mut h = String::new();
                match r.read_line(&mut h) {
                    Ok(0) | Err(_) => break,
                    Ok(_) if h.trim().is_empty() => break,
                    Ok(_) => {}
                }
            }
        }
        let target = line.split_whitespace().nth(1).unwrap_or("");
        let (path, query) = target.split_once('?').unwrap_or((target, ""));
        if path != "/" {
            reply(&mut s, "404 Not Found", "");
            continue;
        }
        let q = query_pairs(query);
        if let Some(err) = q.get("error") {
            reply(&mut s, "200 OK", &page("Sign-in not completed", "You can close this tab and return to Skink Sync."));
            return Err(if err == "access_denied" {
                format!("{label} sign-in was cancelled in the browser.")
            } else {
                format!("{label} sign-in failed ({err}).")
            });
        }
        let Some(code) = q.get("code").filter(|c| !c.is_empty()) else {
            reply(&mut s, "200 OK", &page("Waiting for sign-in", "Finish signing in in the other tab."));
            continue;
        };
        if q.get("state").map(String::as_str) != Some(state) {
            reply(&mut s, "400 Bad Request", &page("Sign-in not completed", "This reply didn't match the sign-in Skink Sync started. Please try again from Skink Sync."));
            return Err("The sign-in reply didn't match this request. Please try again.".into());
        }
        reply(&mut s, "200 OK", &page("You're signed in", "You can close this tab and return to Skink Sync."));
        return Ok(code.clone());
    }
}

fn fetch_account(agent: &ureq::Agent, p: &Provider, access: &str) -> Option<String> {
    let rq = if p.account_post { agent.post(&p.account_url) } else { agent.get(&p.account_url) };
    let v: Value = rq.set("Authorization", &format!("Bearer {access}")).call().ok()?.into_json().ok()?;
    let found = [v["email"].as_str(), v["mail"].as_str(), v["userPrincipalName"].as_str(), v["name"]["display_name"].as_str(), v["displayName"].as_str()]
        .into_iter()
        .flatten()
        .find(|s| !s.trim().is_empty())
        .map(str::to_string);
    found
}

// ---------------------------------------------------------------------------------------------
// HTTP
// ---------------------------------------------------------------------------------------------

/// The agent all cloud requests use. No overall timeout (large downloads take long), but
/// connecting and each read/write must make progress.
pub(crate) fn agent() -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(20))
        .timeout_read(Duration::from_secs(120))
        .timeout_write(Duration::from_secs(120))
        .user_agent(UA)
        .build()
}

/// Why a request failed.
#[derive(Debug)]
pub(crate) enum Fail {
    /// The service answered with an error status (body kept for the message).
    Status(u16, String),
    /// The service could not be reached.
    Net(String),
    /// The sign-in is no longer valid (refresh token refused): the user must sign in again.
    Auth(String),
}

impl Fail {
    pub fn code(&self) -> u16 {
        match self {
            Fail::Status(c, _) => *c,
            _ => 0,
        }
    }
    pub fn body(&self) -> &str {
        match self {
            Fail::Status(_, b) => b,
            _ => "",
        }
    }
    /// Errors that are about the whole connection rather than one item.
    pub fn is_fatal(&self) -> bool {
        matches!(self, Fail::Net(_) | Fail::Auth(_)) || matches!(self.code(), 401 | 429 | 503)
    }
}

/// The service's own error text, short.
fn provider_message(body: &str) -> String {
    let v: Value = serde_json::from_str(body).unwrap_or(Value::Null);
    let m = v["error"]["message"]
        .as_str()
        .or_else(|| v["error_summary"].as_str())
        .or_else(|| v["error_description"].as_str())
        .or_else(|| v["error"].as_str())
        .unwrap_or("")
        .trim();
    m.chars().take(200).collect()
}

/// A message for the user. `what` names the item, e.g. `"docs/a.txt"` (already quoted).
pub(crate) fn message(label: &str, f: &Fail, what: &str) -> String {
    match f {
        Fail::Auth(m) => m.clone(),
        Fail::Net(e) => format!("Couldn't reach {label}. Check your internet connection. ({e})"),
        Fail::Status(code, body) => {
            let b = body.as_str();
            let detail = provider_message(b);
            let detail = if detail.is_empty() { String::new() } else { format!(" ({detail})") };
            if *code == 507 || b.contains("storageQuotaExceeded") || b.contains("insufficient_space") || b.contains("quotaLimitReached") {
                format!("Your {label} is full. Free up space or add storage, then try again.")
            } else if *code == 401 {
                expired(label)
            } else if *code == 404 || (*code == 409 && b.contains("not_found")) {
                format!("{what} not found in your {label}")
            } else if *code == 429 || *code == 503 {
                format!("{label} is busy right now. Skink Sync will try again later.")
            } else if *code == 403 {
                format!("{label} refused access to {what}{detail}")
            } else {
                format!("{label} couldn't handle {what}: error {code}{detail}")
            }
        }
    }
}

/// A transport error without its URL: some URLs (OneDrive upload sessions) carry a temporary
/// credential, which must never end up in a message.
fn net_error(e: ureq::Error) -> String {
    match e {
        ureq::Error::Transport(t) => {
            let mut s = t.kind().to_string();
            if let Some(m) = t.message() {
                s.push_str(": ");
                s.push_str(m);
            }
            if let Some(src) = std::error::Error::source(&t) {
                s.push_str(&format!(" ({src})"));
            }
            s
        }
        ureq::Error::Status(code, _) => format!("HTTP {code}"),
    }
}

pub(crate) fn expired(label: &str) -> String {
    format!("Your {label} sign-in has expired — sign in again in Settings → Connections")
}

pub(crate) enum Body<'a> {
    Empty,
    Json(&'a Value),
    Bytes(&'a [u8]),
}

/// One request; kept so it can be sent again after a token refresh or a rate-limit wait.
pub(crate) struct Req<'a> {
    method: &'a str,
    url: String,
    query: Vec<(&'a str, String)>,
    headers: Vec<(&'a str, String)>,
    body: Body<'a>,
    auth: bool,
}

impl<'a> Req<'a> {
    pub fn new(method: &'a str, url: impl Into<String>) -> Self {
        Req { method, url: url.into(), query: vec![], headers: vec![], body: Body::Empty, auth: true }
    }
    pub fn q(mut self, k: &'a str, v: impl Into<String>) -> Self {
        self.query.push((k, v.into()));
        self
    }
    pub fn h(mut self, k: &'a str, v: impl Into<String>) -> Self {
        self.headers.push((k, v.into()));
        self
    }
    pub fn json(mut self, v: &'a Value) -> Self {
        self.body = Body::Json(v);
        self
    }
    pub fn bytes(mut self, b: &'a [u8]) -> Self {
        self.body = Body::Bytes(b);
        self
    }
    /// Pre-authenticated URLs (OneDrive upload sessions) must not get the Authorization header.
    pub fn no_auth(mut self) -> Self {
        self.auth = false;
        self
    }
}

struct Tokens {
    refresh: String,
    access: Option<(String, Instant)>,
}

/// Access tokens shared by every store opened on the same sign-in (stores are opened often, e.g.
/// once per job run), keyed by token endpoint + refresh token.
static SHARED: Mutex<Option<HashMap<String, (String, Instant)>>> = Mutex::new(None);

/// An authenticated connection to one service: refreshes the access token as needed, retries
/// after rate limiting and once after a 401. Thread-safe.
pub(crate) struct Session {
    agent: ureq::Agent,
    pub p: Provider,
    conn_id: String,
    tokens: Mutex<Tokens>,
}

impl Session {
    pub fn new(p: Provider, conn_id: &str, refresh_token: &str) -> Result<Self, String> {
        if refresh_token.trim().is_empty() {
            return Err(format!("This {} connection isn't signed in. Sign in again in Settings → Connections", p.label));
        }
        Ok(Session {
            agent: agent(),
            p,
            conn_id: conn_id.to_string(),
            tokens: Mutex::new(Tokens { refresh: refresh_token.trim().to_string(), access: None }),
        })
    }

    pub fn label(&self) -> &'static str {
        self.p.label
    }

    fn shared_key(&self, refresh: &str) -> String {
        format!("{}\n{}", self.p.token_url, refresh)
    }

    /// A valid access token (refreshing it when it is missing or about to expire).
    pub fn access_token(&self) -> Result<String, Fail> {
        let mut t = self.tokens.lock().unwrap();
        let now = Instant::now();
        if let Some((a, exp)) = &t.access {
            if *exp > now + REFRESH_EARLY {
                return Ok(a.clone());
            }
        }
        let key = self.shared_key(&t.refresh);
        if let Some((a, exp)) = SHARED.lock().unwrap().as_ref().and_then(|m| m.get(&key)).cloned() {
            if exp > now + REFRESH_EARLY {
                t.access = Some((a.clone(), exp));
                return Ok(a);
            }
        }
        let mut form: Vec<(&str, &str)> = vec![("grant_type", "refresh_token"), ("refresh_token", &t.refresh), ("client_id", &self.p.client_id)];
        if !self.p.client_secret.is_empty() {
            form.push(("client_secret", &self.p.client_secret));
        }
        if self.p.scope_on_refresh {
            form.push(("scope", self.p.scopes));
        }
        let v = token_request(&self.agent, &self.p, &form)?;
        let access = v["access_token"].as_str().unwrap_or("").to_string();
        if access.is_empty() {
            return Err(Fail::Net(format!("{} sent an unexpected sign-in reply", self.p.label)));
        }
        let exp = now + Duration::from_secs(v["expires_in"].as_u64().unwrap_or(3600));
        if let Some(new) = v["refresh_token"].as_str().filter(|r| !r.is_empty() && *r != t.refresh) {
            // Rotated (Microsoft does this on every refresh): keep the new one.
            t.refresh = new.to_string();
            if !self.conn_id.is_empty() {
                let mut s = secrets::load(&self.conn_id);
                s.refresh_token = new.to_string();
                let _ = secrets::save(&self.conn_id, &s);
            }
        }
        let mut shared = SHARED.lock().unwrap();
        let m = shared.get_or_insert_with(HashMap::new);
        m.retain(|_, (_, e)| *e > now);
        m.insert(key, (access.clone(), exp));
        m.insert(self.shared_key(&t.refresh), (access.clone(), exp));
        t.access = Some((access.clone(), exp));
        Ok(access)
    }

    /// Forget an access token the service refused.
    fn invalidate(&self, token: &str) {
        let mut t = self.tokens.lock().unwrap();
        if t.access.as_ref().is_some_and(|(a, _)| a == token) {
            t.access = None;
        }
        if let Some(m) = SHARED.lock().unwrap().as_mut() {
            m.retain(|_, (a, _)| a != token);
        }
    }

    /// Send a request; on success the response (status < 400, so also 3xx like Google's 308).
    pub fn send(&self, r: &Req) -> Result<ureq::Response, Fail> {
        let mut refreshed = false;
        let mut tries = 0;
        loop {
            let mut rq = self.agent.request(r.method, &r.url);
            for (k, v) in &r.query {
                rq = rq.query(k, v);
            }
            for (k, v) in &r.headers {
                rq = rq.set(k, v);
            }
            let token = if r.auth { Some(self.access_token()?) } else { None };
            if let Some(t) = &token {
                rq = rq.set("Authorization", &format!("Bearer {t}"));
            }
            let res = match r.body {
                Body::Empty => rq.call(),
                Body::Json(v) => rq.send_json(v),
                Body::Bytes(b) => rq.send_bytes(b),
            };
            match res {
                Ok(resp) => return Ok(resp),
                Err(ureq::Error::Status(code, resp)) => {
                    let retry_after = resp.header("retry-after").and_then(|v| v.trim().parse::<u64>().ok());
                    let body = resp.into_string().unwrap_or_default();
                    if code == 401 && !refreshed {
                        if let Some(t) = &token {
                            self.invalidate(t);
                            refreshed = true;
                            continue;
                        }
                    }
                    let busy = code == 429 || code == 503 || (code == 403 && (body.contains("rateLimitExceeded") || body.contains("userRateLimitExceeded")));
                    if busy && tries < MAX_RETRIES {
                        tries += 1;
                        let wait = retry_after.unwrap_or(1 << tries).min(RETRY_CAP_SECS);
                        std::thread::sleep(Duration::from_secs(wait));
                        continue;
                    }
                    if code == 401 {
                        return Err(Fail::Auth(expired(self.p.label)));
                    }
                    return Err(Fail::Status(code, body));
                }
                Err(e) => return Err(Fail::Net(net_error(e))),
            }
        }
    }

    /// Send and parse the JSON reply.
    pub fn json(&self, r: &Req) -> Result<Value, Fail> {
        let resp = self.send(r)?;
        resp.into_json().map_err(|e| Fail::Net(format!("unexpected reply from {} ({e})", self.p.label)))
    }
}

/// POST to the token endpoint. A refused grant becomes `Fail::Auth`.
fn token_request(agent: &ureq::Agent, p: &Provider, form: &[(&str, &str)]) -> Result<Value, Fail> {
    match agent.post(&p.token_url).set("Accept", "application/json").send_form(form) {
        Ok(r) => r.into_json().map_err(|e| Fail::Net(format!("unexpected sign-in reply from {} ({e})", p.label))),
        Err(ureq::Error::Status(code, r)) => {
            let body = r.into_string().unwrap_or_default();
            if matches!(code, 400 | 401) {
                Err(Fail::Auth(expired(p.label)))
            } else {
                // Keep only the provider's error text: never echo the request (it holds tokens).
                Err(Fail::Status(code, serde_json::json!({ "error_description": provider_message(&body) }).to_string()))
            }
        }
        Err(e) => Err(Fail::Net(net_error(e))),
    }
}

// ---------------------------------------------------------------------------------------------
// Helpers for the stores
// ---------------------------------------------------------------------------------------------

/// RFC 3339 time → nanoseconds since the epoch.
pub(crate) fn parse_time(s: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(s).ok()?.timestamp_nanos_opt()
}

/// Nanoseconds → RFC 3339 in UTC, to whole milliseconds or whole seconds.
pub(crate) fn fmt_time(nanos: i64, millis: bool) -> String {
    let secs = nanos.div_euclid(1_000_000_000);
    let ns = if millis { (nanos.rem_euclid(1_000_000_000) / 1_000_000 * 1_000_000) as u32 } else { 0 };
    let t = chrono::DateTime::<chrono::Utc>::from_timestamp(secs, ns).unwrap_or_default();
    t.to_rfc3339_opts(if millis { chrono::SecondsFormat::Millis } else { chrono::SecondsFormat::Secs }, true)
}

/// Read the next upload chunk (`want` bytes) from `src`.
pub(crate) fn read_chunk(src: &mut dyn Read, buf: &mut Vec<u8>, want: usize, done: u64, size: u64) -> Result<(), String> {
    buf.resize(want, 0);
    let n = crate::engine::util::read_full(&mut &mut *src, buf).map_err(|e| e.to_string())?;
    if n < want {
        return Err(format!("expected {size} bytes, got {}", done + n as u64));
    }
    Ok(())
}

/// After the last chunk: the source must be at its end.
pub(crate) fn check_end(src: &mut dyn Read, size: u64) -> Result<(), String> {
    let mut one = [0u8; 1];
    match crate::engine::util::read_full(&mut &mut *src, &mut one) {
        Ok(0) => Ok(()),
        Ok(_) => Err(format!("the file grew beyond {size} bytes while it was being uploaded")),
        Err(e) => Err(e.to_string()),
    }
}

// ---------------------------------------------------------------------------------------------
// A fake HTTP server for tests
// ---------------------------------------------------------------------------------------------

#[cfg(test)]
pub(crate) mod fake {
    use super::*;
    use std::sync::Arc;

    #[derive(Clone, Debug)]
    pub struct Req {
        pub method: String,
        pub path: String,
        pub query: String,
        pub headers: Vec<(String, String)>,
        pub body: Vec<u8>,
    }

    impl Req {
        pub fn header(&self, name: &str) -> Option<&str> {
            self.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
        }
        pub fn q(&self, k: &str) -> Option<String> {
            query_pairs(&self.query).remove(k)
        }
        pub fn json(&self) -> Value {
            serde_json::from_slice(&self.body).unwrap_or(Value::Null)
        }
        pub fn bearer(&self) -> &str {
            self.header("authorization").unwrap_or("")
        }
        pub fn is(&self, method: &str, path: &str) -> bool {
            self.method == method && self.path == path
        }
    }

    pub struct Resp {
        pub status: u16,
        pub headers: Vec<(String, String)>,
        pub body: Vec<u8>,
    }

    impl Resp {
        pub fn json(status: u16, v: Value) -> Resp {
            Resp { status, headers: vec![("content-type".into(), "application/json".into())], body: v.to_string().into_bytes() }
        }
        pub fn bytes(b: &[u8]) -> Resp {
            Resp { status: 200, headers: vec![("content-type".into(), "application/octet-stream".into())], body: b.to_vec() }
        }
        pub fn status(status: u16) -> Resp {
            Resp { status, headers: vec![], body: vec![] }
        }
        pub fn with(mut self, k: &str, v: &str) -> Resp {
            self.headers.push((k.into(), v.into()));
            self
        }
    }

    pub struct Server {
        pub url: String,
        pub log: Arc<Mutex<Vec<Req>>>,
    }

    impl Server {
        pub fn reqs(&self) -> Vec<Req> {
            self.log.lock().unwrap().clone()
        }
    }

    fn read_req(s: &TcpStream) -> Option<Req> {
        let mut r = BufReader::new(s);
        let mut line = String::new();
        r.read_line(&mut line).ok()?;
        let mut parts = line.split_whitespace();
        let method = parts.next()?.to_string();
        let target = parts.next()?.to_string();
        let mut headers = vec![];
        loop {
            let mut h = String::new();
            r.read_line(&mut h).ok()?;
            if h.trim().is_empty() {
                break;
            }
            if let Some((k, v)) = h.split_once(':') {
                headers.push((k.trim().to_ascii_lowercase(), v.trim().to_string()));
            }
        }
        let len: usize = headers.iter().find(|(k, _)| k == "content-length").and_then(|(_, v)| v.parse().ok()).unwrap_or(0);
        let mut body = vec![0; len];
        r.read_exact(&mut body).ok()?;
        let (path, query) = target.split_once('?').unwrap_or((&target, ""));
        Some(Req { method, path: decode(path), query: query.to_string(), headers, body })
    }

    /// Serve every request with `handler`, recording them.
    pub fn serve(handler: impl Fn(&Req, &str) -> Resp + Send + Sync + 'static) -> Server {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let log = Arc::new(Mutex::new(vec![]));
        let (log2, url2, handler) = (log.clone(), url.clone(), Arc::new(handler));
        std::thread::spawn(move || {
            for s in listener.incoming() {
                let Ok(mut s) = s else { continue };
                let (log, url, handler) = (log2.clone(), url2.clone(), handler.clone());
                std::thread::spawn(move || {
                    let Some(req) = read_req(&s) else { return };
                    log.lock().unwrap().push(req.clone());
                    let resp = handler(&req, &url);
                    let mut head = format!("HTTP/1.1 {} X\r\ncontent-length: {}\r\nconnection: close\r\n", resp.status, resp.body.len());
                    for (k, v) in &resp.headers {
                        head.push_str(&format!("{k}: {v}\r\n"));
                    }
                    head.push_str("\r\n");
                    let _ = s.write_all(head.as_bytes());
                    let _ = s.write_all(&resp.body);
                });
            }
        });
        Server { url, log }
    }

    /// Token endpoint behaviour shared by the store tests: hands out `at1`, `at2`, ... and, when
    /// `rotate` is set, a new refresh token each time.
    pub fn token(req: &Req, n: &std::sync::atomic::AtomicUsize, rotate: bool) -> Resp {
        let k = n.fetch_add(1, Ordering::SeqCst) + 1;
        let mut v = serde_json::json!({ "access_token": format!("at{k}"), "expires_in": 3600, "token_type": "Bearer" });
        if rotate {
            v["refresh_token"] = format!("rt{}", k + 1).into();
        }
        assert!(String::from_utf8_lossy(&req.body).contains("grant_type=refresh_token"));
        Resp::json(200, v)
    }
}

#[cfg(test)]
mod tests {
    use super::fake::{serve, Resp};
    use super::*;
    use serde_json::json;
    use std::sync::Arc;

    #[test]
    fn pkce_rfc7636_vector() {
        assert_eq!(pkce_challenge("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"), "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM");
        let v = random_b64(32).unwrap();
        assert_eq!(v.len(), 43);
        assert_ne!(v, random_b64(32).unwrap());
    }

    #[test]
    fn missing_client_ids() {
        // CI and dev builds have no ids unless set; the message must be clear either way.
        for kind in ["gdrive", "dropbox", "onedrive"] {
            if let Err(e) = provider(kind) {
                assert!(e.ends_with("sign-in is not set up in this build yet"), "{e}");
            }
        }
        assert!(provider("ftp").is_err());
    }

    #[test]
    fn authorisation_urls() {
        let g = test_provider("gdrive", "https://x");
        let u = auth_url(&g, "http://127.0.0.1:5000/", "st", "ch");
        assert!(u.starts_with("https://x/authorize?client_id=test-client&response_type=code&redirect_uri=http%3A%2F%2F127.0.0.1%3A5000%2F&"));
        assert!(u.contains("scope=https%3A%2F%2Fwww.googleapis.com%2Fauth%2Fdrive%20openid%20email"));
        assert!(u.contains("&state=st&code_challenge=ch&code_challenge_method=S256&access_type=offline&prompt=consent"));
        let d = provider_with("dropbox", "k".into(), String::new());
        assert_eq!(d.port, DROPBOX_PORT);
        let u = auth_url(&d, "http://127.0.0.1:53682/", "s", "c");
        assert!(u.starts_with("https://www.dropbox.com/oauth2/authorize?"));
        assert!(u.contains("token_access_type=offline"));
        assert!(u.contains("scope=files.metadata.read%20files.content.read%20files.content.write%20account_info.read"));
        let m = provider_with("onedrive", "k".into(), String::new());
        let u = auth_url(&m, "http://127.0.0.1:1/", "s", "c");
        assert!(u.starts_with("https://login.microsoftonline.com/common/oauth2/v2.0/authorize?"));
        assert!(u.contains("scope=Files.ReadWrite.All%20offline_access%20User.Read"));
    }

    /// Plays the browser: follows the authorisation URL straight back to the loopback redirect.
    fn browser(state_override: Option<&'static str>, error: Option<&'static str>) -> (impl Fn(&str) -> Result<(), String>, Arc<Mutex<String>>) {
        let page = Arc::new(Mutex::new(String::new()));
        let p2 = page.clone();
        let f = move |url: &str| -> Result<(), String> {
            let q = query_pairs(url.split_once('?').unwrap().1);
            let redirect = q["redirect_uri"].clone();
            let state = state_override.map(str::to_string).unwrap_or_else(|| q["state"].clone());
            assert_eq!(q["code_challenge_method"], "S256");
            let page = p2.clone();
            std::thread::spawn(move || {
                // A stray request first (browsers ask for the icon).
                let _ = ureq::get(&format!("{redirect}favicon.ico")).call();
                let target = match error {
                    Some(e) => format!("{redirect}?error={e}&state={state}"),
                    None => format!("{redirect}?code=the%2Fcode&state={}", enc(&state)),
                };
                let body = match ureq::get(&target).call() {
                    Ok(r) => r.into_string().unwrap(),
                    Err(ureq::Error::Status(_, r)) => r.into_string().unwrap(),
                    Err(e) => e.to_string(),
                };
                *page.lock().unwrap() = body;
            });
            Ok(())
        };
        (f, page)
    }

    #[test]
    fn sign_in_loopback_flow() {
        let srv = serve(|req, _| {
            if req.is("POST", "/token") {
                Resp::json(200, json!({ "access_token": "acc", "refresh_token": "ref", "expires_in": 3600 }))
            } else if req.is("GET", "/account") && req.bearer() == "Bearer acc" {
                Resp::json(200, json!({ "email": "kim@example.com" }))
            } else {
                Resp::status(404)
            }
        });
        let p = test_provider("gdrive", &srv.url);
        let (open, page) = browser(None, None);
        let r = sign_in_with(&p, &open, &AtomicBool::new(false), Duration::from_secs(20)).unwrap();
        assert_eq!(r.refresh_token, "ref");
        assert_eq!(r.account, "kim@example.com");
        // The browser got the friendly page.
        for _ in 0..50 {
            if !page.lock().unwrap().is_empty() {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(page.lock().unwrap().contains("You can close this tab and return to Skink Sync"));
        let reqs = srv.reqs();
        let tok = reqs.iter().find(|r| r.path == "/token").unwrap();
        let form = query_pairs(&String::from_utf8_lossy(&tok.body));
        assert_eq!(form["grant_type"], "authorization_code");
        assert_eq!(form["code"], "the/code");
        assert_eq!(form["client_id"], "test-client");
        assert_eq!(form["client_secret"], "test-secret");
        assert!(form["redirect_uri"].starts_with("http://127.0.0.1:"));
        assert_eq!(form["code_verifier"].len(), 43);
    }

    #[test]
    fn sign_in_rejects_wrong_state_and_errors() {
        let srv = serve(|_, _| Resp::json(200, json!({ "access_token": "a", "refresh_token": "r" })));
        let p = test_provider("onedrive", &srv.url);
        let (open, _) = browser(Some("forged"), None);
        let e = sign_in_with(&p, &open, &AtomicBool::new(false), Duration::from_secs(20)).unwrap_err();
        assert!(e.contains("didn't match"), "{e}");
        let (open, _) = browser(None, Some("access_denied"));
        let e = sign_in_with(&p, &open, &AtomicBool::new(false), Duration::from_secs(20)).unwrap_err();
        assert_eq!(e, "OneDrive sign-in was cancelled in the browser.");
        // No token request was made.
        assert!(srv.reqs().is_empty());
    }

    #[test]
    fn sign_in_cancel_and_timeout() {
        let p = test_provider("dropbox", "http://127.0.0.1:9");
        let cancel = Arc::new(AtomicBool::new(false));
        let c2 = cancel.clone();
        let started = Instant::now();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            c2.store(true, Ordering::Relaxed);
        });
        let e = sign_in_with(&p, &|_| Ok(()), &cancel, Duration::from_secs(30)).unwrap_err();
        assert_eq!(e, CANCELLED);
        assert!(started.elapsed() < Duration::from_secs(5));
        let e = sign_in_with(&p, &|_| Ok(()), &AtomicBool::new(false), Duration::from_millis(200)).unwrap_err();
        assert!(e.contains("timed out"), "{e}");
        // A browser that can't be opened stops the sign-in.
        let e = sign_in_with(&p, &|_| Err("no browser".into()), &AtomicBool::new(false), Duration::from_secs(5)).unwrap_err();
        assert_eq!(e, "no browser");
    }

    #[test]
    fn session_refresh_rotation_and_expiry() {
        let n = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let n2 = n.clone();
        let srv = serve(move |req, _| {
            if req.is("POST", "/token") {
                let body = String::from_utf8_lossy(&req.body).to_string();
                if body.contains("refresh_token=dead") {
                    return Resp::json(400, json!({ "error": "invalid_grant" }));
                }
                assert!(body.contains("scope=Files.ReadWrite.All"));
                fake::token(req, &n2, true)
            } else if req.bearer() == "Bearer at1" {
                Resp::json(401, json!({ "error": { "code": "InvalidAuthenticationToken" } }))
            } else {
                Resp::json(200, json!({ "ok": true }))
            }
        });
        secrets::save("oauth-test", &crate::engine::store::Secret { refresh_token: "rt1".into(), password: "keep".into(), ..Default::default() }).unwrap();
        let s = Session::new(test_provider("onedrive", &srv.url), "oauth-test", "rt1").unwrap();
        let v = s.json(&Req::new("GET", format!("{}/thing", srv.url))).unwrap();
        assert_eq!(v["ok"], true);
        // at1 refused → refreshed once → at2 accepted. The rotated token was saved, nothing else changed.
        assert_eq!(n.load(Ordering::SeqCst), 2);
        let saved = secrets::load("oauth-test");
        assert_eq!(saved.refresh_token, "rt3");
        assert_eq!(saved.password, "keep");
        // Cached: no further refresh.
        s.json(&Req::new("GET", format!("{}/thing", srv.url))).unwrap();
        assert_eq!(n.load(Ordering::SeqCst), 2);
        secrets::remove("oauth-test");

        let dead = Session::new(test_provider("onedrive", &srv.url), "", "dead").unwrap();
        let e = dead.json(&Req::new("GET", format!("{}/thing", srv.url))).unwrap_err();
        assert_eq!(message("OneDrive", &e, "x"), "Your OneDrive sign-in has expired — sign in again in Settings → Connections");
        assert!(Session::new(test_provider("onedrive", &srv.url), "", " ").is_err());
    }

    #[test]
    fn times_and_messages() {
        let t = 1_700_000_000_123_456_789;
        assert_eq!(fmt_time(t, true), "2023-11-14T22:13:20.123Z");
        assert_eq!(fmt_time(t, false), "2023-11-14T22:13:20Z");
        assert_eq!(parse_time("2023-11-14T22:13:20.123Z"), Some(1_700_000_000_123_000_000));
        assert_eq!(parse_time("2023-11-14T22:13:20Z"), Some(1_700_000_000_000_000_000));
        let full = Fail::Status(403, r#"{"error":{"errors":[{"reason":"storageQuotaExceeded"}],"message":"quota"}}"#.into());
        assert!(message("Google Drive", &full, "\"a\"").starts_with("Your Google Drive is full"));
        let nf = Fail::Status(409, r#"{"error_summary":"path/not_found/.."}"#.into());
        assert_eq!(message("Dropbox", &nf, "\"a.txt\""), "\"a.txt\" not found in your Dropbox");
        assert_eq!(enc("a b/é"), "a%20b%2F%C3%A9");
        // Network errors never repeat the URL (upload URLs can hold a credential).
        let e = net_error(ureq::get("http://127.0.0.1:9/up?tempauth=SECRET").call().unwrap_err());
        assert!(!e.contains("SECRET") && !e.is_empty(), "{e}");
    }
}
